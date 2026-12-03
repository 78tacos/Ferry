//! Installed programs as found in the Uninstall registry keys (or the Store via winget), and the catalog logic that
//! reads them and matches them to winget packages.

use std::path::Path;
use std::sync::OnceLock;

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize, Serializer};
use sha2::{Digest, Sha256};

use windows::Win32::UI::Shell::{
    FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86, FOLDERID_Windows,
};

use super::known_winget_ids;
use crate::infrastructure::known_folders::{self, expand_environment, machine_folder};
use crate::infrastructure::paths::{self, starts_with_ci};
use crate::infrastructure::registry::{REG_DWORD, REG_EXPAND_SZ, REG_SZ, RegKey, decode_string};
use crate::infrastructure::winget::WingetPackage;
use crate::json::{self, CiMap, ci_eq};
use crate::model::{InventoryItem, UserProfileInfo};

/// An installed program. Travels in packages as camelCase JSON, the same as Ferry 1.0 writes it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppRecord {
    pub key: String,
    pub display_name: String,
    pub version: Option<String>,
    pub publisher: Option<String>,
    pub install_location: Option<String>,
    /// "HKLM" or "HKCU".
    pub root: String,
    /// Path of the Uninstall subkey under `root`.
    pub uninstall_key_path: Option<String>,
    pub user_sid: Option<String>,
    pub winget_id: Option<String>,
    pub winget_source: Option<String>,
    pub display_icon: Option<String>,
    pub estimated_size_bytes: i64,
    pub is_system_component: bool,
    pub is_store_app: bool,
}

impl Default for AppRecord {
    fn default() -> Self {
        Self {
            key: String::new(),
            display_name: String::new(),
            version: None,
            publisher: None,
            install_location: None,
            root: "HKLM".into(),
            uninstall_key_path: None,
            user_sid: None,
            winget_id: None,
            winget_source: None,
            display_icon: None,
            estimated_size_bytes: 0,
            is_system_component: false,
            is_store_app: false,
        }
    }
}

/// .NET wrote the computed `Summary` property too; it is written here for the same JSON and ignored when read.
impl Serialize for AppRecord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Out<'a> {
            key: &'a str,
            display_name: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            version: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            publisher: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            install_location: Option<&'a str>,
            root: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            uninstall_key_path: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            user_sid: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            winget_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            winget_source: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            display_icon: Option<&'a str>,
            estimated_size_bytes: i64,
            is_system_component: bool,
            is_store_app: bool,
            summary: String,
        }
        Out {
            key: &self.key,
            display_name: &self.display_name,
            version: self.version.as_deref(),
            publisher: self.publisher.as_deref(),
            install_location: self.install_location.as_deref(),
            root: &self.root,
            uninstall_key_path: self.uninstall_key_path.as_deref(),
            user_sid: self.user_sid.as_deref(),
            winget_id: self.winget_id.as_deref(),
            winget_source: self.winget_source.as_deref(),
            display_icon: self.display_icon.as_deref(),
            estimated_size_bytes: self.estimated_size_bytes,
            is_system_component: self.is_system_component,
            is_store_app: self.is_store_app,
            summary: self.summary(),
        }
        .serialize(serializer)
    }
}

impl AppRecord {
    /// "version 1.2, Publisher" (whichever parts are known).
    pub fn summary(&self) -> String {
        let version = self.version.as_ref().map(|v| format!("version {v}"));
        [version.as_deref(), self.publisher.as_deref()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn to_properties(&self, item: &mut InventoryItem) {
        item.set_prop("app", String::from_utf8(json::to_bytes(self)).expect("JSON is UTF-8"));
    }

    pub fn from_item(item: &InventoryItem) -> AppRecord {
        json::from_text(item.prop("app").unwrap_or("{}")).unwrap_or_default()
    }
}

const UNINSTALL_PATH: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
const UNINSTALL_PATH_32: &str = r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall";
const USER_UNINSTALL_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";

/// Words that mark drivers, runtimes and other system components. Each must stand on its own: not preceded or
/// followed by a letter or digit (1.0 used lookarounds so tokens ending in punctuation, "Intel(R)", still match).
const SYSTEM_COMPONENT_TOKENS: [&str; 41] = [
    "driver",
    "drivers",
    "redistributable",
    "runtime",
    "chipset",
    "firmware",
    "bios",
    "hotfix",
    "security update",
    "update for",
    "sdk",
    ".net framework",
    ".net runtime",
    ".net desktop",
    "visual c++",
    "directx",
    "physx",
    "realtek",
    "intel(r)",
    "intel®",
    "nvidia",
    "amd software",
    "synaptics",
    "dolby",
    "maxxaudio",
    "thunderbolt",
    "bonjour",
    "webview2",
    "windows software development kit",
    "microsoft update health",
    "vs_",
    "icecap",
    "vcpp",
    "msvc",
    "windows app runtime",
    "windowsappruntime",
    "ms-resource",
    "telemetry",
    "bootstrapper",
    "language pack",
    "proofing tools",
];

/// True when the name contains a system-component token with no letter or digit right before or after it.
pub fn is_system_component(display_name: &str) -> bool {
    let lower: Vec<char> = display_name.chars().flat_map(char::to_lowercase).collect();
    let alnum = |c: Option<&char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    SYSTEM_COMPONENT_TOKENS.iter().any(|token| {
        let token: Vec<char> = token.chars().collect();
        (0..lower.len()).any(|i| {
            lower[i..].starts_with(&token)
                && !alnum(i.checked_sub(1).and_then(|p| lower.get(p)))
                && !alnum(lower.get(i + token.len()))
        })
    })
}

fn architecture_pattern() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        RegexBuilder::new(r"\s*[\(\[]?\b(x64|x86|64-bit|32-bit|amd64|arm64|64 bit|32 bit|x64 en-us|en-us)\b[\)\]]?")
            .case_insensitive(true)
            .build()
            .unwrap()
    })
}

fn trailing_version_pattern() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\s+v?\d+(\.\d+)+.*$").unwrap())
}

/// A string value as .NET's GetValue returns it: REG_EXPAND_SZ expanded, anything that isn't a string is None.
pub(crate) fn string_value(key: &RegKey, name: &str) -> Option<String> {
    let raw = key.get_raw(name).ok()?;
    match raw.kind {
        REG_SZ => Some(decode_string(&raw.bytes)),
        REG_EXPAND_SZ => Some(expand_environment(&decode_string(&raw.bytes))),
        _ => None,
    }
}

/// A REG_SZ or REG_EXPAND_SZ value as stored (.NET's DoNotExpandEnvironmentNames), or None for anything else.
pub(crate) fn unexpanded_string_value(key: &RegKey, name: &str) -> Option<String> {
    let raw = key.get_raw(name).ok()?;
    matches!(raw.kind, REG_SZ | REG_EXPAND_SZ).then(|| decode_string(&raw.bytes))
}

/// A REG_DWORD value (what .NET hands back as an int), or None for anything else.
pub(crate) fn dword_value(key: &RegKey, name: &str) -> Option<i32> {
    let raw = key.get_raw(name).ok()?;
    (raw.kind == REG_DWORD && raw.bytes.len() >= 4).then(|| i32::from_le_bytes(raw.bytes[..4].try_into().unwrap()))
}

/// Programs installed for the machine and for each given user (whose hive may be unavailable).
pub fn read_installed(users: &[(&UserProfileInfo, Option<&RegKey>)]) -> Vec<AppRecord> {
    let mut apps = Vec::new();
    let hklm = RegKey::hklm();
    read_uninstall_key(&hklm, "HKLM", UNINSTALL_PATH, None, &mut apps);
    read_uninstall_key(&hklm, "HKLM", UNINSTALL_PATH_32, None, &mut apps);
    for (user, hive) in users {
        if let Some(hive) = hive {
            read_uninstall_key(hive, "HKCU", USER_UNINSTALL_PATH, Some(&user.sid), &mut apps);
        }
    }

    // The same program often registers in both views or for several users. Groups keep first-seen order and
    // prefer an entry that knows its install folder.
    type Key = (String, String, Option<String>);
    let mut groups: Vec<(Key, Vec<AppRecord>)> = Vec::new();
    for app in apps {
        let key = (
            normalize(Some(&app.display_name)),
            app.version.clone().unwrap_or_default(),
            if app.root == "HKCU" { app.user_sid.clone() } else { None },
        );
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, list)) => list.push(app),
            None => groups.push((key, vec![app])),
        }
    }
    groups
        .into_iter()
        .map(|(_, mut list)| {
            let best = list.iter().position(|a| a.install_location.is_some()).unwrap_or(0);
            list.swap_remove(best)
        })
        .collect()
}

fn read_uninstall_key(base: &RegKey, root: &str, path: &str, sid: Option<&str>, apps: &mut Vec<AppRecord>) {
    let Some(uninstall) = base.open_opt(path) else { return };
    for name in uninstall.subkey_names().unwrap_or_default() {
        let Some(key) = uninstall.open_opt(&name) else { continue };
        let Some(display_name) = string_value(&key, "DisplayName").filter(|d| !d.trim().is_empty()) else { continue };
        if dword_value(&key, "SystemComponent") == Some(1)
            || string_value(&key, "ParentKeyName").is_some()
            || string_value(&key, "ReleaseType").is_some()
        {
            continue;
        }
        if display_name.starts_with("KB") && display_name.encode_utf16().count() < 12 {
            continue;
        }

        let mut location = string_value(&key, "InstallLocation")
            .map(|l| l.trim().trim_matches('"').trim_end_matches('\\').to_string())
            .filter(|l| !l.is_empty() && Path::new(l).is_dir());
        if location.is_none() {
            location = infer_location(string_value(&key, "DisplayIcon").as_deref())
                .or_else(|| infer_location(string_value(&key, "UninstallString").as_deref()));
        }

        apps.push(AppRecord {
            key: key_for(root, sid, &name),
            display_name: display_name.trim().to_string(),
            version: string_value(&key, "DisplayVersion").map(|v| v.trim().to_string()),
            publisher: string_value(&key, "Publisher").map(|p| p.trim().to_string()),
            install_location: location,
            root: root.to_string(),
            uninstall_key_path: Some(format!(r"{path}\{name}")),
            user_sid: sid.map(str::to_string),
            display_icon: string_value(&key, "DisplayIcon"),
            estimated_size_bytes: dword_value(&key, "EstimatedSize").map_or(0, |kb| kb as i64 * 1024),
            is_system_component: is_system_component(&display_name),
            ..AppRecord::default()
        });
    }
}

/// .NET's ToUpperInvariant: simple one-to-one case mapping, so "ß" stays "ß".
fn upper_invariant(text: &str) -> String {
    text.chars()
        .map(|c| {
            let mut upper = c.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(u), None) => u,
                _ => c,
            }
        })
        .collect()
}

/// A stable 12-character key for an Uninstall entry (the same hash 1.0 computes, so item ids match).
pub fn key_for(root: &str, sid: Option<&str>, name: &str) -> String {
    let raw = format!("{root}|{}|{name}", sid.unwrap_or(""));
    let digest = Sha256::digest(upper_invariant(&raw).as_bytes());
    digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// Program folder from a "C:\Program Files\App\app.exe,0" style value, if it is a real app folder.
fn infer_location(value: Option<&str>) -> Option<String> {
    let v = value?.trim();
    if v.is_empty() {
        return None;
    }
    let path: String = if let Some(rest) = v.strip_prefix('"') {
        match rest.find('"') {
            Some(end) if end > 0 => rest[..end].to_string(),
            _ => v.trim_matches('"').to_string(),
        }
    } else {
        match v.to_ascii_lowercase().find(".exe") {
            Some(exe) if exe > 0 => v[..exe + 4].to_string(),
            _ => v.split(',').next().unwrap_or("").to_string(),
        }
    };
    let expanded = expand_environment(&path).replace('/', "\\");
    let dir = directory_name(&expanded)?;
    if dir.is_empty() || !Path::new(&dir).is_dir() {
        return None;
    }
    // Uninstallers living in shared places say nothing about where the app is.
    let windows = machine_folder(&FOLDERID_Windows);
    let common = machine_folder(&FOLDERID_ProgramData);
    if known_folders::is_under(&dir, &windows)
        || known_folders::is_under(&dir, &paths::join(&common, "Package Cache"))
        || dir.encode_utf16().count() <= 3
        || ci_eq(&dir, &machine_folder(&FOLDERID_ProgramFiles))
        || ci_eq(&dir, &machine_folder(&FOLDERID_ProgramFilesX86))
    {
        return None;
    }
    Some(dir.trim_end_matches('\\').to_string())
}

/// Like .NET's Path.GetDirectoryName: the part before the last separator ("C:\" for a file in a drive root), or
/// None when there is no directory part.
fn directory_name(path: &str) -> Option<String> {
    let i = path.rfind('\\')?;
    let dir = &path[..i];
    if dir.len() == 2 && dir.as_bytes()[1] == b':' {
        return (path.len() > 3).then(|| format!("{dir}\\"));
    }
    (!dir.is_empty()).then(|| dir.to_string())
}

/// Attaches winget ids by matching names against "winget list" (exact, then truncated-prefix).
pub fn match_winget(apps: &mut [AppRecord], listed: &[WingetPackage], export_ids: &CiMap) {
    let available: Vec<&WingetPackage> = listed
        .iter()
        .filter(|p| !p.source.is_empty() && !p.id.starts_with("ARP\\") && !p.id.starts_with("MSIX\\"))
        .collect();
    for app in apps.iter_mut() {
        let matched = available.iter().find(|p| ci_eq(&p.name, &app.display_name)).or_else(|| {
            available
                .iter()
                .find(|p| p.name.strip_suffix('…').is_some_and(|prefix| starts_with_ci(&app.display_name, prefix)))
        });
        let Some(found) = matched else { continue };
        let Some(id) = resolve_id(&found.id, export_ids) else { continue };
        app.winget_id = Some(id);
        app.winget_source = Some(found.source.clone());
    }
    match_known(apps);
}

/// Fills in well-known ids for programs winget didn't match itself (or when winget isn't on the old PC).
pub fn match_known(apps: &mut [AppRecord]) {
    for app in apps.iter_mut().filter(|a| a.winget_id.is_none()) {
        if let Some((id, source)) = known_winget_ids::lookup(&app.display_name) {
            app.winget_id = Some(id);
            app.winget_source = Some(source.to_string());
        }
    }
}

/// Store apps winget can reinstall that have no Uninstall registry entry.
pub fn store_apps(listed: &[WingetPackage], known: &[AppRecord], export_ids: &CiMap) -> Vec<AppRecord> {
    let mut out = Vec::new();
    for p in listed.iter().filter(|p| ci_eq(&p.source, "msstore")) {
        if known.iter().any(|a| a.winget_id.as_deref().is_some_and(|w| ci_eq(w, &p.id))) {
            continue;
        }
        let Some(id) = resolve_id(&p.id, export_ids) else { continue };
        out.push(AppRecord {
            key: key_for("STORE", None, &id),
            display_name: p.name.trim_end_matches('…').to_string(),
            version: Some(p.version.clone()),
            winget_id: Some(id),
            winget_source: Some("msstore".into()),
            is_store_app: true,
            root: "HKCU".into(),
            ..AppRecord::default()
        });
    }
    out
}

/// A listed id, or the one exported id it was truncated from.
fn resolve_id(listed_id: &str, export_ids: &CiMap) -> Option<String> {
    let Some(prefix) = listed_id.strip_suffix('…') else { return Some(listed_id.to_string()) };
    let candidates: Vec<&str> = export_ids.keys().filter(|k| starts_with_ci(k, prefix)).collect();
    (candidates.len() == 1).then(|| candidates[0].to_string())
}

/// Letters and digits only, lower-cased.
pub fn normalize(s: Option<&str>) -> String {
    s.unwrap_or("").chars().filter(|c| c.is_alphanumeric()).map(lower_invariant).collect()
}

/// .NET's char.ToLowerInvariant: the simple one-to-one mapping ("İ" becomes "i", not "i" and a combining dot).
fn lower_invariant(c: char) -> char {
    if c == '\u{130}' {
        return 'i';
    }
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

/// "Notepad++ (64-bit x64)" → "notepad"; "7-Zip 23.01 (x64)" → "7zip".
pub fn core_name(display_name: &str) -> String {
    let without_arch = architecture_pattern().replace_all(display_name, "");
    normalize(Some(&trailing_version_pattern().replace_all(&without_arch, "")))
}

const SHARED_VENDOR_KEYS: [&str; 26] = [
    "Microsoft",
    "Classes",
    "Policies",
    "WOW6432Node",
    "Clients",
    "RegisteredApplications",
    "Intel",
    "ODBC",
    "Windows",
    "Partner",
    "DefaultUserEnvironment",
    "Khronos",
    "Realtek",
    "NVIDIA Corporation",
    "AMD",
    "ATI Technologies",
    "Dolby",
    "Waves Audio",
    "Synaptics",
    "CBSTEST",
    "Setup",
    "Description",
    "Hardware",
    "OEM",
    "Wbem",
    "Wow6432Node",
];

const PUBLISHER_SUFFIXES: [&str; 17] = [
    "incorporated",
    "inc",
    "llc",
    "ltd",
    "limited",
    "corporation",
    "corp",
    "gmbh",
    "software",
    "technologies",
    "co",
    "company",
    "ag",
    "sa",
    "bv",
    "srl",
    "plc",
];

/// Registry keys under SOFTWARE that most likely belong to this app (vendor\product or product).
pub fn find_vendor_keys(software: &RegKey, app: &AppRecord) -> Vec<String> {
    let mut found = Vec::new();
    let core = core_name(&app.display_name);
    let full = normalize(Some(&app.display_name));
    let mut publisher = normalize(app.publisher.as_deref());
    for suffix in PUBLISHER_SUFFIXES {
        if publisher.ends_with(suffix) && publisher.chars().count() > suffix.len() + 2 {
            publisher.truncate(publisher.len() - suffix.len());
        }
    }
    if core.chars().count() < 3 {
        return found;
    }
    let Ok(names) = software.subkey_names() else { return found };
    for name in names {
        if SHARED_VENDOR_KEYS.iter().any(|s| ci_eq(s, &name)) {
            continue;
        }
        let n = normalize(Some(&name));
        if n.chars().count() < 3 {
            continue;
        }
        if n == core || n == full {
            found.push(name);
            continue;
        }
        let is_vendor =
            publisher.chars().count() >= 3 && (n == publisher || (n.chars().count() >= 4 && publisher.starts_with(&n)));
        if !is_vendor {
            continue;
        }
        let Some(vendor) = software.open_opt(&name) else { continue };
        let subkeys = vendor.subkey_names().unwrap_or_default();
        let products: Vec<&String> = subkeys
            .iter()
            .filter(|p| {
                let np = normalize(Some(p));
                np.chars().count() >= 3 && (core.starts_with(&np) || np.starts_with(&core))
            })
            .collect();
        if !products.is_empty() {
            found.extend(products.iter().map(|p| format!(r"{name}\{p}")));
        } else if subkeys.len() <= 3 {
            found.push(name);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::winget::parse_table;
    use crate::infrastructure::winget::tests::OUTPUT;

    fn app(name: &str) -> AppRecord {
        AppRecord { display_name: name.into(), ..AppRecord::default() }
    }

    #[test]
    fn matches_installed_programs_by_exact_and_truncated_name() {
        let mut apps = vec![
            app("Adobe Acrobat (64-bit)"),
            app("Some Very Long Program Name Pro"),
            app("Brave"),
            app("Mozilla Firefox (x64 en-US)"),
            app("Unknown Thing"),
        ];
        match_winget(&mut apps, &parse_table(OUTPUT), &CiMap::new());
        assert_eq!(apps[0].winget_id.as_deref(), Some("Adobe.Acrobat.Pro"));
        assert_eq!(apps[1].winget_id.as_deref(), Some("Vendor.SomeVeryLongProgram"));
        assert_eq!(apps[2].winget_id.as_deref(), Some("Brave.Brave"));
        assert_eq!(apps[3].winget_id.as_deref(), Some("Mozilla.Firefox"));
        assert_eq!(apps[4].winget_id, None);
    }

    #[test]
    fn core_name_drops_versions_and_architectures() {
        assert_eq!(core_name("Notepad++ (64-bit x64)"), "notepad");
        assert_eq!(core_name("7-Zip 23.01 (x64)"), "7zip");
        assert_eq!(core_name("Mozilla Firefox (x64 en-US)"), "mozillafirefox");
    }

    #[test]
    fn store_apps_resolve_truncated_ids_and_skip_known_ones() {
        let listed = parse_table(OUTPUT);
        let known = vec![AppRecord { winget_id: Some("AgileBits.1Password".into()), ..app("1Password") }];
        let store = store_apps(&listed, &known, &CiMap::new());
        assert_eq!(store.len(), 1);
        assert_eq!(store[0].display_name, "WhatsApp");
        assert_eq!(store[0].winget_id.as_deref(), Some("9NKSQGP7F2NH"));
        assert!(store[0].is_store_app);
        assert_eq!(store[0].root, "HKCU");

        let mut ids = CiMap::new();
        ids.insert("Vendor.SomeVeryLongProgramPro", "winget");
        assert_eq!(resolve_id("Vendor.SomeVery…", &ids).as_deref(), Some("Vendor.SomeVeryLongProgramPro"));
        ids.insert("Vendor.SomeVeryOther", "winget");
        assert_eq!(resolve_id("Vendor.SomeVery…", &ids), None);
    }

    #[test]
    fn system_components_are_recognised_as_whole_tokens() {
        for name in [
            "Realtek Audio Driver",
            "Intel(R) Management Engine Components",
            "Microsoft Visual C++ 2015-2022 Redistributable (x64)",
            "Microsoft .NET Runtime - 8.0.1 (x64)",
            "Microsoft Edge WebView2 Runtime",
            "Windows Software Development Kit - Windows 10.0.22621",
        ] {
            assert!(is_system_component(name), "{name}");
        }
        for name in ["Screwdriver Pro", "Notepad++ (64-bit x64)", "vs_community", "Firmwareless Tool"] {
            assert!(!is_system_component(name), "{name}");
        }
        // "drivers" is a token of its own even though "driver" is a prefix of it.
        assert!(is_system_component("Printer Drivers"));
    }

    #[test]
    fn keys_hash_the_upper_cased_entry_like_1_0() {
        // SHA-256("HKLM||{ABC}") → first six bytes, lower-case hex.
        let expected: String = Sha256::digest(b"HKLM||{ABC}").iter().take(6).map(|b| format!("{b:02x}")).collect();
        assert_eq!(key_for("HKLM", None, "{abc}"), expected);
        assert_eq!(key_for("HKLM", None, "{abc}").len(), 12);
        assert_eq!(upper_invariant("straße"), "STRAßE");
    }

    #[test]
    fn records_round_trip_through_item_properties_with_a_summary() {
        let record = AppRecord {
            key: "0123456789ab".into(),
            display_name: "Thing".into(),
            version: Some("1.2".into()),
            publisher: Some("Vendor".into()),
            install_location: Some(r"C:\Program Files\Thing".into()),
            estimated_size_bytes: 2048,
            ..AppRecord::default()
        };
        assert_eq!(record.summary(), "version 1.2, Vendor");
        let mut item = InventoryItem::default();
        record.to_properties(&mut item);
        let text = item.prop("app").unwrap();
        assert!(text.contains(r#""displayName":"Thing""#), "{text}");
        assert!(text.contains(r#""summary":"version 1.2, Vendor""#), "{text}");
        assert!(!text.contains("wingetId"), "nulls are omitted: {text}");
        assert_eq!(AppRecord::from_item(&item), record);
        assert_eq!(AppRecord::from_item(&InventoryItem::default()), AppRecord::default());
    }

    #[test]
    fn infers_program_folders_from_icons_and_uninstall_commands() {
        let dir = crate::packaging::tests::temp_dir("infer");
        let exe = dir.join("App").join("app.exe");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        let folder = exe.parent().unwrap().to_string_lossy().into_owned();
        assert_eq!(infer_location(Some(&format!("{},0", exe.display()))).as_deref(), Some(folder.as_str()));
        assert_eq!(
            infer_location(Some(&format!("\"{}\" /uninstall", exe.display()))).as_deref(),
            Some(folder.as_str())
        );
        assert_eq!(infer_location(Some(r"C:\Windows\System32\msiexec.exe /x {GUID}")), None);
        assert_eq!(infer_location(Some("")), None);
        assert_eq!(infer_location(Some("app.exe")), None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
