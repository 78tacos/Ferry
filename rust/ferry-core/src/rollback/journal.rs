use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::infrastructure::registry::{RegLocation, RegValueData};
use crate::infrastructure::{app_paths, log, paths, system_time};
use crate::json;
use crate::string_enum;
use crate::time::Timestamp;

/// Records every change a restore makes on the new PC so undo can reverse it. Callers record a change before
/// (or immediately after) making it.
pub trait ChangeJournal: Send + Sync {
    fn file_created(&self, path: &Path);
    /// Moves an existing file into undo storage. The path is free to be written afterwards.
    fn backup_file(&self, path: &Path) -> io::Result<()>;
    fn directory_created(&self, path: &Path);
    /// Moves an existing directory into undo storage (used when a whole browser profile is replaced).
    fn backup_directory(&self, path: &Path) -> io::Result<()>;
    fn registry_key_created(&self, location: RegLocation);
    /// A value is about to be set. `previous` is None when the value did not exist before.
    fn registry_value_changed(&self, location: RegLocation, name: &str, previous: Option<RegValueData>);
    /// Something was done with an external tool; undo runs the given command line to reverse it.
    fn command_run(&self, description: &str, undo_file: &str, undo_arguments: &str);
}

/// Used for dry runs: nothing is changed, so nothing needs recording.
pub struct NullJournal;

impl ChangeJournal for NullJournal {
    fn file_created(&self, _: &Path) {}
    fn backup_file(&self, _: &Path) -> io::Result<()> {
        Ok(())
    }
    fn directory_created(&self, _: &Path) {}
    fn backup_directory(&self, _: &Path) -> io::Result<()> {
        Ok(())
    }
    fn registry_key_created(&self, _: RegLocation) {}
    fn registry_value_changed(&self, _: RegLocation, _: &str, _: Option<RegValueData>) {}
    fn command_run(&self, _: &str, _: &str, _: &str) {}
}

string_enum! {
    pub enum UndoStatus { InProgress, Completed, Failed, Cancelled, Undone, PartiallyUndone }
}

/// Summary of one restore's undo data, stored as info.json next to the journal.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UndoInfo {
    pub id: String,
    pub created_utc: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undone_utc: Option<Timestamp>,
    pub source_computer: String,
    pub target_computer: String,
    pub target_users: Vec<String>,
    pub status: UndoStatus,
    pub change_count: i32,
    pub backup_bytes: i64,
    /// Written for readers of the JSON, like Ferry 1.0 did; [`UndoInfo::title`] is the source of truth.
    #[serde(skip_deserializing)]
    pub title: String,
    #[serde(skip)]
    pub directory: PathBuf,
}

impl Default for UndoInfo {
    fn default() -> Self {
        Self {
            id: String::new(),
            created_utc: Timestamp::now(),
            undone_utc: None,
            source_computer: String::new(),
            target_computer: system_time::computer_name(),
            target_users: Vec::new(),
            status: UndoStatus::InProgress,
            change_count: 0,
            backup_bytes: 0,
            title: String::new(),
            directory: PathBuf::new(),
        }
    }
}

impl UndoInfo {
    pub fn title(&self) -> String {
        format!("From {} on {}", self.source_computer, system_time::format_local(self.created_utc))
    }

    pub fn save(&mut self) -> crate::Result<()> {
        self.title = self.title();
        json::write_file(&self.directory.join("info.json"), self)
    }
}

/// One line of journal.jsonl.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct JournalRecord {
    pub op: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reg: Option<RegLocation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<RegValueData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<String>,
}

impl JournalRecord {
    pub const FILE_CREATED: &'static str = "fileCreated";
    pub const FILE_REPLACED: &'static str = "fileReplaced";
    pub const DIR_CREATED: &'static str = "dirCreated";
    pub const DIR_REPLACED: &'static str = "dirReplaced";
    pub const REG_KEY_CREATED: &'static str = "regKeyCreated";
    pub const REG_VALUE: &'static str = "regValue";
    pub const COMMAND: &'static str = "command";
}

struct State {
    writer: File,
    info: UndoInfo,
    backup_counter: u32,
}

/// Durable, append-only record of a restore's changes, under <data>\Undo\<id>\. Files that get replaced are
/// moved into backup\ first; everything else is reversible from the record alone.
pub struct RollbackJournal {
    state: Mutex<State>,
    backup_directory: PathBuf,
    id: String,
    directory: PathBuf,
}

impl RollbackJournal {
    pub fn create(source_computer: &str, target_users: Vec<String>) -> crate::Result<Self> {
        let now = system_time::local_now();
        let id = format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}-{:04x}",
            now.year,
            now.month,
            now.day,
            now.hour,
            now.minute,
            now.second,
            rand::random::<u16>().max(0x1000)
        );
        let directory = app_paths::undo().join(&id);
        let backup_directory = directory.join("backup");
        fs::create_dir_all(&backup_directory)?;
        let writer = OpenOptions::new().create(true).append(true).open(directory.join("journal.jsonl"))?;
        let mut info = UndoInfo {
            id: id.clone(),
            directory: directory.clone(),
            source_computer: source_computer.into(),
            target_users,
            ..UndoInfo::default()
        };
        save_info(&mut info);
        Ok(Self { state: Mutex::new(State { writer, info, backup_counter: 0 }), backup_directory, id, directory })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn change_count(&self) -> i32 {
        self.lock().info.change_count
    }

    pub fn complete(&self, status: UndoStatus) {
        let mut state = self.lock();
        state.info.status = status;
        save_info(&mut state.info);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn append_locked(state: &mut State, record: &JournalRecord) {
        let line = serde_json::to_string(record).expect("journal records serialize");
        if let Err(e) = writeln!(state.writer, "{line}") {
            log::warn(format!("Could not write to the undo journal: {}", crate::error::io_message(&e)));
        }
        state.info.change_count += 1;
        // Keep the summary roughly current in case the process dies mid-restore.
        if state.info.change_count % 500 == 0 {
            save_info(&mut state.info);
        }
    }

    fn append(&self, record: JournalRecord) {
        Self::append_locked(&mut self.lock(), &record);
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl ChangeJournal for RollbackJournal {
    fn file_created(&self, path: &Path) {
        self.append(JournalRecord { op: JournalRecord::FILE_CREATED.into(), path: Some(path_text(path)), ..Default::default() });
    }

    /// The record goes in first: if the move then fails or the process dies, undo finds no backup and leaves
    /// whatever is at the path (the original) alone.
    fn backup_file(&self, path: &Path) -> io::Result<()> {
        let mut state = self.lock();
        state.backup_counter += 1;
        let name = format!("f{:07}", state.backup_counter);
        let backup = self.backup_directory.join(&name);
        let length = fs::metadata(path)?.len() as i64;
        let record = JournalRecord {
            op: JournalRecord::FILE_REPLACED.into(),
            path: Some(path_text(path)),
            backup: Some(name),
            ..Default::default()
        };
        Self::append_locked(&mut state, &record);
        move_file(path, &backup)?;
        state.info.backup_bytes += length;
        Ok(())
    }

    fn directory_created(&self, path: &Path) {
        self.append(JournalRecord { op: JournalRecord::DIR_CREATED.into(), path: Some(path_text(path)), ..Default::default() });
    }

    fn backup_directory(&self, path: &Path) -> io::Result<()> {
        let mut state = self.lock();
        state.backup_counter += 1;
        let name = format!("d{:07}", state.backup_counter);
        let backup = self.backup_directory.join(&name);
        let record = JournalRecord {
            op: JournalRecord::DIR_REPLACED.into(),
            path: Some(path_text(path)),
            backup: Some(name),
            ..Default::default()
        };
        Self::append_locked(&mut state, &record);
        move_directory(path, &backup)
    }

    fn registry_key_created(&self, location: RegLocation) {
        self.append(JournalRecord { op: JournalRecord::REG_KEY_CREATED.into(), reg: Some(location), ..Default::default() });
    }

    fn registry_value_changed(&self, location: RegLocation, name: &str, previous: Option<RegValueData>) {
        let previous = previous.map(|mut p| {
            p.name = name.to_string();
            p
        });
        self.append(JournalRecord {
            op: JournalRecord::REG_VALUE.into(),
            reg: Some(location),
            name: Some(name.into()),
            previous,
            ..Default::default()
        });
    }

    fn command_run(&self, description: &str, undo_file: &str, undo_arguments: &str) {
        self.append(JournalRecord {
            op: JournalRecord::COMMAND.into(),
            description: Some(description.into()),
            file: Some(undo_file.into()),
            args: Some(undo_arguments.into()),
            ..Default::default()
        });
    }
}

impl Drop for RollbackJournal {
    fn drop(&mut self) {
        let mut state = self.lock();
        save_info(&mut state.info);
        let _ = state.writer.flush();
    }
}

/// The summary is a convenience (the journal itself is what undo needs), so failing to save it never stops a restore.
fn save_info(info: &mut UndoInfo) {
    if let Err(e) = info.save() {
        log::warn(format!("Could not update the undo summary: {e}"));
    }
}

/// Moves a file, copying across volumes when a rename can't.
pub fn move_file(source: &Path, destination: &Path) -> io::Result<()> {
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(17) /* ERROR_NOT_SAME_DEVICE */ => {
            fs::copy(source, destination)?;
            remove_file_forced(source)
        }
        Err(e) => Err(e),
    }
}

/// Deletes a file even if it is read-only.
pub fn remove_file_forced(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            if let Ok(meta) = fs::metadata(path) {
                let mut perms = meta.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                fs::set_permissions(path, perms)?;
            }
            fs::remove_file(path)
        }
        other => other,
    }
}

pub fn move_directory(source: &Path, destination: &Path) -> io::Result<()> {
    match fs::rename(source, destination) {
        Ok(()) => Ok(()),
        Err(e) => {
            let same_root = paths::path_root(&source.to_string_lossy())
                .zip(paths::path_root(&destination.to_string_lossy()))
                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(&b));
            if same_root {
                return Err(e);
            }
            // A rename cannot cross volumes: copy, then delete.
            copy_directory(source, destination)?;
            fs::remove_dir_all(source)
        }
    }
}

fn copy_directory(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_directory(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
