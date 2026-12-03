//! Finds the registry keys and services that belong to a program, for copy-mode migration.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use super::app_record::{self, AppRecord, dword_value, string_value, unexpanded_string_value};
use crate::infrastructure::known_folders::expand_environment;
use crate::infrastructure::paths::contains_ci;
use crate::infrastructure::registry::RegKey;

/// A Win32 service whose program lives in an app's folder. Travels in packages as camelCase JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ServiceRecord {
    pub name: String,
    pub display_name: String,
    pub image_path: String,
    pub start: i32,
    #[serde(rename = "type")]
    pub service_type: i32,
}

impl Default for ServiceRecord {
    fn default() -> Self {
        Self {
            name: String::new(),
            display_name: String::new(),
            image_path: String::new(),
            start: 3,
            service_type: 0x10,
        }
    }
}

const APP_PATHS: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths";
const CLASSES: &str = r"SOFTWARE\Classes";
const SERVICES: &str = r"SYSTEM\CurrentControlSet\Services";

/// (root, path) pairs to capture: vendor keys, App Paths, file associations and COM classes.
pub fn find(app: &AppRecord, install: &str, user_hive: Option<&RegKey>) -> Vec<(String, String)> {
    let mut result: Vec<(String, String)> = Vec::new();
    let hklm = RegKey::hklm();

    for software_path in ["SOFTWARE", r"SOFTWARE\WOW6432Node"] {
        let Some(software) = hklm.open_opt(software_path) else { continue };
        for key in app_record::find_vendor_keys(&software, app) {
            result.push(("HKLM".into(), format!(r"{software_path}\{key}")));
        }
    }
    if let Some(software) = user_hive.and_then(|h| h.open_opt("Software")) {
        for key in app_record::find_vendor_keys(&software, app) {
            result.push(("HKCU".into(), format!(r"Software\{key}")));
        }
    }

    // App Paths: lets "Run" and the shell find the program's exe by name.
    let app_paths = hklm.open_opt(APP_PATHS);
    for exe in safe_subkeys(app_paths.as_ref()) {
        let target = app_paths.as_ref().and_then(|k| k.open_opt(&exe)).and_then(|k| string_value(&k, ""));
        if target.is_some_and(|t| points_into(&t, install)) {
            result.push(("HKLM".into(), format!(r"{APP_PATHS}\{exe}")));
        }
    }

    // File associations: ProgIDs whose open command runs the program, and extensions that point at them.
    let classes = hklm.open_opt(CLASSES);
    let names = safe_subkeys(classes.as_ref());
    let mut prog_ids: HashSet<String> = HashSet::new();
    for name in names.iter().filter(|n| {
        !n.starts_with('.') && !matches!(n.as_str(), "CLSID" | "Interface" | "TypeLib" | "AppID" | "WOW6432Node")
    }) {
        let command = classes.as_ref().and_then(|k| k.open_opt(&format!(r"{name}\shell\open\command")));
        if command.and_then(|k| string_value(&k, "")).is_some_and(|cmd| points_into(&cmd, install)) {
            prog_ids.insert(name.to_lowercase());
            result.push(("HKLM".into(), format!(r"{CLASSES}\{name}")));
        }
    }
    for ext in names.iter().filter(|n| n.starts_with('.')) {
        let prog_id = classes.as_ref().and_then(|k| k.open_opt(ext)).and_then(|k| string_value(&k, ""));
        if prog_id.is_some_and(|p| prog_ids.contains(&p.to_lowercase())) {
            result.push(("HKLM".into(), format!(r"{CLASSES}\{ext}")));
        }
    }

    // COM servers (shell extensions, automation) implemented by files in the program folder.
    for clsid_root in [r"SOFTWARE\Classes\CLSID", r"SOFTWARE\Classes\WOW6432Node\CLSID"] {
        let clsids = hklm.open_opt(clsid_root);
        for clsid in safe_subkeys(clsids.as_ref()) {
            let implemented_here = ["InprocServer32", "LocalServer32"].iter().any(|server| {
                clsids
                    .as_ref()
                    .and_then(|k| k.open_opt(&format!(r"{clsid}\{server}")))
                    .and_then(|k| string_value(&k, ""))
                    .is_some_and(|path| points_into(&path, install))
            });
            if implemented_here {
                result.push(("HKLM".into(), format!(r"{clsid_root}\{clsid}")));
            }
        }
    }

    let mut seen = HashSet::new();
    result.retain(|pair| seen.insert(pair.clone()));
    result
}

/// Win32 services whose executable lives in the program folder, and how many kernel drivers do (those are only
/// counted).
pub fn find_services(install_dir: &str) -> (Vec<ServiceRecord>, i32) {
    let mut drivers = 0;
    let mut services = Vec::new();
    let root = RegKey::hklm().open_opt(SERVICES);
    for name in safe_subkeys(root.as_ref()) {
        let Some(key) = root.as_ref().and_then(|r| r.open_opt(&name)) else { continue };
        let Some(image) = unexpanded_string_value(&key, "ImagePath") else { continue };
        if !points_into(&expand_environment(&image), install_dir) {
            continue;
        }
        let service_type = dword_value(&key, "Type").unwrap_or(0x10);
        if service_type & 0x3 != 0 {
            drivers += 1;
            continue;
        }
        services.push(ServiceRecord {
            display_name: string_value(&key, "DisplayName").unwrap_or_else(|| name.clone()),
            image_path: image,
            start: dword_value(&key, "Start").unwrap_or(3),
            service_type: if service_type & 0x20 != 0 { 0x20 } else { 0x10 },
            name,
        });
    }
    (services, drivers)
}

/// True when a command line or path refers to a file inside `dir`.
fn points_into(command_or_path: &str, dir: &str) -> bool {
    contains_ci(&command_or_path.replace('"', ""), &format!("{}\\", dir.trim_end_matches('\\')))
}

fn safe_subkeys(key: Option<&RegKey>) -> Vec<String> {
    key.and_then(|k| k.subkey_names().ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_point_into_a_folder_only_below_it() {
        assert!(points_into(r#""C:\Program Files\App\app.exe" "%1""#, r"C:\Program Files\App"));
        assert!(points_into(r"c:\program files\app\bin\x.dll", r"C:\Program Files\App\"));
        assert!(!points_into(r"C:\Program Files\AppOther\app.exe", r"C:\Program Files\App"));
        assert!(!points_into(r"C:\Program Files\App", r"C:\Program Files\App"));
    }

    #[test]
    fn service_records_use_the_1_0_json_names() {
        let record = ServiceRecord {
            name: "FerrySvc".into(),
            display_name: "Ferry".into(),
            image_path: r"C:\App\svc.exe".into(),
            start: 2,
            service_type: 0x20,
        };
        let text = String::from_utf8(crate::json::to_bytes(&record)).unwrap();
        assert_eq!(
            text,
            r#"{"name":"FerrySvc","displayName":"Ferry","imagePath":"C:\\App\\svc.exe","start":2,"type":32}"#
        );
        assert_eq!(crate::json::from_text::<ServiceRecord>(&text).unwrap(), record);
        assert_eq!(crate::json::from_text::<ServiceRecord>("{}").unwrap(), ServiceRecord::default());
    }
}
