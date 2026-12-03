//! Fonts that were added to the PC (for all users) or by a user (for just them). Windows' own fonts are recognised
//! because they are hard links into the component store; anything else is offered. Fonts the new PC already has
//! are left alone.

use std::collections::HashMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{compact_json, get_sz, is_rooted, join_under, windows_dir};
use crate::engine::{CaptureContext, EntryStream, FileOutcome, RestoreContext, RestoreFileOptions, ScanContext};
use crate::error::{CancelToken, Result};
use crate::infrastructure::fs_util::{file_info, link_count};
use crate::infrastructure::known_folders;
use crate::infrastructure::paths;
use crate::infrastructure::registry::{RegKey, RegValueData};
use crate::json::{self, CiMap};
use crate::migrators::Migrator;
use crate::model::{ConflictPolicy, InventoryItem, MigrationCategory};
use crate::time::TICKS_PER_DAY;

pub struct FontsMigrator;

const FONTS_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts";
const USER_FONTS_KEY: &str = r"Software\Microsoft\Windows NT\CurrentVersion\Fonts";

/// Programs like Office install their fonts in one go; a day with this many new fonts is a bundle, not the user.
const BUNDLE_SIZE: usize = 25;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct FontFile {
    pub registry_name: String,
    pub path: String,
    pub length: i64,
}

fn fonts_dir() -> String {
    paths::join(&windows_dir(), "Fonts")
}

impl Migrator for FontsMigrator {
    fn id(&self) -> &'static str {
        "fonts"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::WindowsSettings
    }

    fn order(&self) -> i32 {
        14
    }

    fn scan(&self, ctx: &ScanContext, _cancel: &CancelToken) -> Result<()> {
        let (added, bundled) = find_added_system_fonts();
        if !added.is_empty() {
            let mut item = self.new_item("system", "Fonts", &format!("Fonts added to this PC ({})", added.len()), None);
            fill(&mut item, &added);
            ctx.add(item);
        }
        if !bundled.is_empty() {
            let mut item =
                self.new_item("bundled", "Fonts", &format!("Fonts installed with programs ({})", bundled.len()), None);
            fill(&mut item, &bundled);
            item.selected_by_default = false;
            item.warnings.push(
                "These came with a program such as Microsoft Office and come back when it is reinstalled.".into(),
            );
            ctx.add(item);
        }

        for user in &ctx.users {
            let fonts = ctx.user_registry(user).map(|hive| read_user_fonts(&hive.root)).unwrap_or_default();
            if fonts.is_empty() {
                continue;
            }
            let mut item = self.new_item(
                &user.sid,
                "Fonts",
                &format!("Fonts installed by {} ({})", user.user_name, fonts.len()),
                Some(&user.sid),
            );
            fill(&mut item, &fonts);
            ctx.add(item);
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], cancel: &CancelToken) -> Result<()> {
        for item in items {
            let fonts: Vec<FontFile> = json::from_text(item.prop("fonts").unwrap_or("[]"))?;
            let folder = item.user_sid.clone().unwrap_or_else(|| "system".into());
            for font in &fonts {
                cancel.check()?;
                ctx.status(Some(item), Some(&font.registry_name));
                let path = Path::new(&font.path);
                let meta = file_info(path).map(|i| i.meta()).unwrap_or_default();
                let mut extra = CiMap::new();
                extra.insert("font", font.registry_name.clone());
                let name = self.entry(&[&folder, paths::file_name(&font.path)]);
                ctx.capture_file(item, path, &name, meta, Some(extra), cancel)?;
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
        let entry_path = entry.name().replace('/', "\\");
        let file_name = paths::file_name(&entry_path).to_string();
        let registry_name = entry
            .header()
            .get_meta("font")
            .map(str::to_string)
            .unwrap_or_else(|| paths::file_stem(&file_name).to_string());
        let options = RestoreFileOptions { policy: Some(ConflictPolicy::Skip), ..Default::default() };

        if item.user_sid.is_none() {
            let Some(target) = join_under(ctx, item, entry, &fonts_dir(), &file_name)? else { return Ok(()) };
            let registered = RegKey::hklm().open_opt(FONTS_KEY).is_some_and(|k| k.has_value(&registry_name));
            if Path::new(&target).is_file() || registered {
                entry.skip()?;
                ctx.results.file_skipped(item, None);
                return Ok(());
            }
            let outcome = ctx.restore_file(entry, item, &target, &options, cancel)?;
            if outcome == FileOutcome::Written && !ctx.dry_run() {
                ctx.machine_registry()?.set_value(
                    FONTS_KEY,
                    &RegValueData::string(&registry_name, &file_name),
                    ctx.journal,
                )?;
            }
            return Ok(());
        }

        let Some(user) = ctx.try_get_target_user(item) else { return Ok(()) };
        let folder = paths::join(&ctx.target_folder(user, known_folders::LOCAL_APP_DATA), r"Microsoft\Windows\Fonts");
        let Some(path) = join_under(ctx, item, entry, &folder, &file_name)? else { return Ok(()) };
        let outcome = ctx.restore_file(entry, item, &path, &options, cancel)?;
        if outcome == FileOutcome::Written
            && !ctx.dry_run()
            && let Some(root) = ctx.user_registry(item, user)
        {
            root.set_value(USER_FONTS_KEY, &RegValueData::string(&registry_name, &path), ctx.journal)?;
        }
        Ok(())
    }
}

fn fill(item: &mut InventoryItem, fonts: &[FontFile]) {
    item.description = Some(describe(fonts));
    item.size_bytes = fonts.iter().map(|f| f.length).sum();
    item.file_count = fonts.len() as i32;
    item.set_prop("fonts", compact_json(fonts));
}

fn describe(fonts: &[FontFile]) -> String {
    let mut names: Vec<String> = Vec::new();
    for font in fonts {
        let name = font.registry_name.replace(" (TrueType)", "").replace(" (OpenType)", "");
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.truncate(6);
    names.join(", ") + if fonts.len() > 6 { ", …" } else { "" }
}

/// Fonts Windows didn't ship. Windows' own fonts are hard links into the component store (WinSxS), so a font file
/// with a single link was added later — by the user (a few at a time) or by a program (a big batch on one day).
fn find_added_system_fonts() -> (Vec<FontFile>, Vec<FontFile>) {
    let Some(key) = RegKey::hklm().open_opt(FONTS_KEY) else { return (Vec::new(), Vec::new()) };
    let dir = fonts_dir();
    let mut fonts: Vec<(FontFile, i64)> = Vec::new();
    for name in key.value_names().unwrap_or_default() {
        let Some(file) = get_sz(&key, &name).filter(|f| !f.is_empty()) else { continue };
        let path = if is_rooted(&file) { file } else { paths::join(&dir, &file) };
        if !Path::new(&path).is_file() || link_count(Path::new(&path)) != 1 {
            continue;
        }
        let Ok(info) = file_info(Path::new(&path)) else { continue };
        let day = info.created.ticks() / TICKS_PER_DAY;
        fonts.push((FontFile { registry_name: name, path, length: info.length }, day));
    }
    split_bundles(fonts)
}

/// Splits fonts into those added one by one and those that arrived [`BUNDLE_SIZE`] or more on the same day.
fn split_bundles(fonts: Vec<(FontFile, i64)>) -> (Vec<FontFile>, Vec<FontFile>) {
    let mut per_day: HashMap<i64, usize> = HashMap::new();
    for (_, day) in &fonts {
        *per_day.entry(*day).or_default() += 1;
    }
    let (bundled, added): (Vec<_>, Vec<_>) = fonts.into_iter().partition(|(_, day)| per_day[day] >= BUNDLE_SIZE);
    (added.into_iter().map(|(f, _)| f).collect(), bundled.into_iter().map(|(f, _)| f).collect())
}

fn read_user_fonts(hive: &RegKey) -> Vec<FontFile> {
    let Some(key) = hive.open_opt(USER_FONTS_KEY) else { return Vec::new() };
    let mut fonts = Vec::new();
    for name in key.value_names().unwrap_or_default() {
        let Some(path) = get_sz(&key, &name) else { continue };
        if !Path::new(&path).is_file() {
            continue;
        }
        let length = file_info(Path::new(&path)).map(|i| i.length).unwrap_or(0);
        fonts.push(FontFile { registry_name: name, path, length });
    }
    fonts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn font(name: &str) -> FontFile {
        FontFile { registry_name: name.into(), path: format!(r"C:\Windows\Fonts\{name}.ttf"), length: 10 }
    }

    #[test]
    fn descriptions_list_distinct_names_without_the_format() {
        let fonts = vec![font("Fira Code (TrueType)"), font("Fira Code (OpenType)"), font("Inter (TrueType)")];
        assert_eq!(describe(&fonts), "Fira Code, Inter");
        let many: Vec<FontFile> = (0..8).map(|i| font(&format!("F{i}"))).collect();
        assert_eq!(describe(&many), "F0, F1, F2, F3, F4, F5, …");
    }

    #[test]
    fn a_day_with_many_new_fonts_is_a_bundle() {
        let mut fonts: Vec<(FontFile, i64)> = (0..BUNDLE_SIZE).map(|i| (font(&format!("Office{i}")), 100)).collect();
        fonts.push((font("Mine"), 101));
        let (added, bundled) = split_bundles(fonts);
        assert_eq!(added.iter().map(|f| f.registry_name.as_str()).collect::<Vec<_>>(), ["Mine"]);
        assert_eq!(bundled.len(), BUNDLE_SIZE);
        assert_eq!(
            compact_json(&added),
            r#"[{"registryName":"Mine","path":"C:\\Windows\\Fonts\\Mine.ttf","length":10}]"#
        );
    }
}
