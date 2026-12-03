//! Lists, reverses and discards the undo data recorded by restores on this PC.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use super::journal::{
    JournalRecord, UndoInfo, UndoStatus, is_complete_directory_backup, move_directory, move_file, remove_file_forced,
};
use crate::error::{CancelToken, Error, Result};
use crate::infrastructure::registry::{RegLocation, RegistryRoot};
use crate::infrastructure::{app_paths, fs_util, keep_awake, log, process, system_info};
use crate::json;
use crate::model::{
    ItemMessage, ItemResult, MessageLevel, MigrationCategory, MigrationProgress, MigrationReport, OperationKind,
};
use crate::time::Timestamp;

pub fn list() -> Vec<UndoInfo> {
    let mut result = Vec::new();
    let Ok(entries) = fs::read_dir(app_paths::undo()) else { return result };
    for entry in entries.flatten() {
        let dir = entry.path();
        let info_path = dir.join("info.json");
        if !info_path.is_file() {
            continue;
        }
        match json::read_file::<UndoInfo>(&info_path) {
            Ok(mut info) => {
                info.directory = dir;
                result.push(info);
            }
            Err(e) => log::warn(format!("Ignoring unreadable undo data in {}: {e}", dir.display())),
        }
    }
    result.sort_by(|a, b| b.created_utc.cmp(&a.created_utc));
    result
}

pub fn find(id: &str) -> Option<UndoInfo> {
    list().into_iter().find(|i| i.id.eq_ignore_ascii_case(id))
}

/// Deletes undo data (and the backups in it) to free space. The migration can no longer be undone.
pub fn discard(id: &str) -> Result<()> {
    let info = find(id).ok_or_else(|| Error::msg(format!("No undo data with id {id}.")))?;
    fs::remove_dir_all(&info.directory)?;
    log::info(format!("Discarded undo data {id}"));
    Ok(())
}

/// Reverses every recorded change, newest first. Keeps going past individual failures.
pub fn undo(
    id: &str,
    progress: Option<&(dyn Fn(MigrationProgress) + Sync)>,
    cancel: &CancelToken,
) -> Result<MigrationReport> {
    let mut info = find(id).ok_or_else(|| Error::msg(format!("No undo data with id {id}.")))?;
    if info.status == UndoStatus::Undone {
        return Err(Error::msg("This migration has already been undone."));
    }
    let _awake = keep_awake::start("Ferry is undoing a migration");
    let mut report = MigrationReport::new(OperationKind::Undo);
    report.target = Some(system_info::collect());
    report.undo_id = Some(id.to_string());
    let mut files = item("undo:files", "Files and folders", MigrationCategory::Files);
    let mut registry = item("undo:registry", "Registry settings", MigrationCategory::WindowsSettings);
    let mut commands =
        item("undo:commands", "Wi-Fi, printers, apps and other changes", MigrationCategory::WindowsSettings);

    let records: Vec<JournalRecord> = read_lines_shared(&info.directory.join("journal.jsonl"))
        .iter()
        .filter(|l| !l.is_empty())
        // A torn last line from a crash is skipped.
        .filter_map(|l| json::from_text::<JournalRecord>(l).ok())
        .collect();

    let backup = info.directory.join("backup");
    let mut roots: HashMap<String, RegistryRoot> = HashMap::new();

    // Undo can be run again after a partial or cancelled attempt: records already reversed are listed in
    // undone.txt and skipped, so a second pass never touches something the first one put back.
    let progress_path = info.directory.join("undone.txt");
    let undone: HashSet<usize> = read_lines_shared(&progress_path).iter().filter_map(|l| l.parse().ok()).collect();
    let mut progress_log = OpenOptions::new().create(true).append(true).open(&progress_path)?;

    // Pairing is redone from the whole journal, including lines already listed in undone.txt, so a crash after
    // only one of the two lines is marked undone still suppresses the failed create.
    let suppressed_creates = suppressed_file_creates(&records);
    let total = records.len();
    for i in (0..total).rev() {
        cancel.check()?;
        if undone.contains(&i) {
            continue;
        }
        let r = &records[i];
        let done = total - i;
        if done % 50 == 0 {
            if let Some(p) = progress {
                p(MigrationProgress {
                    phase: "Undoing changes".into(),
                    items_done: done as i32,
                    items_total: total as i32,
                    current_detail: r
                        .path
                        .clone()
                        .or_else(|| r.reg.as_ref().map(|g| g.path.clone()))
                        .or_else(|| r.description.clone()),
                    ..Default::default()
                });
            }
        }
        let outcome: Result<bool> = (|| {
            match r.op.as_str() {
                JournalRecord::FILE_CREATED => {
                    // A later fileCreateAbandoned means the restore already deleted this file. Leave whatever is
                    // at the path now (a retry, or a file the user added) alone.
                    if !suppressed_creates.contains(&i) {
                        delete_file(Path::new(r.path.as_deref().unwrap_or_default()))?;
                        files.files_done += 1;
                    }
                }
                // Bookkeeping for the matching fileCreated. Nothing was left at the path.
                JournalRecord::FILE_CREATE_ABANDONED => {}
                JournalRecord::FILE_REPLACED => {
                    // The record is written before the original is moved aside. No backup means the move never
                    // happened (or was already reversed), so whatever is at the path is the original: leave it.
                    let saved = backup.join(r.backup.as_deref().unwrap_or_default());
                    let path = Path::new(r.path.as_deref().unwrap_or_default());
                    if saved.is_file() {
                        delete_file(path)?;
                        if let Some(parent) = path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        move_file(&saved, path)?;
                    }
                    files.files_done += 1;
                }
                JournalRecord::DIR_CREATED => {
                    let path = Path::new(r.path.as_deref().unwrap_or_default());
                    if path.is_dir() && fs::read_dir(path).map(|mut d| d.next().is_none()).unwrap_or(false) {
                        fs::remove_dir(path)?;
                    }
                }
                JournalRecord::DIR_REPLACED => {
                    // Same rule as a file: the record is written before the original is moved aside. A missing
                    // backup, or one whose cross-volume copy did not finish, is not authoritative. Leave the
                    // surviving original alone.
                    let saved = backup.join(r.backup.as_deref().unwrap_or_default());
                    let path = Path::new(r.path.as_deref().unwrap_or_default());
                    if is_complete_directory_backup(&saved) {
                        if path.is_dir() {
                            fs::remove_dir_all(path)?;
                        }
                        move_directory(&saved, path)?;
                    }
                    files.files_done += 1;
                }
                JournalRecord::REG_KEY_CREATED => {
                    let location = r.reg.as_ref().ok_or_else(|| Error::invalid("missing registry location"))?;
                    root_for(location, &mut roots)?.key().delete_tree(&location.path)?;
                    registry.files_done += 1;
                }
                JournalRecord::REG_VALUE => {
                    let location = r.reg.as_ref().ok_or_else(|| Error::invalid("missing registry location"))?;
                    let base = root_for(location, &mut roots)?;
                    let name = r.name.as_deref().unwrap_or("");
                    match &r.previous {
                        None => {
                            if let Ok(key) = base.key().open_write(&location.path) {
                                key.delete_value(name)?;
                            }
                        }
                        Some(previous) => {
                            let key = base.key().create(&location.path)?;
                            let raw = previous.to_raw(None);
                            key.set_raw(name, raw.kind, &raw.bytes)?;
                        }
                    }
                    registry.files_done += 1;
                }
                JournalRecord::COMMAND => {
                    let result = process::run_raw(
                        r.file.as_deref().unwrap_or_default(),
                        r.args.as_deref().unwrap_or(""),
                        cancel,
                        Some(Duration::from_secs(15 * 60)),
                        process::OutputEncoding::Oem,
                    )?;
                    let description = r.description.as_deref().unwrap_or("");
                    if result.succeeded() {
                        commands.files_done += 1;
                        commands
                            .messages
                            .push(ItemMessage { level: MessageLevel::Info, text: format!("Reversed: {description}") });
                    } else {
                        commands.files_failed += 1;
                        commands.messages.push(ItemMessage {
                            level: MessageLevel::Warning,
                            text: format!("Could not reverse \"{description}\" (exit code {}).", result.exit_code),
                        });
                        // Not marked as undone, so running undo again retries it.
                        return Ok(false);
                    }
                }
                _ => {}
            }
            Ok(true)
        })();
        match outcome {
            Ok(true) => {
                let _ = writeln!(progress_log, "{i}");
            }
            Ok(false) => {}
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(e) => {
                let target = if r.op.starts_with("reg") {
                    &mut registry
                } else if r.op == JournalRecord::COMMAND {
                    &mut commands
                } else {
                    &mut files
                };
                target.files_failed += 1;
                let what = r
                    .path
                    .clone()
                    .or_else(|| r.reg.as_ref().map(|g| g.to_string()))
                    .or_else(|| r.description.clone())
                    .unwrap_or_default();
                if target.messages.len() < 200 {
                    target.messages.push(ItemMessage { level: MessageLevel::Warning, text: format!("{what}: {e}") });
                }
                log::warn(format!("Undo {} {what}: {e}", r.op));
            }
        }
    }
    drop(roots);

    report.items = vec![files, registry, commands];
    for item in report.items.iter_mut() {
        item.finish();
    }
    let failed: i32 = report.items.iter().map(|i| i.files_failed).sum();
    info.status = if failed == 0 { UndoStatus::Undone } else { UndoStatus::PartiallyUndone };
    info.undone_utc = Some(Timestamp::now());
    info.save()?;
    if failed == 0 {
        report
            .notes
            .push("Every recorded change was reversed. You can now discard this undo data to free up space.".into());
    }
    report.notes.push("Sign out and back in (or restart) so Windows and apps pick up the restored settings.".into());
    report.finished_utc = Timestamp::now();
    report.log_path = log::file_path().map(|p| p.to_string_lossy().into_owned());
    Ok(report)
}

/// Indexes of fileCreated lines cancelled by a later fileCreateAbandoned for the same path. Each abandoned record
/// cancels one earlier create, newest first, so a retry that really did write the file is still undone.
fn suppressed_file_creates(records: &[JournalRecord]) -> HashSet<usize> {
    let mut suppressed = HashSet::new();
    let mut pending: HashMap<&str, usize> = HashMap::new();
    for (i, record) in records.iter().enumerate().rev() {
        let Some(path) = record.path.as_deref().filter(|p| !p.is_empty()) else { continue };
        match record.op.as_str() {
            JournalRecord::FILE_CREATE_ABANDONED => *pending.entry(path).or_default() += 1,
            JournalRecord::FILE_CREATED => {
                if let Some(waiting) = pending.get_mut(path).filter(|w| **w > 0) {
                    suppressed.insert(i);
                    *waiting -= 1;
                }
            }
            _ => {}
        }
    }
    suppressed
}

fn item(id: &str, name: &str, category: MigrationCategory) -> ItemResult {
    ItemResult { item_id: id.into(), name: name.into(), category, ..Default::default() }
}

fn root_for<'a>(location: &RegLocation, roots: &'a mut HashMap<String, RegistryRoot>) -> Result<&'a RegistryRoot> {
    let key = if location.root == "USER" {
        format!("USER:{}", location.sid.as_deref().unwrap_or("").to_ascii_uppercase())
    } else {
        location.root.clone()
    };
    if !roots.contains_key(&key) {
        roots.insert(key.clone(), RegistryRoot::open_base(location)?);
    }
    Ok(&roots[&key])
}

/// Reads a file another process (an unfinished restore) may still have open for writing.
fn read_lines_shared(path: &Path) -> Vec<String> {
    let mut text = String::new();
    if let Ok(mut f) = fs_util::open_shared_read(path) {
        let mut bytes = Vec::new();
        if f.read_to_end(&mut bytes).is_ok() {
            text = String::from_utf8_lossy(&bytes).into_owned();
        }
    }
    text.split('\n').map(|l| l.trim().trim_start_matches('\u{feff}').to_string()).collect()
}

fn delete_file(path: &Path) -> std::io::Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    remove_file_forced(path)
}
