//! Each user's Documents, Desktop, Pictures… plus other folders and files in their profile (.ssh, source,
//! .gitconfig). Lands in the target user's matching known folders, wherever those are (OneDrive, redirected,
//! another drive).

use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::Migrator;
use crate::engine::{CaptureContext, EntryStream, RestoreContext, RestoreFileOptions, ScanContext};
use crate::error::{CancelToken, Result};
use crate::infrastructure::exclusions::ExclusionRules;
use crate::infrastructure::fs_util::{ATTR_REPARSE_POINT, FileInfo};
use crate::infrastructure::known_folders;
use crate::infrastructure::paths;
use crate::infrastructure::walker::{Walker, is_cloud_only};
use crate::model::{InventoryItem, MigrationCategory};
use crate::packaging::{EntryKind, FileMeta, entry_after, entry_split_first};

const KNOWN_FOLDER_KIND: &str = "kf";
const PROFILE_FOLDER_KIND: &str = "p";
const PROFILE_ROOT_KIND: &str = "r";

/// Profile folders that are Windows plumbing, handled elsewhere, or legacy junctions.
const SKIPPED_PROFILE_FOLDERS: &[&str] = &[
    "AppData",
    "Application Data",
    "Cookies",
    "Local Settings",
    "My Documents",
    "NetHood",
    "PrintHood",
    "Recent",
    "SendTo",
    "Start Menu",
    "Templates",
    "MicrosoftEdgeBackups",
    "IntelGraphicsProfiles",
    "Tracing",
    "ansel",
    "OneDriveTemp",
    "3D Objects",
    ".ms-ad",
    "Creative Cloud Files",
];

/// Tool caches in the profile root: re-downloadable, often huge, so offered but not ticked.
const CACHE_PROFILE_FOLDERS: &[&str] = &[
    ".nuget",
    ".cache",
    ".gradle",
    ".m2",
    ".npm",
    ".rustup",
    ".android",
    ".dotnet",
    ".templateengine",
    ".vscode-server",
    "scoop",
    ".pyenv",
    ".conda",
    "anaconda3",
    "miniconda3",
    ".ollama",
    ".lmstudio",
    ".docker",
    ".minikube",
    "go",
];

const PROFILE_ROOT_FILE_EXCLUSIONS: &[&str] =
    &["NTUSER*", "ntuser*", "*.blf", "*.regtrans-ms", "*.LOG1", "*.LOG2", "UsrClass*", "Sti_Trace.log", "*.lnk"];

fn contains_ci(list: &[&str], name: &str) -> bool {
    list.iter().any(|n| n.eq_ignore_ascii_case(name))
}

pub struct UserFilesMigrator;

/// The target's own desktop.ini decides how a known folder looks; never overwrite it.
fn folder_rules(base: &ExclusionRules) -> ExclusionRules {
    base.with(&[r"\desktop.ini"])
}

struct RootFile {
    path: PathBuf,
    name: String,
    meta: FileMeta,
}

fn root_files(profile_path: &str, rules: &ExclusionRules) -> Vec<RootFile> {
    let excluded = rules.with(PROFILE_ROOT_FILE_EXCLUSIONS);
    let Ok(entries) = fs::read_dir(profile_path) else { return Vec::new() };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else { continue };
        if metadata.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let attributes = metadata.file_attributes();
        if excluded.is_excluded(&name) || is_cloud_only(attributes) || attributes & ATTR_REPARSE_POINT != 0 {
            continue;
        }
        files.push(RootFile { path: entry.path(), name, meta: FileInfo::from_metadata(&metadata).meta() });
    }
    files
}

pub(crate) fn safe_directories(path: &str) -> Vec<PathBuf> {
    fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() || t.is_symlink()))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default()
}

/// Symbolic links and junctions (unreadable counts as a link: skip it).
pub(crate) fn is_link(dir: &Path) -> bool {
    fs::symlink_metadata(dir).map(|m| m.file_type().is_symlink()).unwrap_or(true)
}

/// Measures folders on threads (one per folder) and fills in the items' sizes.
pub(crate) fn measure_all(jobs: Vec<(InventoryItem, String, ExclusionRules)>) -> Vec<InventoryItem> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = jobs
            .into_iter()
            .map(|(mut item, path, rules)| {
                scope.spawn(move || {
                    let stats = Walker::measure(Path::new(&path), Some(&rules));
                    item.size_bytes = stats.bytes;
                    item.file_count = stats.files;
                    item
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

impl Migrator for UserFilesMigrator {
    fn id(&self) -> &'static str {
        "files"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::Files
    }

    fn order(&self) -> i32 {
        90
    }

    fn scan(&self, ctx: &ScanContext, cancel: &CancelToken) -> Result<()> {
        for user in &ctx.users {
            cancel.check()?;
            ctx.status(&format!("Measuring {}'s files", user.user_name));
            let mut known_paths: Vec<String> = Vec::new();
            let mut jobs: Vec<(InventoryItem, String, ExclusionRules)> = Vec::new();

            for folder in known_folders::USER_CONTENT {
                let path = user
                    .folder_paths
                    .get(folder.key)
                    .map(str::to_string)
                    .unwrap_or_else(|| paths::join(&user.profile_path, folder.default_relative_path));
                known_paths.push(path.clone());
                if !Path::new(&path).is_dir() {
                    continue;
                }
                let mut item = self.new_item(
                    &format!("{}:{KNOWN_FOLDER_KIND}:{}", user.sid, folder.key),
                    &user.account_name,
                    folder.display_name,
                    Some(&user.sid),
                );
                item.description = Some(path.clone());
                item.set_prop("path", path.as_str());
                item.set_prop("kind", KNOWN_FOLDER_KIND);
                item.set_prop("folder", folder.key);
                if path.starts_with(r"\\") {
                    item.selected_by_default = false;
                    item.warnings.push(format!(
                        "This folder is redirected to {path} on a server, so the files stay there. Point the new PC at the same location instead."
                    ));
                } else if user.one_drive_roots.iter().any(|r| known_folders::is_under(&path, r)) {
                    item.selected_by_default = false;
                    item.warnings.push(
                        "Backed up by OneDrive. Sign in to OneDrive on the new PC and it will sync these files. \
                         Files that are only in the cloud are never copied."
                            .into(),
                    );
                }
                jobs.push((item, path, folder_rules(&ctx.exclusions)));
            }

            for dir in safe_directories(&user.profile_path) {
                let dir_text = dir.to_string_lossy().into_owned();
                let name = paths::file_name(&dir_text).to_string();
                if contains_ci(SKIPPED_PROFILE_FOLDERS, &name)
                    || known_paths.iter().any(|k| k.eq_ignore_ascii_case(&dir_text))
                    || user.one_drive_roots.iter().any(|r| r.eq_ignore_ascii_case(&dir_text))
                    || paths::starts_with_ci(&name, "OneDrive")
                    || is_link(&dir)
                {
                    continue;
                }
                let mut item = self.new_item(
                    &format!("{}:{PROFILE_FOLDER_KIND}:{name}", user.sid),
                    &user.account_name,
                    &name,
                    Some(&user.sid),
                );
                item.description = Some(dir_text.clone());
                item.set_prop("path", dir_text.as_str());
                item.set_prop("kind", PROFILE_FOLDER_KIND);
                item.set_prop("folder", name.as_str());
                if contains_ci(CACHE_PROFILE_FOLDERS, &name) {
                    item.selected_by_default = false;
                    item.warnings.push(
                        "Looks like a download cache for developer tools; it is rebuilt automatically when needed."
                            .into(),
                    );
                }
                jobs.push((item, dir_text, ctx.exclusions.clone()));
            }

            let root = root_files(&user.profile_path, &ctx.exclusions);
            if !root.is_empty() {
                let mut item = self.new_item(
                    &format!("{}:{PROFILE_ROOT_KIND}", user.sid),
                    &user.account_name,
                    "Files in the user folder",
                    Some(&user.sid),
                );
                item.description = Some(format!(
                    "{} files directly in {}, such as settings files for developer tools.",
                    root.len(),
                    user.profile_path
                ));
                item.set_prop("path", user.profile_path.as_str());
                item.set_prop("kind", PROFILE_ROOT_KIND);
                item.file_count = root.len() as i32;
                item.size_bytes = root.iter().map(|f| f.meta.length).sum();
                ctx.add(item);
            }

            for mut item in measure_all(jobs) {
                if item.file_count == 0 && item.warnings.is_empty() {
                    item.selected_by_default = false;
                }
                ctx.add(item);
            }
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], cancel: &CancelToken) -> Result<()> {
        for item in items {
            cancel.check()?;
            let path = item.prop("path").unwrap_or_default().to_string();
            let sid = item.user_sid.clone().unwrap_or_default();
            let folder = item.prop("folder").unwrap_or_default().to_string();
            match item.prop("kind") {
                Some(KNOWN_FOLDER_KIND) => {
                    let rules = folder_rules(&ctx.exclusions);
                    let prefix = self.entry(&[&sid, KNOWN_FOLDER_KIND, &folder]);
                    ctx.capture_folder(item, Path::new(&path), &prefix, Some(&rules), cancel)?;
                }
                Some(PROFILE_FOLDER_KIND) => {
                    let prefix = self.entry(&[&sid, PROFILE_FOLDER_KIND, &folder]);
                    ctx.capture_folder(item, Path::new(&path), &prefix, None, cancel)?;
                }
                Some(PROFILE_ROOT_KIND) => {
                    for file in root_files(&path, &ctx.exclusions.clone()) {
                        ctx.status(Some(item), Some(&file.name));
                        let name = self.entry(&[&sid, PROFILE_ROOT_KIND, &file.name]);
                        ctx.capture_file(item, &file.path, &name, file.meta, None, cancel)?;
                    }
                }
                _ => {}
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

        // files/<sid>/<kind>/<key>/<relative>  or  files/<sid>/r/<file>
        let prefix = self.entry(&[item.user_sid.as_deref().unwrap_or_default()]);
        let Some(rest) = entry_after(entry.name(), &prefix) else { return Ok(()) };
        let (kind, tail) = entry_split_first(rest);
        let logical_path = match kind {
            KNOWN_FOLDER_KIND => {
                let (folder_key, relative) = entry_split_first(tail);
                let root = match known_folders::by_key(folder_key) {
                    Some(folder) => ctx.target_folder(target, folder),
                    None => paths::join(&target.profile_path, folder_key),
                };
                paths::join(&root, relative)
            }
            PROFILE_FOLDER_KIND => {
                let (folder_name, relative) = entry_split_first(tail);
                paths::join(&paths::join(&target.profile_path, folder_name), relative)
            }
            PROFILE_ROOT_KIND => paths::join(&target.profile_path, tail),
            _ => return Ok(()),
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
