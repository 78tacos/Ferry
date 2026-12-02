//! What Ferry finds, moves and reports. Field names and JSON match Ferry 1.0, so inventories, plans and
//! reports are interchangeable between the C# and Rust versions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::json::CiMap;
use crate::string_enum;
use crate::time::Timestamp;

string_enum! {
    /// The top-level groups items are shown under, in the order they are migrated.
    pub enum MigrationCategory { WindowsSettings, Applications, AppSettings, BrowsersAndEmail, Files }
}

impl MigrationCategory {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::WindowsSettings => "Windows settings",
            Self::Applications => "Applications",
            Self::AppSettings => "Application settings",
            Self::BrowsersAndEmail => "Browsers, Office & email",
            Self::Files => "Files & folders",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::WindowsSettings => {
                "Wi-Fi networks, printers, mapped drives, wallpaper, theme, taskbar, fonts and more."
            }
            Self::Applications => {
                "Programs installed on the old PC. Reinstalled fresh with winget, or copied as-is (experimental)."
            }
            Self::AppSettings => "Per-user program settings stored in AppData and the registry.",
            Self::BrowsersAndEmail => {
                "Browser profiles and bookmarks, Outlook signatures and data files, Office customizations."
            }
            Self::Files => "Documents, Desktop, Pictures and other folders.",
        }
    }
}

/// The kinds of handling a user can pick for an item. Only applications offer a choice today.
pub mod item_modes {
    pub const WINGET: &str = "winget";
    pub const COPY: &str = "copy";
    pub const SKIP: &str = "skip";

    pub fn display_name(mode: &str) -> &str {
        match mode {
            WINGET => "Reinstall with winget",
            COPY => "Copy program files (experimental)",
            SKIP => "Don't install",
            other => other,
        }
    }
}

fn yes() -> bool {
    true
}

fn one() -> i32 {
    1
}

/// One selectable thing that can be migrated: a folder, an app, a Wi-Fi network, a settings group.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct InventoryItem {
    /// Stable id, unique within an inventory: "<migrator>:<key>".
    pub id: String,
    pub migrator_id: String,
    pub category: MigrationCategory,
    /// Sub-heading inside the category, e.g. a user name or "Wi-Fi networks".
    pub group: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The source user this item belongs to, if any. Restore maps it to a target user.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_sid: Option<String>,
    pub size_bytes: i64,
    pub file_count: i32,
    #[serde(default = "yes")]
    pub selected_by_default: bool,
    pub warnings: Vec<String>,
    /// Migrator-specific data needed to capture or restore the item (paths, ids, keys).
    pub properties: CiMap,
    /// Handling choices offered for this item (see [`item_modes`]); empty when there is no choice.
    pub available_modes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_mode: Option<String>,
}

impl Default for InventoryItem {
    fn default() -> Self {
        Self {
            id: String::new(),
            migrator_id: String::new(),
            category: MigrationCategory::default(),
            group: String::new(),
            name: String::new(),
            description: None,
            user_sid: None,
            size_bytes: 0,
            file_count: 0,
            selected_by_default: true,
            warnings: Vec::new(),
            properties: CiMap::new(),
            available_modes: Vec::new(),
            default_mode: None,
        }
    }
}

impl InventoryItem {
    pub fn prop(&self, key: &str) -> Option<&str> {
        self.properties.get(key)
    }

    pub fn set_prop(&mut self, key: &str, value: impl Into<String>) {
        self.properties.insert(key, value);
    }
}

impl std::fmt::Display for InventoryItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.id, self.name)
    }
}

/// Everything found on a source PC that could be migrated.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Inventory {
    #[serde(default = "one")]
    pub format_version: i32,
    pub scan_id: Uuid,
    pub created_utc: Timestamp,
    pub machine: MachineInfo,
    pub users: Vec<UserProfileInfo>,
    pub items: Vec<InventoryItem>,
    /// Problems that affect the whole scan, e.g. not running as administrator.
    pub warnings: Vec<String>,
}

impl Default for Inventory {
    fn default() -> Self {
        Self {
            format_version: 1,
            scan_id: Uuid::new_v4(),
            created_utc: Timestamp::now(),
            machine: MachineInfo::default(),
            users: Vec::new(),
            items: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

impl Inventory {
    pub fn find(&self, id: &str) -> Option<&InventoryItem> {
        self.items.iter().find(|i| i.id == id)
    }

    pub fn find_user(&self, sid: Option<&str>) -> Option<&UserProfileInfo> {
        let sid = sid?;
        self.users.iter().find(|u| u.sid.eq_ignore_ascii_case(sid))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MachineInfo {
    pub computer_name: String,
    pub os_name: String,
    pub os_version: String,
    pub os_display_version: String,
    pub architecture: String,
    pub manufacturer: String,
    pub model: String,
    pub memory_bytes: i64,
    /// "Workgroup", "Active Directory", "Microsoft Entra ID" or "Hybrid (AD + Entra ID)".
    pub join_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain_name: Option<String>,
    pub app_version: String,
    pub drives: Vec<DriveSummary>,
    /// Written for readers of the JSON (Ferry 1.0 wrote it too); [`MachineInfo::os_summary`] is the source of truth.
    #[serde(skip_deserializing)]
    pub os_summary: String,
}

impl Default for MachineInfo {
    fn default() -> Self {
        Self {
            computer_name: String::new(),
            os_name: String::new(),
            os_version: String::new(),
            os_display_version: String::new(),
            architecture: String::new(),
            manufacturer: String::new(),
            model: String::new(),
            memory_bytes: 0,
            join_type: "Workgroup".into(),
            domain_name: None,
            app_version: String::new(),
            drives: Vec::new(),
            os_summary: String::new(),
        }
    }
}

impl MachineInfo {
    pub fn os_summary(&self) -> String {
        if self.os_display_version.is_empty() {
            self.os_name.clone()
        } else {
            format!("{} {}", self.os_name, self.os_display_version)
        }
    }

    /// Fills in the derived fields before the info is written out.
    pub fn refresh(&mut self) {
        self.os_summary = self.os_summary();
    }

    pub fn find_drive(&self, path: &str) -> Option<&DriveSummary> {
        let root = crate::infrastructure::paths::path_root(path)?;
        self.drives.iter().find(|d| d.name.eq_ignore_ascii_case(&root))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DriveSummary {
    pub name: String,
    pub label: String,
    pub format: String,
    pub total_bytes: i64,
    pub free_bytes: i64,
    pub is_removable: bool,
}

string_enum! {
    pub enum AccountKind { Local, Domain, EntraId }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UserProfileInfo {
    pub sid: String,
    /// DOMAIN\user, AzureAD\user or PC\user. Falls back to the profile folder name if the SID can't be resolved.
    pub account_name: String,
    pub user_name: String,
    pub profile_path: String,
    pub kind: AccountKind,
    /// True when the hive is currently loaded (the user is signed in or a process is running as them).
    pub is_loaded: bool,
    /// True for the user signed in at the console, which is usually who the migration is for.
    pub is_interactive_user: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_utc: Option<Timestamp>,
    /// Known folder key (see known_folders) → resolved path on this PC. Filled in by the scan.
    pub folder_paths: CiMap,
    /// OneDrive root folders for this user, so synced folders can be recognised.
    pub one_drive_roots: Vec<String>,
}

impl std::fmt::Display for UserProfileInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.account_name)
    }
}

string_enum! {
    /// What to do when a file being restored already exists on the new PC.
    pub enum ConflictPolicy {
        /// Keep the existing file and save the incoming one alongside it with "(from OLDPC)" in the name.
        KeepBoth,
        /// Replace the existing file only if the incoming one was modified more recently.
        OverwriteIfNewer,
        /// Always replace the existing file (it is backed up for undo first).
        Overwrite,
        /// Leave the existing file alone.
        Skip,
    }
}

/// The items chosen for migration, with the handling chosen for items that offer one.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Selection {
    pub item_ids: BTreeSet<String>,
    /// Item id → chosen mode, for items with available modes.
    pub modes: BTreeMap<String, String>,
}

impl Selection {
    pub fn contains(&self, item_id: &str) -> bool {
        self.item_ids.contains(item_id)
    }

    pub fn mode_for<'a>(&'a self, item: &'a InventoryItem) -> Option<&'a str> {
        self.modes.get(&item.id).map(String::as_str).or(item.default_mode.as_deref())
    }

    pub fn defaults(inventory: &Inventory) -> Self {
        Selection {
            item_ids: inventory.items.iter().filter(|i| i.selected_by_default).map(|i| i.id.clone()).collect(),
            modes: BTreeMap::new(),
        }
    }

    pub fn all(inventory: &Inventory) -> Self {
        Selection { item_ids: inventory.items.iter().map(|i| i.id.clone()).collect(), modes: BTreeMap::new() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScanOptions {
    /// Only scan these users (SIDs or account/user names). Empty means every real user profile.
    pub users: Vec<String>,
    /// Folders outside user profiles to offer for migration, e.g. D:\Projects.
    pub extra_folders: Vec<String>,
    /// Extra exclusion patterns on top of the built-in ones.
    pub exclude_patterns: Vec<String>,
    /// Ask winget which installed programs it can reinstall.
    pub query_winget: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self { users: Vec::new(), extra_folders: Vec::new(), exclude_patterns: Vec::new(), query_winget: true }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CaptureOptions {
    /// Read locked files (open Outlook data files, browser databases) from a Volume Shadow Copy snapshot.
    pub use_shadow_copy: bool,
    pub exclude_patterns: Vec<String>,
    /// Skip individual files larger than this. None means no limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_file_size_bytes: Option<i64>,
}

impl Default for CaptureOptions {
    fn default() -> Self {
        Self { use_shadow_copy: true, exclude_patterns: Vec::new(), max_file_size_bytes: None }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RestoreOptions {
    /// Source user SID → target user SID. Items of unmapped users are skipped.
    pub user_map: CiMap,
    /// Source folder → target folder, for folders outside user profiles (e.g. D:\Data → C:\Data).
    pub folder_map: CiMap,
    pub conflicts: ConflictPolicy,
    /// Walk the whole package and report what would happen without changing anything.
    pub dry_run: bool,
    /// Create a System Restore point before changing anything (best effort; needs System Protection).
    pub create_restore_point: bool,
    /// Root to redirect every write into, for testing restores safely. None in real use.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_root: Option<String>,
    /// Close browsers, Outlook and Office on this PC when their data is about to be replaced.
    pub close_running_apps: bool,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self {
            user_map: CiMap::new(),
            folder_map: CiMap::new(),
            conflicts: ConflictPolicy::KeepBoth,
            dry_run: false,
            create_restore_point: true,
            sandbox_root: None,
            close_running_apps: false,
        }
    }
}

string_enum! {
    pub enum ItemStatus { Pending, Succeeded, Warnings, Failed, Skipped }
}

string_enum! {
    pub enum MessageLevel { Info, Warning, Error }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemMessage {
    pub level: MessageLevel,
    pub text: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ItemResult {
    pub item_id: String,
    pub name: String,
    pub group: String,
    pub category: MigrationCategory,
    pub status: ItemStatus,
    pub files_done: i32,
    pub files_skipped: i32,
    pub files_failed: i32,
    pub bytes_done: i64,
    pub messages: Vec<ItemMessage>,
}

impl ItemResult {
    /// Settles the status from what was recorded: errors win over warnings, nothing recorded is success.
    pub fn finish(&mut self) {
        if matches!(self.status, ItemStatus::Skipped | ItemStatus::Failed) {
            return;
        }
        let has_error = self.messages.iter().any(|m| m.level == MessageLevel::Error);
        if has_error && self.files_done == 0 && self.bytes_done == 0 {
            self.status = ItemStatus::Failed;
        } else if self.messages.iter().any(|m| m.level != MessageLevel::Info) || self.files_failed > 0 {
            self.status = ItemStatus::Warnings;
        } else {
            self.status = ItemStatus::Succeeded;
        }
    }
}

string_enum! {
    pub enum OperationKind { Scan, Capture, Restore, Undo }
}

/// Outcome of one capture, restore or undo. Rendered to HTML by the report module.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MigrationReport {
    pub id: Uuid,
    pub kind: OperationKind,
    pub started_utc: Timestamp,
    pub finished_utc: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<MachineInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<MachineInfo>,
    pub dry_run: bool,
    pub cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fatal_error: Option<String>,
    /// Where the migration file was written or read, for file transfers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_path: Option<String>,
    /// The undo id on the target, when a restore recorded changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo_id: Option<String>,
    pub items: Vec<ItemResult>,
    /// Things a person still needs to do by hand (reinstall an app, re-open a PST, set default apps).
    pub manual_steps: Vec<String>,
    /// Programs that were on the old PC but weren't reinstalled or copied ("Name (version, publisher)").
    pub programs_not_moved: Vec<String>,
    pub notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    // Derived totals, written out for scripts that read the JSON report (see refresh()).
    #[serde(skip_deserializing)]
    pub total_bytes: i64,
    #[serde(skip_deserializing)]
    pub total_files: i32,
    #[serde(skip_deserializing)]
    pub total_skipped: i32,
    #[serde(skip_deserializing)]
    pub has_failures: bool,
    #[serde(skip_deserializing)]
    pub has_warnings: bool,
}

impl Default for MigrationReport {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4(),
            kind: OperationKind::Scan,
            started_utc: Timestamp::now(),
            finished_utc: Timestamp::MIN,
            source: None,
            target: None,
            dry_run: false,
            cancelled: false,
            fatal_error: None,
            package_path: None,
            undo_id: None,
            items: Vec::new(),
            manual_steps: Vec::new(),
            programs_not_moved: Vec::new(),
            notes: Vec::new(),
            log_path: None,
            total_bytes: 0,
            total_files: 0,
            total_skipped: 0,
            has_failures: false,
            has_warnings: false,
        }
    }
}

impl MigrationReport {
    pub fn new(kind: OperationKind) -> Self {
        Self { kind, ..Self::default() }
    }

    pub fn total_bytes(&self) -> i64 {
        self.items.iter().map(|i| i.bytes_done).sum()
    }

    pub fn total_files(&self) -> i32 {
        self.items.iter().map(|i| i.files_done).sum()
    }

    /// Files left alone, mostly because an identical copy was already there.
    pub fn total_skipped(&self) -> i32 {
        self.items.iter().map(|i| i.files_skipped).sum()
    }

    pub fn has_failures(&self) -> bool {
        self.fatal_error.is_some() || self.items.iter().any(|i| i.status == ItemStatus::Failed)
    }

    pub fn has_warnings(&self) -> bool {
        self.items.iter().any(|i| i.status == ItemStatus::Warnings)
    }

    /// Fills in the derived totals before the report is written out.
    pub fn refresh(&mut self) {
        self.total_bytes = self.total_bytes();
        self.total_files = self.total_files();
        self.total_skipped = self.total_skipped();
        self.has_failures = self.has_failures();
        self.has_warnings = self.has_warnings();
        for m in self.source.iter_mut().chain(self.target.iter_mut()) {
            m.refresh();
        }
    }
}

/// Progress snapshot raised during long operations. Byte totals are uncompressed content bytes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MigrationProgress {
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_item: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_detail: Option<String>,
    pub bytes_done: i64,
    pub bytes_total: i64,
    pub items_done: i32,
    pub items_total: i32,
}

impl MigrationProgress {
    pub fn fraction(&self) -> Option<f64> {
        (self.bytes_total > 0).then(|| (self.bytes_done as f64 / self.bytes_total as f64).clamp(0.0, 1.0))
    }
}

/// True when `path` is `root` or inside it (case-insensitive, either slash).
pub fn path_is_under(path: &str, root: &str) -> bool {
    crate::infrastructure::paths::is_under(Path::new(path), Path::new(root))
}
