//! A saved set of choices for unattended (silent) migrations, as JSON. Selection rules are applied in order on top
//! of the defaults: "all", "defaults", "category:Files", "migrator:wifi", "item:<id>", "name:*Chrome*",
//! "group:*joe*".

use std::collections::BTreeMap;
use std::path::Path;

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::infrastructure::user_profiles;
use crate::json::{self, CiMap};
use crate::model::{
    CaptureOptions, ConflictPolicy, Inventory, InventoryItem, RestoreOptions, ScanOptions, Selection, UserProfileInfo,
    item_modes,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MigrationPlan {
    /// Users to scan (account, user name or SID). Empty = everyone.
    pub users: Vec<String>,
    pub extra_folders: Vec<String>,
    /// File patterns never to copy, e.g. "*.iso", "node_modules", "Downloads\*.exe".
    pub exclude: Vec<String>,
    /// Selection rules that add items. Empty means "defaults".
    pub include: Vec<String>,
    /// Selection rules that remove items, applied after `include`.
    pub skip: Vec<String>,
    /// Exact handling per item id (wildcards allowed), as saved from the app's selection screen.
    pub modes: BTreeMap<String, String>,
    /// "winget", "copy" or "default": how to move programs that offer a choice.
    pub apps: String,
    pub conflicts: ConflictPolicy,
    /// Old user → new user, by account name, user name or SID. Unlisted users map by name, else to the signed-in
    /// user.
    pub user_map: CiMap,
    pub folder_map: CiMap,
    pub create_restore_point: bool,
    pub close_apps: bool,
    pub use_shadow_copy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_file_size_bytes: Option<i64>,
}

impl Default for MigrationPlan {
    fn default() -> Self {
        Self {
            users: Vec::new(),
            extra_folders: Vec::new(),
            exclude: Vec::new(),
            include: Vec::new(),
            skip: Vec::new(),
            modes: BTreeMap::new(),
            apps: "default".into(),
            conflicts: ConflictPolicy::KeepBoth,
            user_map: CiMap::new(),
            folder_map: CiMap::new(),
            create_restore_point: true,
            close_apps: false,
            use_shadow_copy: true,
            max_file_size_bytes: None,
        }
    }
}

impl MigrationPlan {
    pub fn load(path: &Path) -> Result<Self> {
        json::read_file(path)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        json::write_file(path, self)
    }

    pub fn to_scan_options(&self) -> ScanOptions {
        ScanOptions {
            users: self.users.clone(),
            extra_folders: self.extra_folders.clone(),
            exclude_patterns: self.exclude.clone(),
            ..ScanOptions::default()
        }
    }

    pub fn to_capture_options(&self) -> CaptureOptions {
        CaptureOptions {
            use_shadow_copy: self.use_shadow_copy,
            exclude_patterns: self.exclude.clone(),
            max_file_size_bytes: self.max_file_size_bytes,
        }
    }

    /// `everything_by_default`: true for a migration file or stream, where the old PC already chose: with no include
    /// rules, everything in it is restored.
    pub fn build_selection(&self, inventory: &Inventory, everything_by_default: bool) -> Result<Selection> {
        let mut selection = if !self.include.is_empty() {
            Selection::default()
        } else if everything_by_default {
            Selection::all(inventory)
        } else {
            Selection::defaults(inventory)
        };
        for rule in &self.include {
            for item in matching(inventory, rule)? {
                selection.item_ids.insert(item.id.clone());
            }
        }
        for rule in &self.skip {
            for item in matching(inventory, rule)? {
                selection.item_ids.remove(&item.id);
            }
        }

        let modes: Vec<(Regex, &String)> = self.modes.iter().map(|(k, v)| (glob(k), v)).collect();
        let chosen: Vec<&InventoryItem> =
            inventory.items.iter().filter(|i| selection.contains(&i.id) && !i.available_modes.is_empty()).collect();
        for item in chosen {
            let exact = modes.iter().find(|(g, _)| g.is_match(&item.id)).map(|(_, v)| v.as_str());
            if let Some(exact) = exact.filter(|m| item.available_modes.iter().any(|a| a == m)) {
                selection.modes.insert(item.id.clone(), exact.to_string());
            } else if (self.apps == item_modes::WINGET || self.apps == item_modes::COPY)
                && item.available_modes.contains(&self.apps)
            {
                selection.modes.insert(item.id.clone(), self.apps.clone());
            }
        }
        Ok(selection)
    }

    /// Restore options for this PC: the plan's user map resolved to SIDs, with every other source user mapped to
    /// the best match here (same name, else the signed-in user).
    pub fn to_restore_options(&self, source: &Inventory, target_users: &[UserProfileInfo]) -> Result<RestoreOptions> {
        let mut options = RestoreOptions {
            conflicts: self.conflicts,
            create_restore_point: self.create_restore_point,
            close_running_apps: self.close_apps,
            folder_map: self.folder_map.clone(),
            ..RestoreOptions::default()
        };
        for user in &source.users {
            let mapped = self.user_map.iter().find(|(k, _)| matches_user(user, k));
            let target = match mapped {
                Some((from, to)) => Some(target_users.iter().find(|t| matches_user(t, to)).ok_or_else(|| {
                    Error::invalid(format!(
                        "The plan maps {from} to {to}, but there is no profile for {to} on this PC. Sign in as that user once first."
                    ))
                })?),
                None => user_profiles::suggest_mapping(user, target_users),
            };
            if let Some(target) = target {
                options.user_map.insert(user.sid.clone(), target.sid.clone());
            }
        }
        Ok(options)
    }

    /// A plan that reproduces exactly what was chosen in the app, for repeating it silently on other PCs.
    pub fn from_selection(inventory: &Inventory, selection: &Selection, restore: Option<&RestoreOptions>) -> Self {
        let mut plan = MigrationPlan { include: vec!["all".into()], ..Default::default() };
        // Ids contain user SIDs, which differ on every PC. Where every item matching an id with the SID wildcarded
        // was left out, skip by that portable pattern; otherwise skip the exact id.
        let mut groups: Vec<(String, Vec<&InventoryItem>)> = Vec::new();
        for item in inventory.items.iter().filter(|i| !selection.contains(&i.id)) {
            let key = portable(&item.id);
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, items)) => items.push(item),
                None => groups.push((key, vec![item])),
            }
        }
        for (key, items) in groups {
            let all_skipped =
                inventory.items.iter().filter(|i| portable(&i.id) == key).all(|i| !selection.contains(&i.id));
            if all_skipped {
                plan.skip.push(format!("item:{key}"));
            } else {
                plan.skip.extend(items.iter().map(|i| format!("item:{}", i.id)));
            }
        }
        for (id, mode) in &selection.modes {
            plan.modes.insert(portable(id), mode.clone());
        }
        if let Some(restore) = restore {
            plan.conflicts = restore.conflicts;
            plan.create_restore_point = restore.create_restore_point;
            plan.close_apps = restore.close_running_apps;
            for (from, to) in restore.folder_map.iter() {
                plan.folder_map.insert(from, to);
            }
        }
        plan
    }
}

fn matching<'i>(inventory: &'i Inventory, rule: &str) -> Result<Vec<&'i InventoryItem>> {
    let (kind, value) = match rule.find(':') {
        Some(i) => (rule[..i].trim().to_lowercase(), rule[i + 1..].trim()),
        None => (rule.trim().to_lowercase(), ""),
    };
    let items = inventory.items.iter();
    Ok(match kind.as_str() {
        "all" => items.collect(),
        "defaults" => items.filter(|i| i.selected_by_default).collect(),
        "category" => items.filter(|i| i.category.as_str().eq_ignore_ascii_case(value)).collect(),
        "migrator" => items.filter(|i| i.migrator_id.eq_ignore_ascii_case(value)).collect(),
        "item" => {
            let g = glob(value);
            items.filter(|i| g.is_match(&i.id)).collect()
        }
        "name" => {
            let g = glob(value);
            items.filter(|i| g.is_match(&i.name)).collect()
        }
        "group" => {
            let g = glob(value);
            items.filter(|i| g.is_match(&i.group)).collect()
        }
        _ => {
            return Err(Error::invalid(format!(
                "Unknown selection rule \"{rule}\". Use all, defaults, category:, migrator:, item:, name: or group:."
            )));
        }
    })
}

fn portable(id: &str) -> String {
    static SID: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    SID.get_or_init(|| Regex::new(r"S-1-[0-9-]+").unwrap()).replace_all(id, "*").into_owned()
}

fn glob(pattern: &str) -> Regex {
    let body = regex::escape(pattern).replace(r"\*", ".*").replace(r"\?", ".");
    RegexBuilder::new(&format!("^{body}$")).case_insensitive(true).build().expect("escaped pattern")
}

fn matches_user(user: &UserProfileInfo, name: &str) -> bool {
    user.sid.eq_ignore_ascii_case(name)
        || user.account_name.eq_ignore_ascii_case(name)
        || user.user_name.eq_ignore_ascii_case(name)
}
