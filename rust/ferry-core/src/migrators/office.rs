//! Outlook signatures and data files, Office templates, dictionaries, startup add-ins and ribbon customizations,
//! and Sticky Notes. Each is a set of files under the user's AppData plus, for signatures, a registry key.

use std::collections::HashSet;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::appdata::source_folder;
use super::{Migrator, join_under};
use crate::engine::{CaptureContext, EntryStream, FileOutcome, RestoreContext, RestoreFileOptions, ScanContext};
use crate::error::{CancelToken, Result};
use crate::infrastructure::exclusions::wildcard_match;
use crate::infrastructure::format;
use crate::infrastructure::fs_util::{ATTR_REPARSE_POINT, FileInfo};
use crate::infrastructure::known_folders::{DOCUMENTS, KnownFolder, LOCAL_APP_DATA, ROAMING_APP_DATA};
use crate::infrastructure::paths;
use crate::infrastructure::registry::{CaptureFilter, RegistryExport};
use crate::infrastructure::running_apps;
use crate::infrastructure::walker::{Walker, is_cloud_only};
use crate::model::{ConflictPolicy, InventoryItem, MigrationCategory, UserProfileInfo};
use crate::packaging::{FileMeta, entry_after, entry_split_first};

struct FileSet {
    base: KnownFolder,
    relative_dir: &'static str,
    pattern: &'static str,
    recursive: bool,
}

const fn all(base: KnownFolder, relative_dir: &'static str) -> FileSet {
    FileSet { base, relative_dir, pattern: "*", recursive: true }
}

const fn top(base: KnownFolder, relative_dir: &'static str, pattern: &'static str) -> FileSet {
    FileSet { base, relative_dir, pattern, recursive: false }
}

struct OfficeGroup {
    key: &'static str,
    name: &'static str,
    description: &'static str,
    files: &'static [FileSet],
    registry_keys: &'static [&'static str],
    process: Option<&'static str>,
    warning: Option<&'static str>,
    policy: ConflictPolicy,
}

const GROUPS: &[OfficeGroup] = &[
    OfficeGroup {
        key: "signatures",
        name: "Outlook signatures",
        description: "Your email signatures, and which ones Outlook uses for new messages and replies.",
        files: &[all(ROAMING_APP_DATA, r"Microsoft\Signatures")],
        registry_keys: &[r"Software\Microsoft\Office\16.0\Common\MailSettings"],
        process: None,
        warning: None,
        policy: ConflictPolicy::Overwrite,
    },
    OfficeGroup {
        key: "pst",
        name: "Outlook data files (.pst)",
        description: "Archives and personal folders kept in Outlook's own folder.",
        files: &[
            top(LOCAL_APP_DATA, r"Microsoft\Outlook", "*.pst"),
            top(ROAMING_APP_DATA, r"Microsoft\Outlook", "*.pst"),
        ],
        registry_keys: &[],
        process: Some("outlook"),
        warning: Some(
            "Outlook doesn't open moved data files by itself: the report says where they went so you can add them (File > Open & Export > Open Outlook Data File).",
        ),
        policy: ConflictPolicy::KeepBoth,
    },
    OfficeGroup {
        key: "templates",
        name: "Office templates",
        description: "Normal.dotm (Word's default formatting and macros), email templates and your own templates.",
        files: &[
            all(ROAMING_APP_DATA, r"Microsoft\Templates"),
            all(ROAMING_APP_DATA, r"Microsoft\Document Building Blocks"),
        ],
        registry_keys: &[],
        process: Some("winword"),
        warning: None,
        policy: ConflictPolicy::Overwrite,
    },
    OfficeGroup {
        key: "proofing",
        name: "Custom dictionaries and AutoCorrect",
        description: "Words you've added to the spelling dictionary and AutoCorrect entries.",
        files: &[all(ROAMING_APP_DATA, r"Microsoft\UProof"), top(ROAMING_APP_DATA, r"Microsoft\Office", "*.acl")],
        registry_keys: &[],
        process: None,
        warning: None,
        policy: ConflictPolicy::Overwrite,
    },
    OfficeGroup {
        key: "startup",
        name: "Excel and Word startup files",
        description: "Personal macro workbook (PERSONAL.XLSB), startup templates and add-ins.",
        files: &[
            all(ROAMING_APP_DATA, r"Microsoft\Excel\XLSTART"),
            all(ROAMING_APP_DATA, r"Microsoft\Word\STARTUP"),
            all(ROAMING_APP_DATA, r"Microsoft\AddIns"),
        ],
        registry_keys: &[],
        process: Some("excel"),
        warning: None,
        policy: ConflictPolicy::Overwrite,
    },
    OfficeGroup {
        key: "ribbon",
        name: "Office ribbon and Quick Access Toolbar",
        description: "Customized ribbons and toolbars in Word, Excel, Outlook and PowerPoint.",
        files: &[top(LOCAL_APP_DATA, r"Microsoft\Office", "*.officeUI")],
        registry_keys: &[],
        process: None,
        warning: None,
        policy: ConflictPolicy::Overwrite,
    },
    OfficeGroup {
        key: "stickynotes",
        name: "Sticky Notes",
        description: "Notes kept on this PC. Notes synced with a Microsoft account come back by signing in instead.",
        files: &[top(
            LOCAL_APP_DATA,
            r"Packages\Microsoft.MicrosoftStickyNotes_8wekyb3d8bbwe\LocalState",
            "plum.sqlite*",
        )],
        registry_keys: &[],
        process: Some("Microsoft.Notes"),
        warning: None,
        policy: ConflictPolicy::Overwrite,
    },
];

fn group_by_key(key: &str) -> Option<&'static OfficeGroup> {
    GROUPS.iter().find(|g| g.key == key)
}

struct OfficeFile {
    path: PathBuf,
    /// Relative to the set's root.
    relative: String,
    name: String,
    meta: FileMeta,
}

fn set_root(user: &UserProfileInfo, set: &FileSet) -> String {
    paths::join(&source_folder(user, set.base), set.relative_dir)
}

fn wanted(set: &FileSet, name: &str, attributes: u32) -> bool {
    !name.starts_with("~$")
        && !is_cloud_only(attributes)
        && attributes & ATTR_REPARSE_POINT == 0
        && (set.pattern == "*" || wildcard_match(set.pattern, name))
}

fn set_files(user: &UserProfileInfo, set: &FileSet) -> Vec<OfficeFile> {
    let root = set_root(user, set);
    if set.recursive {
        return Walker::new(Path::new(&root), None, None)
            .filter(|e| !e.is_directory)
            .filter_map(|e| {
                let name = paths::file_name(&e.relative_path).to_string();
                wanted(set, &name, e.attributes).then(|| OfficeFile {
                    meta: e.meta(),
                    path: e.full_path,
                    relative: e.relative_path,
                    name,
                })
            })
            .collect();
    }
    let Ok(entries) = fs::read_dir(&root) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            if metadata.is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            wanted(set, &name, metadata.file_attributes()).then(|| OfficeFile {
                path: entry.path(),
                relative: name.clone(),
                name,
                meta: FileInfo::from_metadata(&metadata).meta(),
            })
        })
        .collect()
}

fn group_files(user: &UserProfileInfo, group: &OfficeGroup) -> Vec<OfficeFile> {
    group.files.iter().flat_map(|set| set_files(user, set)).collect()
}

#[derive(Default)]
struct RestoreState {
    checked: HashSet<String>,
    restored_psts: Vec<String>,
}

pub struct OfficeMigrator;

impl Migrator for OfficeMigrator {
    fn id(&self) -> &'static str {
        "office"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::BrowsersAndEmail
    }

    fn order(&self) -> i32 {
        45
    }

    fn scan(&self, ctx: &ScanContext, cancel: &CancelToken) -> Result<()> {
        for user in &ctx.users {
            cancel.check()?;
            for group in GROUPS {
                let files = group_files(user, group);
                if files.is_empty() {
                    continue;
                }
                let mut item = self.new_item(
                    &format!("{}:{}", user.sid, group.key),
                    &user.account_name,
                    group.name,
                    Some(&user.sid),
                );
                let mut description = group.description.to_string();
                if group.key == "pst" {
                    let list: Vec<String> =
                        files.iter().map(|f| format!("{} ({})", f.name, format::bytes(f.meta.length))).collect();
                    description = format!("{description} {}", list.join(", "));
                }
                item.description = Some(description);
                item.set_prop("group", group.key);
                item.size_bytes = files.iter().map(|f| f.meta.length).sum();
                item.file_count = files.len() as i32;
                if let Some(warning) = group.warning {
                    item.warnings.push(warning.into());
                }
                ctx.add(item);
            }

            // Data files in Documents travel with Documents; just point them out.
            if let Some(documents) = user.folder_paths.get(DOCUMENTS.key) {
                let outlook_files = paths::join(documents, "Outlook Files");
                let has_pst = fs::read_dir(&outlook_files).is_ok_and(|entries| {
                    entries.flatten().any(|e| {
                        e.file_type().is_ok_and(|t| t.is_file())
                            && wildcard_match("*.pst", &e.file_name().to_string_lossy())
                    })
                });
                if has_pst {
                    ctx.warn(format!(
                        "{} has Outlook data files in {outlook_files}; they move with Documents.",
                        user.user_name
                    ));
                }
            }
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], cancel: &CancelToken) -> Result<()> {
        for item in items {
            let Some(group) = item.prop("group").and_then(group_by_key) else { continue };
            let Some(user) = ctx.user_of(item) else { continue };
            let sid = item.user_sid.as_deref().unwrap_or_default();
            for (i, set) in group.files.iter().enumerate() {
                let index = i.to_string();
                for file in set_files(user, set) {
                    cancel.check()?;
                    ctx.status(Some(item), Some(&file.name));
                    let name = self.entry(&[sid, group.key, &index, &file.relative]);
                    ctx.capture_file(item, &file.path, &name, file.meta, None, cancel)?;
                }
            }
            if group.registry_keys.is_empty() {
                continue;
            }
            let Some(hive) = ctx.user_registry(item) else { continue };
            for (i, key) in group.registry_keys.iter().enumerate() {
                let name = self.entry(&[sid, group.key, "reg", &format!("{i}.json")]);
                ctx.capture_registry(item, &hive.root, "HKCU", key, &name, &CaptureFilter::default())?;
            }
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
        let Some(group) = item.prop("group").and_then(group_by_key) else { return Ok(()) };

        let first = ctx.with_state::<RestoreState, _>(self.id(), |s| s.checked.insert(item.id.clone()));
        if first
            && !ctx.simulate_commands()
            && let Some(process) = group.process
            && let Some(problem) = running_apps::ensure_closed(process, ctx.options.close_running_apps, cancel)?
        {
            ctx.results.mark_failed(item, problem);
            return Ok(());
        }

        let prefix = self.entry(&[item.user_sid.as_deref().unwrap_or_default(), group.key]);
        let Some(rest) = entry_after(entry.name(), &prefix).map(str::to_string) else { return Ok(()) };
        let (part, relative) = entry_split_first(&rest);
        if part == "reg" {
            let export: RegistryExport = entry.read_json()?;
            if let Some(root) = ctx.user_registry(item, target) {
                let remap = ctx.remapper_for(item);
                let result = root.apply(&export, ctx.journal, ctx.dry_run(), Some(&remap), None);
                for error in result.errors.iter().take(10) {
                    ctx.results.warn(item, error.clone());
                }
            }
            return Ok(());
        }

        let Some(set) = part.parse::<usize>().ok().and_then(|i| group.files.get(i)) else { return Ok(()) };
        let root = paths::join(&ctx.target_folder(target, set.base), set.relative_dir);
        let Some(path) = join_under(ctx, item, entry, &root, relative)? else { return Ok(()) };
        ctx.status(Some(item), Some(&path));
        let options = RestoreFileOptions {
            remap: Some(ctx.remapper_for(item)),
            policy: Some(group.policy),
            ..Default::default()
        };
        let outcome = ctx.restore_file(entry, item, &path, &options, cancel)?;
        if group.key == "pst"
            && matches!(
                outcome,
                FileOutcome::Written | FileOutcome::KeptBoth | FileOutcome::Replaced | FileOutcome::SkippedIdentical
            )
        {
            ctx.with_state::<RestoreState, _>(self.id(), |s| s.restored_psts.push(path));
        }
        Ok(())
    }

    fn complete_restore(&self, ctx: &RestoreContext, _items: &[InventoryItem], _cancel: &CancelToken) -> Result<()> {
        let paths = ctx.with_state::<RestoreState, _>(self.id(), |s| std::mem::take(&mut s.restored_psts));
        for path in paths {
            ctx.results.manual_step(format!(
                "In Outlook, open the data file {path} (File > Open & Export > Open Outlook Data File)."
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_group_has_files_and_unique_key() {
        let mut keys = HashSet::new();
        for group in GROUPS {
            assert!(keys.insert(group.key), "duplicate {}", group.key);
            assert!(!group.files.is_empty());
        }
        assert!(group_by_key("pst").is_some_and(|g| g.policy == ConflictPolicy::KeepBoth));
    }

    #[test]
    fn wanted_skips_owner_files_and_applies_pattern() {
        let pst = &GROUPS[1].files[0];
        assert!(wanted(pst, "Archive.PST", 0));
        assert!(!wanted(pst, "Archive.ost", 0));
        assert!(!wanted(pst, "~$Archive.pst", 0));
        assert!(!wanted(pst, "Archive.pst", ATTR_REPARSE_POINT));
    }
}
