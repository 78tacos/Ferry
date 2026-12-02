use std::sync::{Arc, Mutex};

use crate::infrastructure::exclusions::ExclusionRules;
use crate::infrastructure::log;
use crate::infrastructure::registry::{HiveCache, UserHive};
use crate::model::{InventoryItem, MachineInfo, ScanOptions, UserProfileInfo};

/// What migrators see while scanning the old PC. Shared by migrators scanning in parallel.
pub struct ScanContext {
    pub options: ScanOptions,
    pub machine: MachineInfo,
    /// The users being scanned.
    pub users: Vec<UserProfileInfo>,
    pub hives: HiveCache,
    pub exclusions: ExclusionRules,
    items: Mutex<Vec<InventoryItem>>,
    warnings: Mutex<Vec<String>>,
    status: Box<dyn Fn(&str) + Send + Sync>,
}

impl ScanContext {
    pub fn new(
        options: ScanOptions,
        machine: MachineInfo,
        users: Vec<UserProfileInfo>,
        hives: HiveCache,
        exclusions: ExclusionRules,
        status: impl Fn(&str) + Send + Sync + 'static,
    ) -> Self {
        Self {
            options,
            machine,
            users,
            hives,
            exclusions,
            items: Mutex::new(Vec::new()),
            warnings: Mutex::new(Vec::new()),
            status: Box::new(status),
        }
    }

    pub fn items(&self) -> Vec<InventoryItem> {
        self.items.lock().unwrap().clone()
    }

    pub(crate) fn take_items(&self) -> Vec<InventoryItem> {
        std::mem::take(&mut *self.items.lock().unwrap())
    }

    /// Problems that affect the whole scan rather than one item (e.g. "not running as administrator").
    pub fn warnings(&self) -> Vec<String> {
        self.warnings.lock().unwrap().clone()
    }

    pub fn add(&self, item: InventoryItem) {
        let mut items = self.items.lock().unwrap();
        if items.iter().any(|i| i.id == item.id) {
            log::debug(format!("Duplicate inventory id {} ignored", item.id));
            return;
        }
        items.push(item);
    }

    pub fn status(&self, text: &str) {
        (self.status)(text);
    }

    /// The user's registry hive, or None (logged) when it can't be opened.
    pub fn user_registry(&self, user: &UserProfileInfo) -> Option<Arc<UserHive>> {
        self.hives.get(user).ok()
    }

    pub fn warn(&self, text: impl Into<String>) {
        let text = text.into();
        log::warn(&text);
        let mut warnings = self.warnings.lock().unwrap();
        if !warnings.contains(&text) {
            warnings.push(text);
        }
    }
}
