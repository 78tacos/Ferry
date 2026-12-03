use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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
    /// A `file_created` whose file was removed because the write failed. Undo must not delete a different file
    /// that appears at the path later. Record it only after the partial file is gone.
    fn file_create_abandoned(&self, path: &Path);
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
    /// A handle to the same journal that can be moved to another thread (program installs keep recording
    /// while the rest of the package is restored).
    fn shared(&self) -> Arc<dyn ChangeJournal>;
}

/// Used for dry runs: nothing is changed, so nothing needs recording.
pub struct NullJournal;

impl ChangeJournal for NullJournal {
    fn file_created(&self, _: &Path) {}
    fn file_create_abandoned(&self, _: &Path) {}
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
    fn shared(&self) -> Arc<dyn ChangeJournal> {
        Arc::new(NullJournal)
    }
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
    pub const FILE_CREATE_ABANDONED: &'static str = "fileCreateAbandoned";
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

/// Runs before each file a cross-volume backup copies, and may fail it (test seam).
type BeforeCopy = Box<dyn Fn(&Path, &Path) -> io::Result<()> + Send + Sync>;

struct Inner {
    state: Mutex<State>,
    backup_directory: PathBuf,
    id: String,
    directory: PathBuf,
    /// Test seam: back up by copying and deleting, as across volumes, even on one drive.
    cross_volume: Mutex<Option<Option<BeforeCopy>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        save_info(&mut state.info);
        let _ = state.writer.flush();
    }
}

/// Durable, append-only record of a restore's changes, under <data>\Undo\<id>\. Files that get replaced are
/// moved into backup\ first; everything else is reversible from the record alone. Clones share one journal.
#[derive(Clone)]
pub struct RollbackJournal {
    inner: Arc<Inner>,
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
        Ok(Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State { writer, info, backup_counter: 0 }),
                backup_directory,
                id,
                directory,
                cross_volume: Mutex::new(None),
            }),
        })
    }

    pub fn id(&self) -> &str {
        &self.inner.id
    }

    pub fn directory(&self) -> &Path {
        &self.inner.directory
    }

    pub fn change_count(&self) -> i32 {
        self.lock().info.change_count
    }

    pub fn complete(&self, status: UndoStatus) {
        let mut state = self.lock();
        state.info.status = status;
        save_info(&mut state.info);
    }

    /// Test seam: backups copy and then delete, as they do when the file and the undo folder are on different
    /// volumes, even when both paths share a drive. `before_copy` runs before each file is copied and may fail
    /// that copy partway.
    #[cfg(test)]
    pub(crate) fn use_cross_volume_copy(&self, before_copy: Option<BeforeCopy>) {
        *self.inner.cross_volume.lock().unwrap() = Some(before_copy);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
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

    /// Moves `path` into backup storage, copying when forced to by the test seam or by another volume.
    fn move_to_backup(&self, path: &Path, backup: &Path, directory: bool) -> io::Result<()> {
        let seam = self.inner.cross_volume.lock().unwrap_or_else(|e| e.into_inner());
        let (force, before_copy) = match &*seam {
            Some(hook) => (true, hook.as_ref()),
            None => (false, None),
        };
        if directory {
            move_directory_with(path, backup, force, before_copy, true)
        } else {
            move_file_with(path, backup, force, before_copy)
        }
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl ChangeJournal for RollbackJournal {
    fn file_created(&self, path: &Path) {
        self.append(JournalRecord {
            op: JournalRecord::FILE_CREATED.into(),
            path: Some(path_text(path)),
            ..Default::default()
        });
    }

    fn file_create_abandoned(&self, path: &Path) {
        self.append(JournalRecord {
            op: JournalRecord::FILE_CREATE_ABANDONED.into(),
            path: Some(path_text(path)),
            ..Default::default()
        });
    }

    /// The record goes in first: if the move then fails or the process dies, undo finds no backup and leaves
    /// whatever is at the path (the original) alone. A file on another volume is copied, and the original is
    /// deleted only after that copy has been published under its backup name.
    fn backup_file(&self, path: &Path) -> io::Result<()> {
        let mut state = self.lock();
        state.backup_counter += 1;
        let name = format!("f{:07}", state.backup_counter);
        let backup = self.inner.backup_directory.join(&name);
        let length = fs::metadata(path)?.len() as i64;
        let record = JournalRecord {
            op: JournalRecord::FILE_REPLACED.into(),
            path: Some(path_text(path)),
            backup: Some(name),
            ..Default::default()
        };
        Self::append_locked(&mut state, &record);
        self.move_to_backup(path, &backup, false)?;
        state.info.backup_bytes += length;
        Ok(())
    }

    fn directory_created(&self, path: &Path) {
        self.append(JournalRecord {
            op: JournalRecord::DIR_CREATED.into(),
            path: Some(path_text(path)),
            ..Default::default()
        });
    }

    fn backup_directory(&self, path: &Path) -> io::Result<()> {
        let mut state = self.lock();
        state.backup_counter += 1;
        let name = format!("d{:07}", state.backup_counter);
        let backup = self.inner.backup_directory.join(&name);
        let record = JournalRecord {
            op: JournalRecord::DIR_REPLACED.into(),
            path: Some(path_text(path)),
            backup: Some(name),
            ..Default::default()
        };
        Self::append_locked(&mut state, &record);
        self.move_to_backup(path, &backup, true)
    }

    fn registry_key_created(&self, location: RegLocation) {
        self.append(JournalRecord {
            op: JournalRecord::REG_KEY_CREATED.into(),
            reg: Some(location),
            ..Default::default()
        });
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

    fn shared(&self) -> Arc<dyn ChangeJournal> {
        Arc::new(self.clone())
    }
}

/// The summary is a convenience (the journal itself is what undo needs), so failing to save it never stops a restore.
fn save_info(info: &mut UndoInfo) {
    if let Err(e) = info.save() {
        log::warn(format!("Could not update the undo summary: {e}"));
    }
}

const ERROR_NOT_SAME_DEVICE: i32 = 17;

fn is_different_volume(source: &Path, destination: &Path, error: &io::Error) -> bool {
    if error.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE) {
        return true;
    }
    let root = |p: &Path| paths::path_root(&p.to_string_lossy());
    !root(source).zip(root(destination)).is_some_and(|(a, b)| a.eq_ignore_ascii_case(&b))
}

/// Moves a file. Across volumes that is a copy, and the source is deleted only after the copy has fully
/// succeeded and been published under the destination name.
pub fn move_file(source: &Path, destination: &Path) -> io::Result<()> {
    move_file_with(source, destination, false, None)
}

fn move_file_with(source: &Path, destination: &Path, force: bool, before_copy: Option<&BeforeCopy>) -> io::Result<()> {
    if !force {
        match fs::rename(source, destination) {
            Ok(()) => return Ok(()),
            Err(e) if !is_different_volume(source, destination, &e) => return Err(e),
            Err(_) => {}
        }
    }
    // Publish under the destination name only once the copy has finished, so a partial file is never a backup.
    let partial = partial_file_path(destination);
    let copied = (|| {
        if let Some(hook) = before_copy {
            hook(source, destination)?;
        }
        fs::copy(source, &partial)?;
        fs::rename(&partial, destination)
    })();
    if let Err(e) = copied {
        let _ = fs::remove_file(&partial);
        return Err(e);
    }
    remove_file_forced(source)
}

fn partial_file_path(destination: &Path) -> PathBuf {
    let name = destination.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    destination.with_file_name(format!(".{name}.{}.partial", uuid::Uuid::new_v4().simple()))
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

/// Moves a directory. Across volumes that is a copy, then the source is deleted.
pub fn move_directory(source: &Path, destination: &Path) -> io::Result<()> {
    move_directory_with(source, destination, false, None, false)
}

fn move_directory_with(
    source: &Path,
    destination: &Path,
    force: bool,
    before_copy: Option<&BeforeCopy>,
    mark_incomplete_backup: bool,
) -> io::Result<()> {
    if !force {
        match fs::rename(source, destination) {
            Ok(()) => return Ok(()),
            Err(e) if !is_different_volume(source, destination, &e) => return Err(e),
            Err(_) => {}
        }
    }
    // A rename cannot cross volumes: copy, then delete the source. The marker goes down first, so a copy that
    // dies partway is not a finished backup.
    let marker = mark_incomplete_backup.then(|| incomplete_backup_marker(destination));
    let copied = (|| {
        if let Some(marker) = &marker {
            fs::write(marker, b"")?;
        }
        copy_directory(source, destination, before_copy)?;
        if let Some(marker) = &marker {
            fs::remove_file(marker)?;
        }
        Ok(())
    })();
    if let Err(e) = copied {
        remove_partial_backup(destination, marker.as_deref());
        return Err(e);
    }
    fs::remove_dir_all(source)
}

/// A directory backup undo may restore. Missing, or still marked unfinished, does not count.
pub fn is_complete_directory_backup(backup: &Path) -> bool {
    backup.is_dir() && !incomplete_backup_marker(backup).exists()
}

pub(crate) fn incomplete_backup_marker(backup: &Path) -> PathBuf {
    let mut text = backup.as_os_str().to_owned();
    text.push(".incomplete");
    PathBuf::from(text)
}

/// Drops a cross-volume copy that did not finish. The marker stays if the partial tree cannot be removed.
fn remove_partial_backup(destination: &Path, marker: Option<&Path>) {
    if destination.is_dir() && fs::remove_dir_all(destination).is_err() {
        return;
    }
    if let Some(marker) = marker {
        // The tree is already gone, so the marker alone is not a backup undo would restore.
        let _ = fs::remove_file(marker);
    }
}

fn copy_directory(source: &Path, destination: &Path, before_copy: Option<&BeforeCopy>) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_directory(&entry.path(), &target, before_copy)?;
        } else {
            if let Some(hook) = before_copy {
                hook(&entry.path(), &target)?;
            }
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
