//! Checks worth making before a capture or restore starts: space, rights, open programs, unmapped users.

use std::path::Path;

use crate::infrastructure::{elevation, format, paths, running_apps, system_info, winget};
use crate::model::{Inventory, InventoryItem, RestoreOptions, Selection, UserProfileInfo, item_modes};
use crate::packaging::split;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreflightIssue {
    pub blocking: bool,
    pub text: String,
}

impl PreflightIssue {
    fn new(blocking: bool, text: impl Into<String>) -> Self {
        Self { blocking, text: text.into() }
    }
}

/// The program that must be closed for an item, keyed by the item's "browser" or "group" property.
const PROCESS_BY_ITEM_KIND: [(&str, &str); 12] = [
    ("chrome", "chrome"),
    ("chromium", "chrome"),
    ("edge", "msedge"),
    ("brave", "brave"),
    ("vivaldi", "vivaldi"),
    ("opera", "opera"),
    ("firefox", "firefox"),
    ("thunderbird", "thunderbird"),
    ("pst", "outlook"),
    ("templates", "winword"),
    ("startup", "excel"),
    ("stickynotes", "Microsoft.Notes"),
];

pub fn for_capture(
    inventory: &Inventory,
    selection: &Selection,
    destination: Option<&str>,
    encrypted: bool,
) -> Vec<PreflightIssue> {
    let mut issues = Vec::new();
    let selected: Vec<&InventoryItem> = inventory.items.iter().filter(|i| selection.contains(&i.id)).collect();
    if selected.is_empty() {
        issues.push(PreflightIssue::new(true, "Nothing is selected."));
    }
    let bytes: i64 = selected.iter().map(|i| effective_size(i, selection)).sum();
    if let Some(destination) = destination {
        let free = system_info::free_space(destination);
        // Compression usually saves something, but photos and videos don't shrink, so plan for the full size.
        if free > 0 && free < bytes {
            issues.push(PreflightIssue::new(
                false,
                format!(
                    "The destination has {} free but up to {} may be needed.",
                    format::bytes(free),
                    format::bytes(bytes)
                ),
            ));
        }
        if split::auto_part_size(Path::new(destination)).is_some() && bytes > split::FAT32_PART_SIZE {
            issues.push(PreflightIssue::new(
                false,
                "The destination drive is FAT32, so the migration file will be split into 4 GB parts. Keep all the parts together.",
            ));
        }
    }
    if !encrypted && selected.iter().any(|i| i.migrator_id == "wifi" || i.migrator_id == "browsers") {
        issues.push(PreflightIssue::new(
            false,
            "The migration file will contain Wi-Fi passwords and browser data. Protect it with a password.",
        ));
    }
    add_running_apps(&mut issues, &selected, |name| {
        format!("Close {name} first so its data is copied in a consistent state.")
    });
    issues
}

pub fn for_restore(
    source: &Inventory,
    selection: &Selection,
    options: &RestoreOptions,
    target_users: &[UserProfileInfo],
) -> Vec<PreflightIssue> {
    let mut issues = Vec::new();
    let selected: Vec<&InventoryItem> = source.items.iter().filter(|i| selection.contains(&i.id)).collect();
    if selected.is_empty() {
        issues.push(PreflightIssue::new(true, "Nothing is selected."));
    }

    // Users whose data has nowhere to go.
    for user in &source.users {
        let count = selected.iter().filter(|i| i.user_sid.as_deref() == Some(user.sid.as_str())).count();
        if count > 0 && !options.user_map.contains_key(&user.sid) {
            issues.push(PreflightIssue::new(
                false,
                format!(
                    "{}'s {} will be skipped: no user on this PC was chosen for them.",
                    user.account_name,
                    format::count(count as i64, "item")
                ),
            ));
        }
    }
    let mut seen: Vec<String> = Vec::new();
    for sid in options.user_map.values() {
        if seen.iter().any(|s| s.eq_ignore_ascii_case(sid)) {
            continue;
        }
        seen.push(sid.to_string());
        if !target_users.iter().any(|t| t.sid.eq_ignore_ascii_case(sid)) {
            issues.push(PreflightIssue::new(
                true,
                "One of the chosen users has no profile on this PC yet. Sign in as them once, then try again.",
            ));
        }
    }

    if !elevation::is_administrator() && options.sandbox_root.is_none() {
        let me = elevation::current_user_sid();
        let needs_admin = selected.iter().any(|i| i.user_sid.is_none())
            || options.user_map.values().any(|sid| !sid.eq_ignore_ascii_case(&me));
        if needs_admin {
            issues.push(PreflightIssue::new(
                false,
                "Ferry is not running as administrator, so programs, Wi-Fi, printers and other users' data will fail. Restart it as administrator.",
            ));
        }
    }

    // Disk space, per drive the data lands on.
    let mut needs: Vec<(String, i64)> = Vec::new();
    let system_drive =
        paths::path_root(&crate::infrastructure::known_folders::windows_dir()).unwrap_or_else(|| r"C:\".into());
    for item in &selected {
        let size = effective_size(item, selection);
        if size == 0 {
            continue;
        }
        let target = item
            .user_sid
            .as_deref()
            .and_then(|s| options.user_map.get(s))
            .and_then(|sid| target_users.iter().find(|t| t.sid.eq_ignore_ascii_case(sid)));
        let drive = if let Some(target) = target {
            paths::path_root(&target.profile_path).unwrap_or_else(|| system_drive.clone())
        } else if let (true, Some(path)) = (item.migrator_id == "folders", item.prop("path")) {
            paths::path_root(options.folder_map.get(path).unwrap_or(path))
                .filter(|root| Path::new(root).is_dir())
                .unwrap_or_else(|| system_drive.clone())
        } else {
            system_drive.clone()
        };
        match needs.iter_mut().find(|(d, _)| d.eq_ignore_ascii_case(&drive)) {
            Some((_, total)) => *total += size,
            None => needs.push((drive, size)),
        }
    }
    for (drive, bytes) in needs {
        let free = system_info::free_space(&drive);
        if free > 0 && free < bytes + (1 << 30) {
            issues.push(PreflightIssue::new(
                true,
                format!(
                    "Drive {drive} has {} free, but {} is needed (plus room to spare). Free up space or choose less.",
                    format::bytes(free),
                    format::bytes(bytes)
                ),
            ));
        }
    }

    if selected.iter().any(|i| i.migrator_id == "apps" && selection.mode_for(i) == Some(item_modes::WINGET))
        && !winget::is_available()
        && options.sandbox_root.is_none()
        && !options.dry_run
    {
        issues.push(PreflightIssue::new(
            false,
            "winget (App Installer) isn't available on this PC, so programs can't be reinstalled. Install \"App Installer\" from the Microsoft Store first.",
        ));
    }

    let close = options.close_running_apps;
    add_running_apps(&mut issues, &selected, |name| {
        if close {
            format!("{name} is open and will be closed when its data is moved.")
        } else {
            format!("Close {name} before starting, or its data can't be replaced.")
        }
    });
    issues
}

/// Bytes an item will move, given how it's handled (a copied program moves its files; a reinstalled one doesn't).
pub fn effective_size(item: &InventoryItem, selection: &Selection) -> i64 {
    if item.migrator_id == "apps" {
        return if selection.mode_for(item) == Some(item_modes::COPY) {
            item.prop("copySize").and_then(|s| s.parse().ok()).unwrap_or(0)
        } else {
            0
        };
    }
    item.size_bytes
}

fn processes_for(selected: &[&InventoryItem]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for item in selected.iter().filter(|i| i.migrator_id == "browsers" || i.migrator_id == "office") {
        let kind = item.prop("browser").or(item.prop("group")).unwrap_or("");
        if let Some((_, process)) = PROCESS_BY_ITEM_KIND.iter().find(|(k, _)| k.eq_ignore_ascii_case(kind)) {
            if !out.iter().any(|p| p.eq_ignore_ascii_case(process)) {
                out.push(process);
            }
        }
    }
    out
}

fn add_running_apps(issues: &mut Vec<PreflightIssue>, selected: &[&InventoryItem], text: impl Fn(&str) -> String) {
    let processes = processes_for(selected);
    if processes.is_empty() {
        return;
    }
    for name in running_apps::running(Some(processes.as_slice())) {
        issues.push(PreflightIssue::new(false, text(&name)));
    }
}

/// Running programs that hold data for the selected items, as process names (for offering to close them).
pub fn blocking_processes(selected: &[&InventoryItem]) -> Vec<String> {
    processes_for(selected).into_iter().filter(|p| running_apps::is_running(p)).map(str::to_string).collect()
}
