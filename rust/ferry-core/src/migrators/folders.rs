//! Folders outside user profiles: ones the user adds (D:\Projects), plus non-system folders found at drive roots
//! (C:\Scans, E:\Photos), which are offered but not ticked. Restored to the same path, or a mapped one.

use std::os::windows::fs::MetadataExt;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::files::measure_all;
use super::{Migrator, join_under};
use crate::engine::{CaptureContext, EntryStream, RestoreContext, RestoreFileOptions, ScanContext};
use crate::error::{CancelToken, Result};
use crate::infrastructure::fs_util::{ATTR_HIDDEN, ATTR_REPARSE_POINT, ATTR_SYSTEM, safe_directories};
use crate::infrastructure::known_folders::expand_environment;
use crate::infrastructure::paths;
use crate::model::{DriveSummary, InventoryItem, MigrationCategory};
use crate::packaging::{EntryKind, entry_after};

const SYSTEM_ROOT_FOLDERS: &[&str] = &[
    "Windows",
    "Windows.old",
    "Program Files",
    "Program Files (x86)",
    "ProgramData",
    "Users",
    "PerfLogs",
    "Recovery",
    "System Volume Information",
    "$Recycle.Bin",
    "$RECYCLE.BIN",
    "$WinREAgent",
    "$Windows.~BT",
    "$Windows.~WS",
    "$SysReset",
    "$GetCurrent",
    "$WINDOWS.~Q",
    "Config.Msi",
    "Documents and Settings",
    "MSOCache",
    "Intel",
    "AMD",
    "NVIDIA",
    "Drivers",
    "OneDriveTemp",
    "inetpub",
    "XboxGames",
    "ESD",
    "SWSetup",
    "Dell",
    "HP",
    "Lenovo",
    "Temp",
    "tmp",
    "WindowsApps",
    "WpSystem",
    "Program Files (Arm)",
    "Boot",
    "EFI",
    "Apps",
    "OEM",
    "PNPDrivers",
    "Logs",
    "dotnet",
    "msys64",
    "cygwin64",
    "Python",
];

pub struct FoldersMigrator {
    /// Also offer non-system folders found at drive roots. Off when only measuring folders the user just added.
    pub include_drive_roots: bool,
}

impl Default for FoldersMigrator {
    fn default() -> Self {
        Self { include_drive_roots: true }
    }
}

/// A short, stable key for a folder path (paths themselves can be long and contain '/'-unsafe text).
pub fn key_for(path: &str) -> String {
    // Simple (one-to-one) upper-casing, like .NET's ToUpperInvariant.
    let upper: String = path
        .chars()
        .map(|c| {
            let mut u = c.to_uppercase();
            match (u.next(), u.next()) {
                (Some(one), None) => one,
                _ => c,
            }
        })
        .collect();
    let digest = Sha256::digest(upper.as_bytes());
    digest[..6].iter().map(|b| format!("{b:02x}")).collect()
}

fn key_of(item: &InventoryItem) -> &str {
    item.id.split_once(':').map(|(_, k)| k).unwrap_or("")
}

/// Where a folder goes on the new PC: the mapping chosen by the user; else the same path if that drive exists;
/// else under C:\From OLDPC\D\… so nothing lands on a drive letter that isn't there.
pub fn target_root(ctx: &RestoreContext, item: &InventoryItem) -> String {
    let source = item.prop("path").unwrap_or_default();
    if let Some(mapped) = ctx.options.folder_map.get(source) {
        return mapped.to_string();
    }
    default_target(source, &ctx.target.drives, ctx.source_computer())
}

/// The same path when its drive exists here; otherwise C:\From OLDPC\D\… (or …\server_share\… for a network
/// folder, which must never be written back to the share itself).
pub fn default_target(source: &str, drives: &[DriveSummary], source_computer: &str) -> String {
    let root = paths::path_root(source);
    let is_unc = root.as_deref().is_some_and(|r| r.starts_with(r"\\"));
    if let Some(root) = &root {
        if !is_unc && drives.iter().any(|d| d.name.eq_ignore_ascii_case(root)) {
            return source.to_string();
        }
    }
    let system_drive =
        paths::path_root(&crate::infrastructure::known_folders::windows_dir()).unwrap_or_else(|| r"C:\".into());
    let (relative, root_name) = match &root {
        None => (source.trim_start_matches('\\').to_string(), String::new()),
        Some(root) => {
            let relative = source[root.len().min(source.len())..].trim_start_matches('\\').to_string();
            let name = if is_unc {
                root.trim_matches('\\').replace('\\', "_")
            } else {
                root.trim_end_matches([':', '\\']).to_string()
            };
            (relative, name)
        }
    };
    let mut path = paths::join(&system_drive, &format!("From {source_computer}"));
    for part in [root_name.as_str(), relative.as_str()] {
        if !part.is_empty() {
            path = paths::join(&path, part);
        }
    }
    path
}

impl Migrator for FoldersMigrator {
    fn id(&self) -> &'static str {
        "folders"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::Files
    }

    fn order(&self) -> i32 {
        95
    }

    fn scan(&self, ctx: &ScanContext, _cancel: &CancelToken) -> Result<()> {
        let mut candidates: Vec<(String, bool)> = Vec::new();
        for folder in &ctx.options.extra_folders {
            let expanded = expand_environment(folder);
            let full = std::path::absolute(&expanded)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or(expanded)
                .trim_end_matches('\\')
                .to_string();
            if Path::new(&full).is_dir() {
                candidates.push((full, true));
            } else {
                ctx.warn(format!("The folder {folder} does not exist and was not included."));
            }
        }

        if self.include_drive_roots {
            for drive in ctx.machine.drives.iter().filter(|d| !d.is_removable) {
                for dir in safe_directories(&drive.name) {
                    let dir = dir.to_string_lossy().into_owned();
                    let name = paths::file_name(&dir);
                    if name.starts_with('$')
                        || name.starts_with('.')
                        || SYSTEM_ROOT_FOLDERS.iter().any(|s| s.eq_ignore_ascii_case(name))
                    {
                        continue;
                    }
                    if candidates.iter().any(|(c, _)| c.eq_ignore_ascii_case(&dir)) {
                        continue;
                    }
                    match std::fs::symlink_metadata(&dir) {
                        Ok(m) if m.file_attributes() & (ATTR_HIDDEN | ATTR_SYSTEM | ATTR_REPARSE_POINT) == 0 => {}
                        _ => continue,
                    }
                    candidates.push((dir, false));
                }
            }
        }

        let jobs = candidates
            .into_iter()
            .map(|(path, is_explicit)| {
                let mut item = self.new_item(&key_for(&path), "Other folders", &path, None);
                item.description = Some(if is_explicit {
                    "Added by you".to_string()
                } else {
                    format!("Found on drive {}", paths::path_root(&path).unwrap_or_default())
                });
                item.set_prop("path", path.as_str());
                item.selected_by_default = is_explicit;
                (item, path, ctx.exclusions.clone())
            })
            .collect();
        for item in measure_all(jobs) {
            ctx.add(item);
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], cancel: &CancelToken) -> Result<()> {
        for item in items {
            cancel.check()?;
            let path = item.prop("path").unwrap_or_default().to_string();
            let prefix = self.entry(&[key_of(item)]);
            ctx.capture_folder(item, Path::new(&path), &prefix, None, cancel)?;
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
        let prefix = self.entry(&[key_of(item)]);
        let Some(relative) = entry_after(entry.name(), &prefix).map(str::to_string) else { return Ok(()) };
        let Some(logical_path) = join_under(ctx, item, entry, &target_root(ctx, item), &relative)? else {
            return Ok(());
        };
        ctx.status(Some(item), Some(&logical_path));
        if entry.header().kind == EntryKind::Directory {
            ctx.restore_directory(&entry.header().clone(), &logical_path)
        } else {
            let options =
                RestoreFileOptions { remap: Some(ctx.remapper_for(item)), background: true, ..Default::default() };
            ctx.restore_file(entry, item, &logical_path, &options, cancel).map(|_| ())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(name: &str) -> DriveSummary {
        DriveSummary { name: name.into(), ..Default::default() }
    }

    #[test]
    fn folders_go_to_the_same_path_or_a_safe_stand_in() {
        let drives = [drive(r"C:\"), drive(r"D:\")];
        let system = paths::path_root(&crate::infrastructure::known_folders::windows_dir()).unwrap();
        assert_eq!(default_target(r"D:\Projects", &drives, "OLDPC"), r"D:\Projects");
        assert_eq!(
            default_target(r"E:\Photos\2024", &drives, "OLDPC"),
            paths::join(&system, r"From OLDPC\E\Photos\2024")
        );
        assert_eq!(
            default_target(r"\\nas\share\Team", &drives, "OLDPC"),
            paths::join(&system, r"From OLDPC\nas_share\Team")
        );
    }

    #[test]
    fn keys_are_short_stable_hashes() {
        assert_eq!(key_for(r"D:\Projects"), key_for(r"d:\projects"));
        assert_eq!(key_for(r"D:\Projects").len(), 12);
    }
}
