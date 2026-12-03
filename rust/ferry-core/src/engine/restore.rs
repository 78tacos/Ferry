use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;

use super::file_restorer::{FileOutcome, FileRestorer, RestoreFileOptions};
use super::{EntryStream, Reporter, ResultSet};
use crate::error::{CancelToken, Result};
use crate::infrastructure::known_folders::{self, KnownFolder};
use crate::infrastructure::process::{self, OutputEncoding, ProcessResult};
use crate::infrastructure::registry::{HiveCache, RegistryRoot};
use crate::infrastructure::remap::PathRemapper;
use crate::infrastructure::{log, paths};
use crate::model::{Inventory, InventoryItem, MachineInfo, RestoreOptions, Selection, UserProfileInfo};
use crate::packaging::EntryHeader;
use crate::rollback::ChangeJournal;

/// What migrators see while applying a package on the new PC. Shared with the background file writers.
pub struct RestoreContext<'a> {
    pub source: &'a Inventory,
    /// What was chosen on this PC, including any change of handling (e.g. reinstall instead of copy).
    pub selection: &'a Selection,
    pub options: &'a RestoreOptions,
    pub target: MachineInfo,
    pub target_users: Vec<UserProfileInfo>,
    pub hives: HiveCache,
    pub journal: &'a dyn ChangeJournal,
    pub results: ResultSet,
    pub files: FileRestorer,
    pub(crate) reporter: Arc<Reporter>,
    /// The old PC's name, made safe for file names.
    source_name: String,
    remappers: Mutex<HashMap<String, Arc<PathRemapper>>>,
    target_folders: Mutex<HashMap<String, String>>,
    state: Mutex<HashMap<String, Box<dyn Any + Send>>>,
}

impl<'a> RestoreContext<'a> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        source: &'a Inventory,
        selection: &'a Selection,
        options: &'a RestoreOptions,
        target: MachineInfo,
        target_users: Vec<UserProfileInfo>,
        hives: HiveCache,
        journal: &'a dyn ChangeJournal,
        reporter: Option<Arc<Reporter>>,
    ) -> Self {
        Self {
            source,
            selection,
            options,
            target,
            target_users,
            hives,
            journal,
            results: ResultSet::new(),
            files: FileRestorer::default(),
            reporter: reporter.unwrap_or_else(|| Reporter::new(None, "", 0, 0)),
            source_name: paths::safe_name_part(&source.machine.computer_name, 63, "old PC"),
            remappers: Mutex::new(HashMap::new()),
            target_folders: Mutex::new(HashMap::new()),
            state: Mutex::new(HashMap::new()),
        }
    }

    pub fn dry_run(&self) -> bool {
        self.options.dry_run
    }

    pub fn is_sandboxed(&self) -> bool {
        self.options.sandbox_root.is_some()
    }

    /// True when changes outside files and the registry (installs, netsh, printers) must not really run.
    pub fn simulate_commands(&self) -> bool {
        self.dry_run() || self.is_sandboxed()
    }

    /// The old PC's name as it goes into file and folder names ("Report (from OLDPC).docx", "From OLDPC\…"). The
    /// package is not authenticated, so separators, ".." and control characters in it are replaced.
    pub fn source_computer(&self) -> &str {
        &self.source_name
    }

    /// Per-restore scratch state for migrators that collect entries before acting on them.
    pub fn with_state<T: Default + Send + 'static, R>(&self, key: &str, f: impl FnOnce(&mut T) -> R) -> R {
        let mut state = self.state.lock().unwrap();
        let slot = state.entry(key.to_string()).or_insert_with(|| Box::new(T::default()));
        f(slot.downcast_mut::<T>().expect("state key reused with a different type"))
    }

    pub fn status(&self, item: Option<&InventoryItem>, detail: Option<&str>) {
        self.reporter.status(item.map(|i| i.name.as_str()), detail);
    }

    pub fn source_user(&self, item: &InventoryItem) -> Option<&'a UserProfileInfo> {
        self.source.find_user(item.user_sid.as_deref())
    }

    /// The user on this PC that the item's source user maps to, or None when unmapped.
    pub fn target_user(&self, item: &InventoryItem) -> Option<&UserProfileInfo> {
        let target_sid = self.options.user_map.get(item.user_sid.as_deref()?)?;
        self.target_users.iter().find(|u| u.sid.eq_ignore_ascii_case(target_sid))
    }

    /// Looks up the target user and records a skip when there is none.
    pub fn try_get_target_user(&self, item: &InventoryItem) -> Option<&UserProfileInfo> {
        let target = self.target_user(item);
        if target.is_none() {
            let name = self.source_user(item).map(|u| u.account_name.as_str()).unwrap_or("this user");
            self.results.mark_skipped(item, format!("No user on this PC was chosen to receive {name}'s data."));
        }
        target
    }

    pub fn user_registry(&self, item: &InventoryItem, target: &UserProfileInfo) -> Option<RegistryRoot> {
        if self.is_sandboxed() {
            return match RegistryRoot::sandbox(&format!("USER_{}", target.sid), "HKCU") {
                Ok(root) => Some(root),
                Err(e) => {
                    self.results
                        .error(item, format!("Could not open the test registry: {}", crate::error::io_message(&e)));
                    None
                }
            };
        }
        match self.hives.get(target) {
            Ok(hive) => Some(RegistryRoot::user(hive, &target.profile_path)),
            Err(error) => {
                self.results.error(item, format!("Could not open {}'s registry: {error}", target.account_name));
                None
            }
        }
    }

    pub fn machine_registry(&self) -> std::io::Result<RegistryRoot> {
        if self.is_sandboxed() { RegistryRoot::sandbox("HKLM", "HKLM") } else { Ok(RegistryRoot::machine()) }
    }

    /// Where a known folder (Documents, Desktop…) is for a user on this PC, honouring OneDrive and folder
    /// redirection.
    pub fn target_folder(&self, target: &UserProfileInfo, folder: KnownFolder) -> String {
        let key = format!("{}|{}", target.sid, folder.key).to_lowercase();
        if let Some(found) = self.target_folders.lock().unwrap().get(&key) {
            return found.clone();
        }
        let hive = self.hives.get(target).ok();
        let resolved = known_folders::resolve(folder, &target.profile_path, hive.as_ref().map(|h| &h.root));
        self.target_folders.lock().unwrap().insert(key, resolved.clone());
        resolved
    }

    /// Rewrites the source user's paths to the target user's, for strings in settings, shortcuts and registry
    /// values.
    pub fn remapper_for(&self, item: &InventoryItem) -> Arc<PathRemapper> {
        let sid = item.user_sid.clone().unwrap_or_default();
        let key = sid.to_lowercase();
        if let Some(found) = self.remappers.lock().unwrap().get(&key) {
            return found.clone();
        }
        let mut remap = PathRemapper::new();
        for (from, to) in self.options.folder_map.iter() {
            remap.add(from, to);
        }
        let source = self.source.find_user(Some(&sid));
        if let (Some(source), Some(target)) = (source, self.target_user(item)) {
            for (key, source_path) in source.folder_paths.iter() {
                if let Some(folder) = known_folders::by_key(key) {
                    remap.add(source_path, &self.target_folder(target, folder));
                }
            }
            remap.add(&source.profile_path, &target.profile_path);
        }
        let remap = Arc::new(remap.prepared());
        self.remappers.lock().unwrap().entry(key).or_insert(remap).clone()
    }

    /// The path actually written: the real path, or its stand-in under the sandbox root for test restores.
    pub fn redirect(&self, path: &str) -> String {
        let Some(sandbox) = &self.options.sandbox_root else { return path.to_string() };
        if path.starts_with(r"\\") {
            return paths::join(&paths::join(sandbox, "UNC"), path.trim_start_matches('\\'));
        }
        let b = path.as_bytes();
        if b.len() >= 3 && b[1] == b':' {
            paths::join(&paths::join(sandbox, &path[..1]), &path[3..])
        } else {
            paths::join(sandbox, path.trim_start_matches('\\'))
        }
    }

    /// Runs an external command that changes the system, journaling how to undo it. In dry runs and sandboxed
    /// restores the command is only logged.
    #[allow(clippy::too_many_arguments)]
    pub fn run(
        &self,
        item: &InventoryItem,
        description: &str,
        file: &str,
        arguments: &str,
        undo_file: Option<&str>,
        undo_arguments: Option<&str>,
        cancel: &CancelToken,
        timeout: Option<Duration>,
    ) -> Result<ProcessResult> {
        if self.simulate_commands() {
            log::info(format!("[{}] Would run: {file} {arguments}", item.name));
            return Ok(ProcessResult::default());
        }
        let result = process::run_raw(
            file,
            arguments,
            cancel,
            Some(timeout.unwrap_or(Duration::from_secs(300))),
            OutputEncoding::Oem,
        )?;
        if let (true, Some(undo_file)) = (result.succeeded(), undo_file) {
            self.journal.command_run(description, undo_file, undo_arguments.unwrap_or(""));
        }
        Ok(result)
    }

    /// Like [`RestoreContext::run`] but for a PowerShell script; the undo is also a PowerShell script.
    pub fn run_powershell(
        &self,
        item: &InventoryItem,
        description: &str,
        script: &str,
        undo_script: Option<&str>,
        cancel: &CancelToken,
        timeout: Option<Duration>,
    ) -> Result<ProcessResult> {
        if self.simulate_commands() {
            log::info(format!("[{}] Would run PowerShell: {script}", item.name));
            return Ok(ProcessResult::default());
        }
        let result = process::powershell::run(script, cancel, timeout)?;
        if let (true, Some(undo)) = (result.succeeded(), undo_script) {
            let utf16: Vec<u8> =
                format!("$ErrorActionPreference='Stop';{undo}").encode_utf16().flat_map(u16::to_le_bytes).collect();
            let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
            self.journal.command_run(
                description,
                &process::system32(r"WindowsPowerShell\v1.0\powershell.exe").to_string_lossy(),
                &format!("-NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {encoded}"),
            );
        }
        Ok(result)
    }

    // ── Files ──

    /// Restores a file entry to `logical_path` (a path on the new PC; sandboxing is applied here).
    pub fn restore_file(
        &self,
        entry: &mut EntryStream,
        item: &InventoryItem,
        logical_path: &str,
        options: &RestoreFileOptions,
        cancel: &CancelToken,
    ) -> Result<FileOutcome> {
        self.files.restore(self, entry, item, logical_path, options, cancel)
    }

    /// Writes in-memory data as a file (used for settings rebuilt on the new PC).
    pub fn write_bytes(&self, item: &InventoryItem, logical_path: &str, data: &[u8], replace: bool) -> Result<()> {
        self.files.write_bytes(self, item, logical_path, data, replace)
    }

    pub fn restore_directory(&self, header: &EntryHeader, logical_path: &str) -> Result<()> {
        self.files.restore_directory(self, header, logical_path)
    }

    /// Creates a directory (and missing parents) at an already-redirected path, journaling each one created.
    pub fn ensure_directory(&self, path: &str) -> std::io::Result<()> {
        self.files.ensure_directory(self, path)
    }

    /// Moves an existing directory aside (into undo storage) so a fresh copy can take its place.
    pub fn replace_directory(&self, logical_path: &str) -> std::io::Result<()> {
        self.files.replace_directory(self, logical_path)
    }

    /// Waits for background file writes; reports a full disk from them.
    pub fn drain_files(&self) -> Result<()> {
        self.files.drain(true)
    }
}
