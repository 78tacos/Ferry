//! Per-user program settings: each vendor folder in AppData\Roaming (ticked) and AppData\Local (offered), and each
//! vendor key in HKCU\Software. Paths inside text settings and registry values are rewritten for the new user.

use std::path::Path;

use super::files::measure_all;
use super::{Migrator, join_under};
use crate::engine::{CaptureContext, EntryStream, RestoreContext, RestoreFileOptions, ScanContext};
use crate::error::{CancelToken, Result};
use crate::infrastructure::exclusions::ExclusionRules;
use crate::infrastructure::fs_util::safe_directories;
use crate::infrastructure::known_folders::{self, LOCAL_APP_DATA, ROAMING_APP_DATA};
use crate::infrastructure::paths;
use crate::infrastructure::registry::{CaptureFilter, RegKey, RegistryExport};
use crate::model::{ConflictPolicy, InventoryItem, MigrationCategory, UserProfileInfo};
use crate::packaging::{EntryKind, entry_after, entry_split_first};

const ROAMING_KIND: &str = "roaming";
const LOCAL_KIND: &str = "local";
const REGISTRY_KIND: &str = "reg";

/// Roaming folders that belong to Windows or are moved by a more specific migrator.
const SKIPPED_ROAMING: &[&str] = &[
    "Microsoft",
    "Mozilla",
    "Thunderbird",
    "Opera Software",
    "NVIDIA",
    "Intel",
    "AMD",
    "Macromedia",
    "Sun",
    "Media Center Programs",
    "Identities",
    "IDM",
    "Microsoft Corporation",
    "Windows Defender",
    "com.adobe.dunamis",
];

/// Local folders that are caches, Windows plumbing, installed programs, or moved elsewhere.
const SKIPPED_LOCAL: &[&str] = &[
    "Microsoft",
    "Packages",
    "Temp",
    "Google",
    "BraveSoftware",
    "Vivaldi",
    "Chromium",
    "Mozilla",
    "CrashDumps",
    "D3DSCache",
    "NVIDIA",
    "NVIDIA Corporation",
    "Intel",
    "AMD",
    "pip",
    "npm-cache",
    "Yarn",
    "SquirrelTemp",
    "Comms",
    "ConnectedDevicesPlatform",
    "PeerDistRepub",
    "PlaceholderTileLogoFolder",
    "Publishers",
    "Programs",
    "Microsoft Help",
    "VirtualStore",
    "History",
    "Temporary Internet Files",
    "Application Data",
    "ElevatedDiagnostics",
    "IsolatedStorage",
    "assembly",
    "cache",
    "fontconfig",
    "NuGet",
    "Diagnostics",
    "Deployment",
    "GroupPolicy",
    "Downloaded Installations",
    "Package Cache",
    "PackageManagement",
    "UnrealEngine",
    "CEF",
    "gtk-3.0",
    "Steam",
    "EpicGamesLauncher",
    "Docker",
    "ms-playwright",
    "JetBrains",
    "go-build",
];

/// HKCU\Software keys that are Windows' own or not tied to one app.
const SKIPPED_REGISTRY: &[&str] = &[
    "Microsoft",
    "Classes",
    "Policies",
    "Wow6432Node",
    "AppDataLow",
    "RegisteredApplications",
    "Clients",
    "Intel",
    "NVIDIA Corporation",
    "Realtek",
    "Wine",
    "Chromium",
    "Google",
    "Mozilla",
    "MozillaPlugins",
    "BraveSoftware",
    "Vivaldi",
    "Microsoft Corporation",
    "Khronos",
    "SyncEngines",
    "Netscape",
    "IM Providers",
    "ODBC",
    "Synaptics",
    "AMD",
    "ATI",
    "Waves Audio",
    "Dolby",
    "Conexant",
    "Partner",
    "CBSTEST",
    "Ferry",
    "FerrySandbox",
];

/// Caches inside app folders: rebuilt by the app, often large, never useful on another PC.
pub const CACHE_EXCLUSIONS: &[&str] = &[
    r"**\Cache",
    r"**\Cache2",
    r"**\Code Cache",
    r"**\GPUCache",
    r"**\CachedData",
    r"**\CachedExtensions",
    r"**\CachedExtensionVSIXs",
    r"**\Crashpad",
    r"**\Crash Reports",
    r"**\CrashDumps",
    r"**\DawnCache",
    r"**\DawnGraphiteCache",
    r"**\DawnWebGPUCache",
    r"**\GrShaderCache",
    r"**\ShaderCache",
    r"**\Service Worker\CacheStorage",
    r"**\Service Worker\ScriptCache",
    r"**\logs",
    r"**\Logs",
    r"**\temp",
    r"**\Temp",
    r"**\tmp",
    "*.log",
    "*.dmp",
    "*.lock",
    "LOCK",
    "lockfile",
    "SingletonLock",
    "SingletonCookie",
    "SingletonSocket",
];

fn contains_ci(list: &[&str], name: &str) -> bool {
    list.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// A user's known folder on the old PC, from the scan (or its default place in the profile).
pub(crate) fn source_folder(user: &UserProfileInfo, folder: known_folders::KnownFolder) -> String {
    user.folder_paths
        .get(folder.key)
        .map(str::to_string)
        .unwrap_or_else(|| paths::join(&user.profile_path, folder.default_relative_path))
}

fn real_directories(path: &str) -> Vec<String> {
    safe_directories(path).into_iter().map(|d| d.to_string_lossy().into_owned()).collect()
}

fn estimate_registry_size(key: &RegKey) -> i64 {
    let values = key.value_names().map(|v| v.len()).unwrap_or(0) as i64;
    let subkeys = key.subkey_names().map(|v| v.len()).unwrap_or(0) as i64;
    200 * (values + subkeys * 4)
}

pub struct AppSettingsMigrator;

impl Migrator for AppSettingsMigrator {
    fn id(&self) -> &'static str {
        "appdata"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::AppSettings
    }

    fn order(&self) -> i32 {
        30
    }

    fn scan(&self, ctx: &ScanContext, cancel: &CancelToken) -> Result<()> {
        let rules = ctx.exclusions.with(CACHE_EXCLUSIONS);
        let mut jobs: Vec<(InventoryItem, String, ExclusionRules)> = Vec::new();
        for user in &ctx.users {
            cancel.check()?;
            ctx.status(&format!("Looking at {}'s program settings", user.user_name));
            let roaming = source_folder(user, ROAMING_APP_DATA);
            let local = source_folder(user, LOCAL_APP_DATA);

            for dir in real_directories(&roaming) {
                let name = paths::file_name(&dir).to_string();
                if contains_ci(SKIPPED_ROAMING, &name) || (name.starts_with('.') && name.chars().count() < 3) {
                    continue;
                }
                let mut item = self.new_item(
                    &format!("{}:{ROAMING_KIND}:{name}", user.sid),
                    &user.account_name,
                    &format!("{name} (app data)"),
                    Some(&user.sid),
                );
                item.description = Some(dir.clone());
                item.set_prop("path", dir.as_str());
                item.set_prop("kind", ROAMING_KIND);
                item.set_prop("name", name.as_str());
                jobs.push((item, dir, rules.clone()));
            }

            for dir in real_directories(&local) {
                let name = paths::file_name(&dir).to_string();
                if contains_ci(SKIPPED_LOCAL, &name) {
                    continue;
                }
                let mut item = self.new_item(
                    &format!("{}:{LOCAL_KIND}:{name}", user.sid),
                    &user.account_name,
                    &format!("{name} (local app data)"),
                    Some(&user.sid),
                );
                item.description =
                    Some(format!("{dir} — local data is mostly caches; tick it if this program keeps settings here."));
                item.set_prop("path", dir.as_str());
                item.set_prop("kind", LOCAL_KIND);
                item.set_prop("name", name.as_str());
                item.selected_by_default = false;
                jobs.push((item, dir, rules.clone()));
            }

            let Some(hive) = ctx.user_registry(user) else { continue };
            let Some(software) = hive.root.open_opt("Software") else { continue };
            for name in software.subkey_names().unwrap_or_default() {
                if contains_ci(SKIPPED_REGISTRY, &name) {
                    continue;
                }
                let Some(key) = software.open_opt(&name) else { continue };
                let mut item = self.new_item(
                    &format!("{}:{REGISTRY_KIND}:{name}", user.sid),
                    &user.account_name,
                    &format!("{name} (registry settings)"),
                    Some(&user.sid),
                );
                item.description = Some(format!(r"HKEY_CURRENT_USER\Software\{name}"));
                item.set_prop("kind", REGISTRY_KIND);
                item.set_prop("name", name.as_str());
                item.size_bytes = estimate_registry_size(&key);
                ctx.add(item);
            }
        }

        for mut item in measure_all(jobs) {
            if item.file_count == 0 {
                item.selected_by_default = false;
            } else if item.size_bytes > 2 << 30 && item.selected_by_default {
                item.warnings.push(
                    "This is large for program settings; it may contain downloaded content the program can fetch again."
                        .into(),
                );
            }
            ctx.add(item);
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], cancel: &CancelToken) -> Result<()> {
        let rules = ctx.exclusions.with(CACHE_EXCLUSIONS);
        for item in items {
            cancel.check()?;
            let kind = item.prop("kind").unwrap_or_default();
            let name = item.prop("name").unwrap_or_default();
            let sid = item.user_sid.as_deref().unwrap_or_default();
            if kind == REGISTRY_KIND {
                if let Some(hive) = ctx.user_registry(item) {
                    let entry = self.entry(&[sid, REGISTRY_KIND, &format!("{name}.json")]);
                    ctx.capture_registry(
                        item,
                        &hive.root,
                        "HKCU",
                        &format!(r"Software\{name}"),
                        &entry,
                        &CaptureFilter::default(),
                    )?;
                }
                continue;
            }
            let path = item.prop("path").unwrap_or_default();
            let prefix = self.entry(&[sid, kind, name]);
            ctx.capture_folder(item, Path::new(path), &prefix, Some(&rules), cancel)?;
        }
        Ok(())
    }

    fn restore_entry(
        &self,
        ctx: &RestoreContext,
        item: &InventoryItem,
        entry: &mut EntryStream,
        cancel: &CancelToken,
    ) -> Result<()> {
        let Some(target) = ctx.try_get_target_user(item) else { return Ok(()) };
        let prefix = self.entry(&[item.user_sid.as_deref().unwrap_or_default()]);
        let Some(rest) = entry_after(entry.name(), &prefix).map(str::to_string) else { return Ok(()) };
        let (kind, tail) = entry_split_first(&rest);
        let remap = ctx.remapper_for(item);

        if kind == REGISTRY_KIND {
            let export: RegistryExport = entry.read_json()?;
            let Some(root) = ctx.user_registry(item, target) else { return Ok(()) };
            ctx.status(Some(item), Some(&export.path));
            let result = root.apply(&export, ctx.journal, ctx.dry_run(), Some(&remap), None);
            for error in result.errors.iter().take(10) {
                ctx.results.warn(item, error.clone());
            }
            ctx.results.file_done(item, 0);
            return Ok(());
        }

        let base = if kind == LOCAL_KIND { LOCAL_APP_DATA } else { ROAMING_APP_DATA };
        let Some(logical_path) = join_under(ctx, item, entry, &ctx.target_folder(target, base), tail)? else {
            return Ok(());
        };
        ctx.status(Some(item), Some(&logical_path));
        if entry.header().kind == EntryKind::Directory {
            ctx.restore_directory(&entry.header().clone(), &logical_path)
        } else {
            // Settings from the old PC should win over defaults an app may already have written here.
            let options = RestoreFileOptions {
                remap: Some(remap),
                policy: Some(ConflictPolicy::Overwrite),
                remap_text: true,
                background: true,
            };
            ctx.restore_file(entry, item, &logical_path, &options, cancel).map(|_| ())
        }
    }
}
