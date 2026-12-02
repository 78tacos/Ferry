//! Thread-safe per-item results for one capture or restore.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::infrastructure::log;
use crate::model::{InventoryItem, ItemMessage, ItemResult, ItemStatus, MessageLevel, MigrationReport};

const MAX_MESSAGES_PER_ITEM: usize = 300;

#[derive(Default)]
pub struct ResultSet {
    results: Mutex<HashMap<String, ItemResult>>,
    manual_steps: Mutex<Vec<String>>,
    programs_not_moved: Mutex<Vec<String>>,
    notes: Mutex<Vec<String>>,
}

impl ResultSet {
    pub fn new() -> Self {
        Self::default()
    }

    fn with<R>(&self, item: &InventoryItem, f: impl FnOnce(&mut ItemResult) -> R) -> R {
        let mut results = self.results.lock().unwrap();
        let r = results.entry(item.id.clone()).or_insert_with(|| ItemResult {
            item_id: item.id.clone(),
            name: item.name.clone(),
            group: item.group.clone(),
            category: item.category,
            ..Default::default()
        });
        f(r)
    }

    /// Makes sure the item has a result (so it appears in the report even if nothing happens to it).
    pub fn register(&self, item: &InventoryItem) {
        self.with(item, |_| ());
    }

    pub fn status_of(&self, item: &InventoryItem) -> ItemStatus {
        self.with(item, |r| r.status)
    }

    pub fn info(&self, item: &InventoryItem, text: impl Into<String>) {
        self.add(item, MessageLevel::Info, text.into());
    }

    pub fn warn(&self, item: &InventoryItem, text: impl Into<String>) {
        let text = text.into();
        log::warn(format!("[{}] {text}", item.name));
        self.add(item, MessageLevel::Warning, text);
    }

    pub fn error(&self, item: &InventoryItem, text: impl Into<String>) {
        let text = text.into();
        log::error(format!("[{}] {text}", item.name));
        self.add(item, MessageLevel::Error, text);
    }

    pub fn file_done(&self, item: &InventoryItem, bytes: i64) {
        self.with(item, |r| {
            r.files_done += 1;
            r.bytes_done += bytes;
        });
    }

    pub fn file_skipped(&self, item: &InventoryItem, reason: Option<&str>) {
        self.with(item, |r| r.files_skipped += 1);
        if let Some(reason) = reason {
            self.add(item, MessageLevel::Info, reason.to_string());
        }
    }

    pub fn file_failed(&self, item: &InventoryItem, path: &str, reason: &str) {
        self.with(item, |r| r.files_failed += 1);
        log::warn(format!("[{}] {path}: {reason}", item.name));
        self.add(item, MessageLevel::Warning, format!("{path}: {reason}"));
    }

    pub fn mark_skipped(&self, item: &InventoryItem, reason: impl Into<String>) {
        let reason = reason.into();
        self.with(item, |r| {
            r.status = ItemStatus::Skipped;
            r.messages.push(ItemMessage { level: MessageLevel::Info, text: reason });
        });
    }

    pub fn mark_failed(&self, item: &InventoryItem, reason: impl Into<String>) {
        let reason = reason.into();
        log::error(format!("[{}] {reason}", item.name));
        self.with(item, |r| {
            r.status = ItemStatus::Failed;
            r.messages.push(ItemMessage { level: MessageLevel::Error, text: reason });
        });
    }

    pub fn manual_step(&self, text: impl Into<String>) {
        push_unique(&self.manual_steps, text.into());
    }

    pub fn program_not_moved(&self, text: impl Into<String>) {
        push_unique(&self.programs_not_moved, text.into());
    }

    pub fn note(&self, text: impl Into<String>) {
        push_unique(&self.notes, text.into());
    }

    fn add(&self, item: &InventoryItem, level: MessageLevel, text: String) {
        self.with(item, |r| {
            if r.messages.len() < MAX_MESSAGES_PER_ITEM {
                r.messages.push(ItemMessage { level, text });
            } else if r.messages.len() == MAX_MESSAGES_PER_ITEM {
                r.messages.push(ItemMessage {
                    level: MessageLevel::Info,
                    text: "Further messages for this item are in the log file.".into(),
                });
            }
        });
    }

    /// Copies everything into the report, in inventory order.
    pub fn fill_report<'a>(&self, report: &mut MigrationReport, order: impl IntoIterator<Item = &'a InventoryItem>) {
        let results = self.results.lock().unwrap();
        for item in order {
            if let Some(r) = results.get(&item.id) {
                let mut r = r.clone();
                r.finish();
                report.items.push(r);
            }
        }
        report.manual_steps.extend(self.manual_steps.lock().unwrap().iter().cloned());
        let mut programs = self.programs_not_moved.lock().unwrap().clone();
        programs.sort_by_key(|p| p.to_lowercase());
        report.programs_not_moved.extend(programs);
        report.notes.extend(self.notes.lock().unwrap().iter().cloned());
    }
}

fn push_unique(list: &Mutex<Vec<String>>, text: String) {
    let mut list = list.lock().unwrap();
    if !list.contains(&text) {
        list.push(text);
    }
}
