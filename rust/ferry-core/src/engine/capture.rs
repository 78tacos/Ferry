use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};

use super::{Reporter, ResultSet};
use crate::error::{CancelToken, Error, Result, io_message, is_lock_error};
use crate::infrastructure::exclusions::ExclusionRules;
use crate::infrastructure::fs_util::open_shared_read;
use crate::infrastructure::registry::HiveCache;
use crate::infrastructure::registry::{self, CaptureFilter, RegKey, UserHive};
use crate::infrastructure::shadow_copy::ShadowCopyManager;
use crate::infrastructure::walker::{WalkEntry, Walker};

/// A file being read ahead of the writer: its walk entry, entry name, and where its bytes arrive.
type Prefetched = (WalkEntry, String, Receiver<Option<Vec<u8>>>);
use crate::infrastructure::{format, log};
use crate::json::CiMap;
use crate::model::{CaptureOptions, Inventory, InventoryItem, Selection, UserProfileInfo};
use crate::packaging::{FileMeta, PackageWriter};

/// Small files are read this many at a time ahead of the writer.
const READ_AHEAD: usize = 16;
const READ_AHEAD_LIMIT: i64 = 2 << 20;

/// What migrators see while writing the selected items into the package on the old PC.
pub struct CaptureContext<'a> {
    pub writer: &'a mut PackageWriter,
    pub inventory: &'a Inventory,
    pub selection: &'a Selection,
    pub options: &'a CaptureOptions,
    pub hives: &'a HiveCache,
    pub exclusions: Arc<ExclusionRules>,
    pub shadow: Option<&'a ShadowCopyManager>,
    pub results: &'a ResultSet,
    pub(crate) reporter: Arc<Reporter>,
}

impl<'a> CaptureContext<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        writer: &'a mut PackageWriter,
        inventory: &'a Inventory,
        selection: &'a Selection,
        options: &'a CaptureOptions,
        hives: &'a HiveCache,
        shadow: Option<&'a ShadowCopyManager>,
        results: &'a ResultSet,
        reporter: Arc<Reporter>,
    ) -> Self {
        let exclusions = Arc::new(ExclusionRules::new(&options.exclude_patterns, true));
        Self { writer, inventory, selection, options, hives, exclusions, shadow, results, reporter }
    }

    pub fn user_of(&self, item: &InventoryItem) -> Option<&'a UserProfileInfo> {
        self.inventory.find_user(item.user_sid.as_deref())
    }

    pub fn user_registry(&self, item: &InventoryItem) -> Option<Arc<UserHive>> {
        let user = self.user_of(item)?;
        match self.hives.get(user) {
            Ok(hive) => Some(hive),
            Err(error) => {
                self.results.warn(item, format!("Could not open {}'s registry: {error}", user.account_name));
                None
            }
        }
    }

    pub fn mode_of(&self, item: &'a InventoryItem) -> Option<&'a str> {
        self.selection.mode_for(item)
    }

    /// Updates the progress line (throttled, so tiny files don't flood the UI).
    pub fn status(&self, item: Option<&InventoryItem>, detail: Option<&str>) {
        self.reporter.status(item.map(|i| i.name.as_str()), detail);
    }

    /// Opens a file for reading even if another program has it open. Falls back to a shadow copy for files that
    /// are locked. Returns None (with the failure recorded) when the file can't be read at all.
    pub fn open_source(
        &self,
        item: &InventoryItem,
        path: &Path,
        prefer_shadow: bool,
        cancel: &CancelToken,
    ) -> Result<Option<File>> {
        if prefer_shadow && let Some(f) = self.open_from_shadow(path, cancel)? {
            return Ok(Some(f));
        }
        let shown = path.to_string_lossy();
        match open_shared_read(path) {
            Ok(f) => Ok(Some(f)),
            Err(e) if is_lock_error(&e) => {
                if let Some(f) = self.open_from_shadow(path, cancel)? {
                    return Ok(Some(f));
                }
                self.results.file_failed(
                    item,
                    &shown,
                    "it is in use by another program. Close the program and try again.",
                );
                Ok(None)
            }
            // Deleted since the scan.
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(3) => Ok(None),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                self.results.file_failed(item, &shown, "access was denied.");
                Ok(None)
            }
            Err(e) => {
                self.results.file_failed(item, &shown, &io_message(&e));
                Ok(None)
            }
        }
    }

    fn open_from_shadow(&self, path: &Path, cancel: &CancelToken) -> Result<Option<File>> {
        let Some(shadow) = self.shadow.filter(|_| self.options.use_shadow_copy) else { return Ok(None) };
        let Some(shadow_path) = shadow.translate(&path.to_string_lossy(), cancel)? else { return Ok(None) };
        match open_shared_read(Path::new(&shadow_path)) {
            Ok(f) => Ok(Some(f)),
            Err(e) => {
                log::debug(format!("Shadow copy read of {} failed: {}", path.display(), io_message(&e)));
                Ok(None)
            }
        }
    }

    /// Writes one file as an entry, retrying from a shadow copy if it turns out to be locked part-way.
    pub fn capture_file(
        &mut self,
        item: &InventoryItem,
        path: &Path,
        entry_name: &str,
        meta: FileMeta,
        extra: Option<CiMap>,
        cancel: &CancelToken,
    ) -> Result<bool> {
        let Some(mut file) = self.open_source(item, path, false, cancel)? else { return Ok(false) };
        let first = self.writer.write_file(entry_name, &item.id, &mut file, meta, extra.clone());
        drop(file);
        let error = match first {
            Ok(bytes) => {
                self.results.file_done(item, bytes);
                return Ok(true);
            }
            Err(Error::SourceRead(e)) => e,
            Err(e) => return Err(e),
        };
        let shown = path.to_string_lossy();
        let Some(mut retry) = self.open_from_shadow(path, cancel)? else {
            let reason =
                if is_lock_error(&error) { "it is in use by another program.".to_string() } else { io_message(&error) };
            self.results.file_failed(item, &shown, &reason);
            return Ok(false);
        };
        match self.writer.write_file(entry_name, &item.id, &mut retry, meta, extra) {
            Ok(bytes) => {
                self.results.file_done(item, bytes);
                Ok(true)
            }
            Err(Error::SourceRead(again)) => {
                self.results.file_failed(item, &shown, &io_message(&again));
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Writes a whole folder tree as entries "<entry_prefix>/<relative path>".
    ///
    /// Opening a file costs far more than reading a small one (antivirus scans it on open), so up to
    /// [`READ_AHEAD`] small files are opened and read in parallel while the package is written in order.
    pub fn capture_folder(
        &mut self,
        item: &InventoryItem,
        root: &Path,
        entry_prefix: &str,
        rules: Option<&ExclusionRules>,
        cancel: &CancelToken,
    ) -> Result<()> {
        if !root.is_dir() {
            self.results.warn(item, format!("{} no longer exists.", root.display()));
            return Ok(());
        }
        let default_rules = self.exclusions.clone();
        let rules = rules.unwrap_or(&default_rules);
        let max = self.options.max_file_size_bytes;
        std::thread::scope(|scope| -> Result<()> {
            let (job_tx, job_rx) = mpsc::channel::<(PathBuf, SyncSender<Option<Vec<u8>>>)>();
            let job_rx = Arc::new(Mutex::new(job_rx));
            for _ in 0..READ_AHEAD {
                let rx = job_rx.clone();
                scope.spawn(move || {
                    loop {
                        let job = rx.lock().unwrap().recv();
                        let Ok((path, reply)) = job else { break };
                        let _ = reply.send(try_read_small(&path));
                    }
                });
            }

            let mut walker = Walker::new(root, Some(rules), max);
            let mut ahead: VecDeque<Prefetched> = VecDeque::new();
            for entry in walker.by_ref() {
                cancel.check()?;
                let name = format!("{entry_prefix}/{}", entry.relative_path);
                if entry.is_directory {
                    self.writer.write_directory(&name, &item.id, entry.meta())?;
                    continue;
                }
                if entry.length <= READ_AHEAD_LIMIT {
                    let (tx, rx) = mpsc::sync_channel(1);
                    let _ = job_tx.send((entry.full_path.clone(), tx));
                    ahead.push_back((entry, name, rx));
                    while ahead.len() >= READ_AHEAD {
                        let next = ahead.pop_front().unwrap();
                        self.write_read_ahead(item, next, cancel)?;
                    }
                    continue;
                }
                self.status(Some(item), Some(&entry.relative_path));
                self.capture_file(item, &entry.full_path, &name, entry.meta(), None, cancel)?;
            }
            while let Some(next) = ahead.pop_front() {
                self.write_read_ahead(item, next, cancel)?;
            }
            drop(job_tx);
            if walker.stats.cloud_only_skipped > 0 {
                self.results.info(
                    item,
                    format!(
                        "{} skipped (they stay in OneDrive or other cloud storage).",
                        format::count(walker.stats.cloud_only_skipped as i64, "cloud-only file")
                    ),
                );
            }
            Ok(())
        })
    }

    fn write_read_ahead(
        &mut self,
        item: &InventoryItem,
        (entry, name, content): (WalkEntry, String, Receiver<Option<Vec<u8>>>),
        cancel: &CancelToken,
    ) -> Result<()> {
        self.status(Some(item), Some(&entry.relative_path));
        let Some(content) = content.recv().ok().flatten() else {
            // Locked, denied or gone: the normal path retries from a shadow copy and reports the outcome.
            self.capture_file(item, &entry.full_path, &name, entry.meta(), None, cancel)?;
            return Ok(());
        };
        let meta = FileMeta { length: content.len() as i64, ..entry.meta() };
        let bytes = self.writer.write_file(&name, &item.id, &mut &content[..], meta, None)?;
        self.results.file_done(item, bytes);
        Ok(())
    }

    /// Captures a registry subtree as a JSON data entry. Returns false when the key does not exist.
    pub fn capture_registry(
        &mut self,
        item: &InventoryItem,
        base: &RegKey,
        root: &str,
        path: &str,
        entry_name: &str,
        filter: &CaptureFilter,
    ) -> Result<bool> {
        let Some(export) = registry::capture(base, root, path, filter) else { return Ok(false) };
        if export.truncated {
            self.results.warn(item, format!(r"{root}\{path} is very large; only part of it was saved."));
        }
        self.writer.write_json(entry_name, &item.id, &export, None)?;
        Ok(true)
    }
}

fn try_read_small(path: &Path) -> Option<Vec<u8>> {
    let mut file = open_shared_read(path).ok()?;
    let length = file.metadata().ok()?.len();
    if length > (READ_AHEAD_LIMIT * 2) as u64 {
        return None;
    }
    let mut buffer = vec![0u8; length as usize];
    file.read_exact(&mut buffer).ok()?;
    // A file still being written may have grown; take whatever is there now only if it hasn't.
    let mut probe = [0u8; 1];
    matches!(file.read(&mut probe), Ok(0)).then_some(buffer)
}
