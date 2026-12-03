//! Each kind of thing Ferry can move (files, Wi-Fi networks, printers…) is a migrator.

pub mod appdata;
pub mod apps;
pub mod browsers;
pub mod files;
pub mod folders;
pub mod office;
pub mod windows;

use crate::engine::{CaptureContext, EntryStream, RestoreContext, ScanContext};
use crate::error::{CancelToken, Result};
use crate::infrastructure::package_paths;
use crate::model::{InventoryItem, MigrationCategory};
use crate::packaging::entry_name;

/// One kind of thing Ferry can move. A migrator finds items on the old PC, writes the selected ones into the
/// package, and applies the package entries it owns on the new PC. Entry names it writes must start with "<id>/".
pub trait Migrator: Send + Sync {
    fn id(&self) -> &'static str;
    fn category(&self) -> MigrationCategory;

    /// Lower runs first, for both capture and restore. Settings before apps before files.
    fn order(&self) -> i32;

    fn scan(&self, ctx: &ScanContext, cancel: &CancelToken) -> Result<()>;

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], cancel: &CancelToken) -> Result<()>;

    /// Called for each entry of a selected item, in package order, as it arrives.
    fn restore_entry(
        &self,
        ctx: &RestoreContext,
        item: &InventoryItem,
        entry: &mut EntryStream,
        cancel: &CancelToken,
    ) -> Result<()>;

    /// Called once after the whole package has been read, for work that needs everything (or runs long, like
    /// installs).
    fn complete_restore(&self, _ctx: &RestoreContext, _items: &[InventoryItem], _cancel: &CancelToken) -> Result<()> {
        Ok(())
    }

    /// A new item owned by this migrator with an id of "<id>:<key>".
    fn new_item(&self, key: &str, group: &str, name: &str, user_sid: Option<&str>) -> InventoryItem {
        InventoryItem {
            id: format!("{}:{key}", self.id()),
            migrator_id: self.id().to_string(),
            category: self.category(),
            group: group.to_string(),
            name: name.to_string(),
            user_sid: user_sid.map(str::to_string),
            ..InventoryItem::default()
        }
    }

    /// "<id>/<part>/<part>…" for entries this migrator writes.
    fn entry(&self, parts: &[&str]) -> String {
        let mut all = vec![self.id()];
        all.extend_from_slice(parts);
        entry_name(&all)
    }
}

/// The destination for one package entry: `root` plus `relative`. None when `relative` would leave `root`: the entry
/// is counted as a failed file, its content is discarded, and the rest of the restore continues.
pub(crate) fn join_under(
    ctx: &RestoreContext,
    item: &InventoryItem,
    entry: &mut EntryStream,
    root: &str,
    relative: &str,
) -> Result<Option<String>> {
    if let Some(path) = package_paths::try_combine_under(root, relative) {
        return Ok(Some(path));
    }
    let shown = if relative.is_empty() { entry.name().to_string() } else { relative.to_string() };
    ctx.results.file_failed(item, &shown, "it points outside the destination folder, so it was not restored.");
    entry.skip()?;
    Ok(None)
}

/// Every migrator Ferry ships with. Order of restore is by [`Migrator::order`], not by this list.
pub fn create_all() -> Vec<Box<dyn Migrator>> {
    vec![
        Box::new(windows::WifiMigrator),
        Box::new(windows::PrintersMigrator),
        Box::new(windows::MappedDrivesMigrator),
        Box::new(windows::PersonalizationMigrator),
        Box::new(windows::FontsMigrator),
        Box::new(windows::DefaultAppsMigrator),
        Box::new(apps::ApplicationsMigrator),
        Box::new(appdata::AppSettingsMigrator),
        Box::new(browsers::BrowsersMigrator),
        Box::new(office::OfficeMigrator),
        Box::new(windows::EnvironmentMigrator),
        Box::new(files::UserFilesMigrator),
        Box::new(folders::FoldersMigrator::default()),
    ]
}
