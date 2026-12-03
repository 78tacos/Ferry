//! Per-user Windows look and feel, as groups of registry keys plus the files they refer to.

use std::collections::HashMap;
use std::path::Path;

use super::{get_sz, join_under, windows_dir};
use crate::engine::{CaptureContext, EntryStream, RestoreContext, RestoreFileOptions, ScanContext};
use crate::error::{CancelToken, Error, Result};
use crate::infrastructure::exclusions::wildcard_match;
use crate::infrastructure::fs_util::file_info;
use crate::infrastructure::known_folders::{self, KnownFolder};
use crate::infrastructure::registry::{CaptureFilter, RegKey, RegistryExport};
use crate::infrastructure::{elevation, paths};
use crate::migrators::Migrator;
use crate::model::{ConflictPolicy, InventoryItem, MachineInfo, MigrationCategory, UserProfileInfo};
use crate::packaging::{entry_after, entry_split_first};

pub struct PersonalizationMigrator;

struct RegSpec {
    path: &'static str,
    recursive: bool,
    only_values: Option<&'static [&'static str]>,
}

const fn reg(path: &'static str) -> RegSpec {
    RegSpec { path, recursive: false, only_values: None }
}

const fn reg_tree(path: &'static str) -> RegSpec {
    RegSpec { path, recursive: true, only_values: None }
}

const fn reg_only(path: &'static str, only_values: &'static [&'static str]) -> RegSpec {
    RegSpec { path, recursive: false, only_values: Some(only_values) }
}

struct FileSpec {
    base: KnownFolder,
    relative_dir: &'static str,
    pattern: &'static str,
    recursive: bool,
    min_build: i32,
}

struct SettingsGroup {
    key: &'static str,
    name: &'static str,
    description: &'static str,
    registry: &'static [RegSpec],
    files: &'static [FileSpec],
    warning: Option<&'static str>,
}

const WALLPAPER_KEY: &str = "wallpaper";
const WALLPAPER_STATE: &str = "personalization:wallpaper";
const WINDOWS_11_BUILD: i32 = 22000;

/// Package entries name groups by key and specs by their index here, so neither may be reordered.
const GROUPS: [SettingsGroup; 7] = [
    SettingsGroup {
        key: WALLPAPER_KEY,
        name: "Desktop background",
        description: "Your wallpaper picture and how it's fitted to the screen.",
        registry: &[
            reg_only(r"Control Panel\Desktop", &["WallPaper", "WallpaperStyle", "TileWallpaper"]),
            reg_only(r"Control Panel\Colors", &["Background"]),
            reg_only(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Wallpapers", &["BackgroundType"]),
        ],
        files: &[],
        warning: None,
    },
    SettingsGroup {
        key: "theme",
        name: "Colors and theme",
        description: "Light or dark mode, accent color and transparency.",
        registry: &[
            reg(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            reg(r"Software\Microsoft\Windows\DWM"),
            reg(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Accent"),
        ],
        files: &[],
        warning: None,
    },
    SettingsGroup {
        key: "input",
        name: "Mouse, keyboard and touchpad",
        description: "Pointer speed, button swap, cursor scheme, key repeat and touchpad gestures.",
        registry: &[
            reg(r"Control Panel\Mouse"),
            reg(r"Control Panel\Keyboard"),
            reg_tree(r"Control Panel\Cursors"),
            reg_tree(r"Software\Microsoft\Windows\CurrentVersion\PrecisionTouchPad"),
        ],
        files: &[],
        warning: None,
    },
    SettingsGroup {
        key: "regional",
        name: "Region, formats and keyboard layouts",
        description: "Date, time and number formats, display languages and input methods.",
        registry: &[reg_tree(r"Control Panel\International"), reg_tree("Keyboard Layout")],
        files: &[],
        warning: None,
    },
    SettingsGroup {
        key: "explorer",
        name: "File Explorer and taskbar options",
        description: "Show file extensions and hidden files, taskbar alignment and buttons, search box style.",
        registry: &[
            reg(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced"),
            reg(r"Software\Microsoft\Windows\CurrentVersion\Explorer\CabinetState"),
            reg_only(
                r"Software\Microsoft\Windows\CurrentVersion\Search",
                &["SearchboxTaskbarMode", "SearchboxTaskbarModeCache"],
            ),
            reg_only(
                r"Software\Microsoft\Windows\CurrentVersion\Explorer",
                &["ShowRecent", "ShowFrequent", "ShowCloudFilesInQuickAccess", "EnableAutoTray"],
            ),
        ],
        files: &[],
        warning: None,
    },
    SettingsGroup {
        key: "pins",
        name: "Taskbar and Start pins",
        description: "Programs pinned to the taskbar, and to Start on Windows 11.",
        registry: &[reg(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Taskband")],
        files: &[
            FileSpec {
                base: known_folders::ROAMING_APP_DATA,
                relative_dir: r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar",
                pattern: "*.lnk",
                recursive: false,
                min_build: 0,
            },
            FileSpec {
                base: known_folders::LOCAL_APP_DATA,
                relative_dir: r"Packages\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\LocalState",
                pattern: "start*.bin",
                recursive: false,
                min_build: WINDOWS_11_BUILD,
            },
        ],
        warning: Some(
            "Best effort: pins only show up for programs that are installed on the new PC, after signing in again.",
        ),
    },
    SettingsGroup {
        key: "accessibility",
        name: "Accessibility",
        description: "Text size, sticky keys, high contrast, cursor size and other ease-of-access settings.",
        registry: &[reg_tree(r"Control Panel\Accessibility"), reg_tree(r"Software\Microsoft\Accessibility")],
        files: &[],
        warning: None,
    },
];

fn group_of(item: &InventoryItem) -> Option<&'static SettingsGroup> {
    let key = item.prop("group")?;
    GROUPS.iter().find(|g| g.key == key)
}

impl Migrator for PersonalizationMigrator {
    fn id(&self) -> &'static str {
        "personalization"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::WindowsSettings
    }

    fn order(&self) -> i32 {
        13
    }

    fn scan(&self, ctx: &ScanContext, _cancel: &CancelToken) -> Result<()> {
        for user in &ctx.users {
            let Some(hive) = ctx.user_registry(user) else { continue };
            for group in &GROUPS {
                if !group.registry.iter().any(|r| hive.root.open_opt(r.path).is_some()) {
                    continue;
                }
                let mut item = self.new_item(
                    &format!("{}:{}", user.sid, group.key),
                    &user.account_name,
                    group.name,
                    Some(&user.sid),
                );
                item.description = Some(group.description.into());
                item.set_prop("group", group.key);
                item.size_bytes = 4096;
                if let Some(warning) = group.warning {
                    item.warnings.push(warning.into());
                }
                if group.key == WALLPAPER_KEY
                    && let Some(wallpaper) = wallpaper_file(&hive.root, user)
                {
                    item.description = Some(format!("{} ({})", group.description, paths::file_name(&wallpaper)));
                    item.size_bytes = file_info(Path::new(&wallpaper)).map(|i| i.length).unwrap_or(0);
                }
                ctx.add(item);
            }
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], cancel: &CancelToken) -> Result<()> {
        let source_build = build_of(&ctx.inventory.machine);
        for item in items {
            cancel.check()?;
            let group =
                group_of(item).ok_or_else(|| Error::msg(format!("{} has no known settings group.", item.id)))?;
            let (Some(hive), Some(user)) = (ctx.user_registry(item), ctx.user_of(item)) else { continue };
            let sid = item.user_sid.clone().unwrap_or_default();
            ctx.status(Some(item), None);

            if group.key == WALLPAPER_KEY
                && let Some(wallpaper) = wallpaper_file(&hive.root, user)
            {
                let name = match paths::file_name(&wallpaper) {
                    "TranscodedWallpaper" => "Wallpaper.jpg",
                    other => other,
                };
                let entry = self.entry(&[&sid, group.key, "wallpaper", name]);
                let meta = file_info(Path::new(&wallpaper)).map(|i| i.meta()).unwrap_or_default();
                ctx.capture_file(item, Path::new(&wallpaper), &entry, meta, None, cancel)?;
            }

            for (i, spec) in group.files.iter().enumerate() {
                if source_build < spec.min_build {
                    continue;
                }
                let base = user
                    .folder_paths
                    .get(spec.base.key)
                    .map(str::to_string)
                    .unwrap_or_else(|| paths::join(&user.profile_path, spec.base.default_relative_path));
                let dir = paths::join(&base, spec.relative_dir);
                if !Path::new(&dir).is_dir() {
                    continue;
                }
                for relative in list_files(&dir, spec.pattern, spec.recursive) {
                    let file = paths::join(&dir, &relative);
                    let entry = self.entry(&[&sid, group.key, "files", &i.to_string(), &relative]);
                    let meta = file_info(Path::new(&file)).map(|i| i.meta()).unwrap_or_default();
                    ctx.capture_file(item, Path::new(&file), &entry, meta, None, cancel)?;
                }
            }

            for (i, spec) in group.registry.iter().enumerate() {
                let only = spec.only_values;
                let value_filter =
                    |_: &str, name: &str| only.is_none_or(|o| o.iter().any(|v| v.eq_ignore_ascii_case(name)));
                let filter = CaptureFilter {
                    value_filter: only.is_some().then_some(&value_filter as &dyn Fn(&str, &str) -> bool),
                    recursive: spec.recursive,
                    ..CaptureFilter::default()
                };
                let entry = self.entry(&[&sid, group.key, "reg", &format!("{i}.json")]);
                ctx.capture_registry(item, &hive.root, "HKCU", spec.path, &entry, &filter)?;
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
        cancel: &CancelToken,
    ) -> Result<()> {
        let Some(target) = ctx.try_get_target_user(item) else { return Ok(()) };
        let Some(group) = group_of(item) else { return Ok(()) };
        let prefix = self.entry(&[item.user_sid.as_deref().unwrap_or_default(), group.key]);
        let rest = entry_after(entry.name(), &prefix)
            .map(str::to_string)
            .ok_or_else(|| Error::msg(format!("{} isn't part of this setting.", entry.name())))?;
        let (part, tail) = entry_split_first(&rest);
        let remap = ctx.remapper_for(item);

        match part {
            "wallpaper" => {
                let folder = paths::join(
                    &ctx.target_folder(target, known_folders::PICTURES),
                    &format!("Wallpapers from {}", ctx.source_computer()),
                );
                let Some(path) = join_under(ctx, item, entry, &folder, tail)? else { return Ok(()) };
                let options = RestoreFileOptions { policy: Some(ConflictPolicy::Overwrite), ..Default::default() };
                ctx.restore_file(entry, item, &path, &options, cancel)?;
                ctx.with_state::<HashMap<String, String>, _>(WALLPAPER_STATE, |restored| {
                    restored.insert(item.id.clone(), path)
                });
            }
            "files" => {
                let (index, relative) = entry_split_first(tail);
                let spec = index
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| group.files.get(i))
                    .ok_or_else(|| Error::msg(format!("{} isn't part of this setting.", entry.name())))?;
                if build_of(&ctx.target) < spec.min_build {
                    entry.skip()?;
                    return Ok(());
                }
                let root = paths::join(&ctx.target_folder(target, spec.base), spec.relative_dir);
                let Some(path) = join_under(ctx, item, entry, &root, relative)? else { return Ok(()) };
                let options = RestoreFileOptions {
                    remap: Some(remap),
                    policy: Some(ConflictPolicy::Overwrite),
                    ..Default::default()
                };
                ctx.restore_file(entry, item, &path, &options, cancel)?;
            }
            "reg" => {
                let spec = tail
                    .strip_suffix(".json")
                    .and_then(|i| i.parse::<usize>().ok())
                    .and_then(|i| group.registry.get(i))
                    .ok_or_else(|| Error::msg(format!("{} isn't part of this setting.", entry.name())))?;
                let mut export: RegistryExport = entry.read_json()?;
                // Only what this group captures: its own key (with subkeys only for a tree) and only its named
                // values, so a package can't use a setting to write somewhere else in the user's registry.
                if !spec.recursive {
                    export.keys.retain(|k| k.path.is_empty());
                }
                if let Some(only) = spec.only_values {
                    for key in &mut export.keys {
                        key.values.retain(|v| only.iter().any(|o| o.eq_ignore_ascii_case(&v.name)));
                    }
                }
                let Some(root) = ctx.user_registry(item, target) else { return Ok(()) };
                let wallpaper = ctx
                    .with_state::<HashMap<String, String>, _>(WALLPAPER_STATE, |restored| {
                        restored.get(&item.id).cloned()
                    })
                    .filter(|_| group.key == WALLPAPER_KEY);
                if let Some(wallpaper) = &wallpaper {
                    for value in export.keys.iter_mut().flat_map(|k| k.values.iter_mut()) {
                        if value.name.eq_ignore_ascii_case("WallPaper") {
                            value.s = Some(wallpaper.clone());
                        }
                    }
                }
                let result = root.apply(&export, ctx.journal, ctx.dry_run(), Some(&remap), Some(spec.path));
                for error in result.errors.into_iter().take(5) {
                    ctx.results.warn(item, error);
                }
                if let Some(wallpaper) = &wallpaper {
                    apply_wallpaper_now(ctx, target, wallpaper);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// The wallpaper image worth copying: the user's own picture, not a Windows stock one.
fn wallpaper_file(hive: &RegKey, user: &UserProfileInfo) -> Option<String> {
    let configured = hive.open_opt(r"Control Panel\Desktop").and_then(|k| get_sz(&k, "WallPaper"));
    if let Some(path) = configured.filter(|p| !p.is_empty()) {
        let path = known_folders::expand_for_user(&path, &user.profile_path);
        let exists = Path::new(&path).is_file();
        if exists && !known_folders::is_under(&path, &paths::join(&windows_dir(), "Web")) {
            return Some(path);
        }
        if exists {
            return None;
        }
    }
    // Spotlight, slideshows and deleted pictures leave only Windows' own processed copy.
    let roaming = user.folder_paths.get(known_folders::ROAMING_APP_DATA.key).unwrap_or("");
    let transcoded = paths::join(roaming, r"Microsoft\Windows\Themes\TranscodedWallpaper");
    Path::new(&transcoded).is_file().then_some(transcoded)
}

/// Files in `dir` whose name matches `pattern`, as paths relative to `dir`.
fn list_files(dir: &str, pattern: &str, recursive: bool) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![String::new()];
    while let Some(relative_dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(paths::join(dir, &relative_dir)) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if relative_dir.is_empty() { name.clone() } else { paths::join(&relative_dir, &name) };
            if kind.is_dir() {
                if recursive {
                    pending.push(relative);
                }
            } else if wildcard_match(pattern, &name) {
                found.push(relative);
            }
        }
    }
    found.sort();
    found
}

/// SystemParametersInfo only affects the calling user's session, so this is for the account running Ferry.
fn apply_wallpaper_now(ctx: &RestoreContext, target: &UserProfileInfo, path: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_SETDESKWALLPAPER, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SystemParametersInfoW,
    };
    if ctx.simulate_commands() || target.sid != elevation::current_user_sid() {
        return;
    }
    let mut wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call.
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            Some(wide.as_mut_ptr().cast()),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
    };
}

/// The Windows build number ("10.0.22631" → 22631), or 0 when unknown.
fn build_of(machine: &MachineInfo) -> i32 {
    let parts: Vec<&str> = machine.os_version.split('.').collect();
    if parts.len() >= 3 { parts[2].parse().unwrap_or(0) } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_come_from_the_third_version_part() {
        let machine = |v: &str| MachineInfo { os_version: v.into(), ..MachineInfo::default() };
        assert_eq!(build_of(&machine("10.0.22631")), 22631);
        assert_eq!(build_of(&machine("10.0.19045.1")), 19045);
        assert_eq!(build_of(&machine("10.0")), 0);
        assert_eq!(build_of(&machine("")), 0);
    }

    #[test]
    fn group_keys_match_1_0() {
        let keys: Vec<&str> = GROUPS.iter().map(|g| g.key).collect();
        assert_eq!(keys, ["wallpaper", "theme", "input", "regional", "explorer", "pins", "accessibility"]);
        let pins = &GROUPS[5];
        assert_eq!(pins.files[1].min_build, WINDOWS_11_BUILD);
        assert!(!pins.files.iter().any(|f| f.recursive));
    }

    #[test]
    fn pinned_files_are_matched_by_pattern() {
        let dir = crate::packaging::tests::temp_dir("pins");
        for name in ["Edge.lnk", "notes.txt", "start2.bin", "settings.bin"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("Deep.lnk"), b"x").unwrap();
        let root = dir.to_string_lossy().to_string();
        assert_eq!(list_files(&root, "*.lnk", false), ["Edge.lnk"]);
        assert_eq!(list_files(&root, "start*.bin", false), ["start2.bin"]);
        assert_eq!(list_files(&root, "*.lnk", true), ["Edge.lnk", r"sub\Deep.lnk"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
