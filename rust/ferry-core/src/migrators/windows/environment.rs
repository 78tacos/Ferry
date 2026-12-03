//! User and system environment variables. Variables are only added (never overwrite what the new PC has), and PATH
//! entries are merged in when their folder exists on the new PC. Applied at the very end, after programs have been
//! reinstalled and files copied, so the folders they point to are there.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use super::get_sz_unexpanded;
use crate::engine::{CaptureContext, EntryStream, RestoreContext, ScanContext};
use crate::error::{CancelToken, Result};
use crate::infrastructure::known_folders::expand_environment;
use crate::infrastructure::registry::{CaptureFilter, RegKey, RegValueData, RegistryExport, RegistryRoot};
use crate::infrastructure::remap::PathRemapper;
use crate::migrators::Migrator;
use crate::model::{InventoryItem, MigrationCategory};

pub struct EnvironmentMigrator;

const USER_KEY: &str = "Environment";
const SYSTEM_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

/// Variables Windows, the hardware or other installers own.
const MANAGED_NAMES: [&str; 26] = [
    "TEMP",
    "TMP",
    "OneDrive",
    "OneDriveCommercial",
    "OneDriveConsumer",
    "ComSpec",
    "DriverData",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL",
    "PROCESSOR_REVISION",
    "PSModulePath",
    "USERNAME",
    "windir",
    "ZES_ENABLE_SYSMAN",
    "POWERSHELL_DISTRIBUTION_CHANNEL",
    "__PSLockDownPolicy",
    "configsetroot",
    "OnlineServices",
    "platformcode",
    "RegionCode",
    "FPS_BROWSER_APP_PROFILE_STRING",
    "FPS_BROWSER_USER_PROFILE_STRING",
];

const KIND_STRING: i32 = 1;
const KIND_EXPAND_STRING: i32 = 2;

fn is_managed(name: &str) -> bool {
    MANAGED_NAMES.iter().any(|m| m.eq_ignore_ascii_case(name))
}

fn unmanaged_names(key: &RegKey) -> Vec<String> {
    key.value_names().unwrap_or_default().into_iter().filter(|n| !is_managed(n)).collect()
}

/// Exports read during restore, applied together once everything else is in place.
type Pending = Vec<(InventoryItem, RegistryExport)>;

impl Migrator for EnvironmentMigrator {
    fn id(&self) -> &'static str {
        "environment"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::WindowsSettings
    }

    fn order(&self) -> i32 {
        85
    }

    fn scan(&self, ctx: &ScanContext, _cancel: &CancelToken) -> Result<()> {
        for user in &ctx.users {
            let Some(hive) = ctx.user_registry(user) else { continue };
            let Some(env) = hive.root.open_opt(USER_KEY) else { continue };
            let names = unmanaged_names(&env);
            if names.is_empty() {
                continue;
            }
            let mut item = self.new_item(
                &format!("{}:user", user.sid),
                &user.account_name,
                "Environment variables",
                Some(&user.sid),
            );
            let shown: Vec<&str> = names.iter().take(8).map(String::as_str).collect();
            item.description = Some(shown.join(", ") + if names.len() > 8 { ", …" } else { "" });
            item.size_bytes = 1024;
            ctx.add(item);
        }

        if RegKey::hklm().open_opt(SYSTEM_KEY).is_some_and(|k| !unmanaged_names(&k).is_empty()) {
            let mut item = self.new_item("system", "System", "System environment variables", None);
            item.description =
                Some("Adds variables and PATH folders the new PC doesn't have; never changes existing ones.".into());
            item.size_bytes = 1024;
            ctx.add(item);
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], _cancel: &CancelToken) -> Result<()> {
        let value_filter = |_: &str, name: &str| !is_managed(name);
        let filter = CaptureFilter { value_filter: Some(&value_filter), recursive: false, ..CaptureFilter::default() };
        for item in items {
            match &item.user_sid {
                None => {
                    ctx.capture_registry(
                        item,
                        &RegKey::hklm(),
                        "HKLM",
                        SYSTEM_KEY,
                        &self.entry(&["system.json"]),
                        &filter,
                    )?;
                }
                Some(sid) => {
                    let Some(hive) = ctx.user_registry(item) else { continue };
                    ctx.capture_registry(
                        item,
                        &hive.root,
                        "HKCU",
                        USER_KEY,
                        &self.entry(&[&format!("{sid}.json")]),
                        &filter,
                    )?;
                }
            }
            ctx.results.file_done(item, 0);
        }
        Ok(())
    }

    fn restore_entry(
        &self,
        ctx: &RestoreContext,
        item: &InventoryItem,
        entry: &mut EntryStream,
        _cancel: &CancelToken,
    ) -> Result<()> {
        let export: RegistryExport = entry.read_json()?;
        ctx.with_state::<Pending, _>(self.id(), |pending| pending.push((item.clone(), export)));
        Ok(())
    }

    fn complete_restore(&self, ctx: &RestoreContext, _items: &[InventoryItem], _cancel: &CancelToken) -> Result<()> {
        let pending = ctx.with_state::<Pending, _>(self.id(), std::mem::take);
        let mut changed = false;
        for (item, export) in &pending {
            let (root, path, remap) = match &item.user_sid {
                None => (ctx.machine_registry()?, SYSTEM_KEY, Arc::new(PathRemapper::new().prepared())),
                Some(_) => {
                    let Some(target) = ctx.try_get_target_user(item) else { continue };
                    let Some(root) = ctx.user_registry(item, target) else { continue };
                    (root, USER_KEY, ctx.remapper_for(item))
                }
            };
            changed |= merge(ctx, item, &root, path, export, &remap)?;
        }
        if changed && !ctx.simulate_commands() {
            broadcast_environment_change();
        }
        Ok(())
    }
}

fn merge(
    ctx: &RestoreContext,
    item: &InventoryItem,
    root: &RegistryRoot,
    path: &str,
    export: &RegistryExport,
    remap: &PathRemapper,
) -> Result<bool> {
    let existing = root.key().open_opt(path);
    let mut changed = false;
    for value in export.keys.first().map(|k| k.values.as_slice()).unwrap_or_default() {
        let Some(s) = value.s.as_deref().filter(|_| value.kind == KIND_STRING || value.kind == KIND_EXPAND_STRING)
        else {
            continue;
        };
        let incoming = remap.remap(s);
        let current = existing.as_ref().and_then(|k| get_sz_unexpanded(k, &value.name));

        if value.name.eq_ignore_ascii_case("Path") {
            let (merged, added) = merge_path(current.as_deref(), &incoming);
            if added.is_empty() {
                continue;
            }
            if !ctx.dry_run() {
                root.set_value(path, &RegValueData::expand_string(&value.name, &merged), ctx.journal)?;
            }
            ctx.results.info(item, format!("Added to PATH: {}", added.join("; ")));
            changed = true;
        } else if let Some(current) = current {
            if current.to_lowercase() != incoming.to_lowercase() {
                ctx.results.info(
                    item,
                    format!(
                        "{} already set on this PC to \"{current}\"; kept it (the old PC had \"{incoming}\").",
                        value.name
                    ),
                );
            }
        } else {
            if !ctx.dry_run() {
                let data = if value.kind == KIND_EXPAND_STRING {
                    RegValueData::expand_string(&value.name, &incoming)
                } else {
                    RegValueData::string(&value.name, &incoming)
                };
                root.set_value(path, &data, ctx.journal)?;
            }
            ctx.results.info(item, format!("Added {}.", value.name));
            changed = true;
        }
    }
    ctx.results.file_done(item, 0);
    Ok(changed)
}

/// Appends incoming PATH folders that are missing and exist here (or depend on a variable). Returns the merged
/// PATH and the folders added.
pub(crate) fn merge_path(current: Option<&str>, incoming: &str) -> (String, Vec<String>) {
    let split = |text: &str| -> Vec<String> {
        text.split(';').map(str::trim).filter(|e| !e.is_empty()).map(str::to_string).collect()
    };
    let mut entries = split(current.unwrap_or(""));
    let mut known: HashSet<String> = entries.iter().map(|e| normalize_dir(e)).collect();
    let mut added = Vec::new();
    for entry in split(incoming) {
        if !known.insert(normalize_dir(&entry)) {
            continue;
        }
        let expanded = expand_environment(&entry);
        if !expanded.contains('%') && !Path::new(&expanded).is_dir() {
            continue;
        }
        entries.push(entry.clone());
        added.push(entry);
    }
    (entries.join(";"), added)
}

fn normalize_dir(dir: &str) -> String {
    dir.trim().trim_end_matches('\\').to_lowercase()
}

/// Lets Explorer and newly started programs see the new variables without a sign-out.
fn broadcast_environment_change() {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };
    let text: Vec<u16> = "Environment".encode_utf16().chain([0]).collect();
    let mut result = 0usize;
    // SAFETY: `text` is a NUL-terminated UTF-16 string that outlives the call; the result pointer is a local.
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(text.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            5000,
            Some(&mut result),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_merge_adds_only_missing_folders_that_exist() {
        let folder = crate::packaging::tests::temp_dir("pathmerge");
        let existing = folder.to_string_lossy().to_string();
        let incoming = format!(r"C:\Tools;{existing};C:\Does\Not\Exist;%FERRY_TEST_UNSET_VARIABLE%\bin");
        let (merged, added) = merge_path(Some(r"C:\Windows;C:\Tools\"), &incoming);
        assert_eq!(added, vec![existing.clone(), r"%FERRY_TEST_UNSET_VARIABLE%\bin".to_string()]);
        assert_eq!(merged, format!(r"C:\Windows;C:\Tools\;{existing};%FERRY_TEST_UNSET_VARIABLE%\bin"));
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn windows_owned_variables_are_left_out() {
        assert!(is_managed("temp") && is_managed("PSMODULEPATH") && is_managed("WINDIR"));
        assert!(!is_managed("JAVA_HOME") && !is_managed("Path"));
    }
}
