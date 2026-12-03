//! Writes restored files with the chosen conflict policy, journaling every change for undo.
//!
//! Bulk files (documents, app data) can be written in the background: their content is read from the package in
//! order, then up to [`WRITERS`] files are written to disk at once. Creating a file costs far more than its bytes on
//! most PCs (antivirus scans each one as it's closed), so overlapping them matters for folders full of small files.
//! Large files always stream straight through.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Condvar, Mutex};

use sha2::{Digest, Sha256};

use super::{EntryStream, RestoreContext};
use crate::error::{CancelToken, Error, Result, io_message};
use crate::infrastructure::fs_util::{
    ATTR_ARCHIVE, ATTR_HIDDEN, ATTR_NOT_CONTENT_INDEXED, ATTR_READONLY, ATTR_SYSTEM, open_shared_read, set_attributes,
    set_times, set_times_on,
};
use crate::infrastructure::remap::PathRemapper;
use crate::infrastructure::{log, paths, shell_link};
use crate::model::{ConflictPolicy, InventoryItem};
use crate::packaging::EntryHeader;
use crate::time::Timestamp;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileOutcome {
    Written,
    Replaced,
    KeptBoth,
    SkippedIdentical,
    SkippedExisting,
    Failed,
}

/// How one file is restored.
#[derive(Clone, Default)]
pub struct RestoreFileOptions {
    /// Rewrites paths inside shortcuts (and text settings when `remap_text` is set).
    pub remap: Option<Arc<PathRemapper>>,
    /// Overrides the restore's conflict policy, e.g. settings files that must replace what's there.
    pub policy: Option<ConflictPolicy>,
    pub remap_text: bool,
    /// Let a small file be written in the background. The returned outcome is then only provisional, so callers
    /// that act on it (e.g. registering a font) must not set this. Call `drain_files` before relying on results.
    pub background: bool,
}

const KEPT_ATTRIBUTES: u32 = ATTR_READONLY | ATTR_HIDDEN | ATTR_SYSTEM | ATTR_ARCHIVE | ATTR_NOT_CONTENT_INDEXED;

/// Files up to this size may be written in the background (bounding memory to WRITERS × this, roughly).
const BACKGROUND_LIMIT: i64 = 2 << 20;
pub(crate) const WRITERS: usize = 12;

const TEXT_SETTING_EXTENSIONS: [&str; 12] =
    [".ini", ".json", ".xml", ".config", ".cfg", ".conf", ".js", ".txt", ".props", ".yaml", ".yml", ".toml"];
/// Extension-less settings files known to be text (Chromium's Preferences).
const TEXT_SETTING_NAMES: [&str; 3] = ["Preferences", ".gitconfig", ".npmrc"];

fn is_text_setting(path: &str) -> bool {
    let ext = paths::extension(path);
    let name = paths::file_name(path);
    TEXT_SETTING_EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(ext))
        || TEXT_SETTING_NAMES.iter().any(|n| n.eq_ignore_ascii_case(name))
}

pub(crate) type Job = Box<dyn for<'c, 'a> FnOnce(&'c RestoreContext<'a>) + Send>;

/// Boxes a closure as a job (a function bound makes the closure generic over the context's lifetimes).
fn job<F>(f: F) -> Job
where
    F: for<'c, 'a> FnOnce(&'c RestoreContext<'a>) + Send + 'static,
{
    Box::new(f)
}

/// File-writing state for one restore. Methods are reached through [`RestoreContext`].
#[derive(Default)]
pub struct FileRestorer {
    pool: Mutex<Option<SyncSender<Job>>>,
    pending: Mutex<usize>,
    idle: Condvar,
    fatal: Mutex<Option<Error>>,
    /// Folders already known to exist (lower-cased), so thousands of files in one folder don't each check it again.
    known_folders: Mutex<HashSet<String>>,
}

enum Source<'e, 'r> {
    Entry(&'e mut EntryStream<'r>),
    Bytes(Vec<u8>),
}

impl FileRestorer {
    /// Starts the background writers. They borrow the context, so they live in a scope that ends with the restore;
    /// [`FileRestorer::stop_workers`] must be called before the scope ends.
    pub(crate) fn start_workers<'scope, 'env, 'a>(
        ctx: &'env RestoreContext<'a>,
        scope: &'scope std::thread::Scope<'scope, 'env>,
    ) where
        'a: 'env,
    {
        let (tx, rx) = mpsc::sync_channel::<Job>(0);
        let rx = Arc::new(Mutex::new(rx));
        for _ in 0..WRITERS {
            let rx = rx.clone();
            scope.spawn(move || {
                loop {
                    let job = rx.lock().unwrap().recv();
                    let Ok(job) = job else { break };
                    job(ctx);
                    ctx.files.finished_one();
                }
            });
        }
        *ctx.files.pool.lock().unwrap() = Some(tx);
    }

    pub(crate) fn stop_workers(&self) {
        self.pool.lock().unwrap().take();
    }

    fn finished_one(&self) {
        let mut pending = self.pending.lock().unwrap();
        *pending -= 1;
        if *pending == 0 {
            self.idle.notify_all();
        }
    }

    fn submit(&self, ctx: &RestoreContext, job: Job) {
        let sender = self.pool.lock().unwrap().clone();
        match sender {
            Some(tx) => {
                *self.pending.lock().unwrap() += 1;
                if let Err(mpsc::SendError(job)) = tx.send(job) {
                    // The writers are gone; do it here instead.
                    job(ctx);
                    self.finished_one();
                }
            }
            None => job(ctx),
        }
    }

    /// Waits for background writes to finish, then reports a disk-full (or other fatal) failure from them.
    pub(crate) fn drain(&self, throw_on_failure: bool) -> Result<()> {
        let mut pending = self.pending.lock().unwrap();
        while *pending > 0 {
            pending = self.idle.wait(pending).unwrap();
        }
        drop(pending);
        if throw_on_failure { self.throw_if_failed() } else { Ok(()) }
    }

    fn throw_if_failed(&self) -> Result<()> {
        match self.fatal.lock().unwrap().as_ref() {
            Some(Error::DiskFull(path)) => Err(Error::DiskFull(path.clone())),
            Some(e) => Err(Error::msg(e.to_string())),
            None => Ok(()),
        }
    }

    pub(crate) fn restore(
        &self,
        ctx: &RestoreContext,
        entry: &mut EntryStream,
        item: &InventoryItem,
        logical_path: &str,
        options: &RestoreFileOptions,
        cancel: &CancelToken,
    ) -> Result<FileOutcome> {
        self.throw_if_failed()?;
        let header = entry.header().clone();
        if !options.background || ctx.dry_run() || header.length > BACKGROUND_LIMIT {
            return self.write(ctx, &header, Source::Entry(entry), item, logical_path, options, cancel);
        }
        let content = match entry.read_all_bytes() {
            Ok(c) => c,
            Err(Error::EntryAborted) => return Ok(FileOutcome::Failed),
            Err(e) => return Err(e),
        };
        let item = item.clone();
        let logical_path = logical_path.to_string();
        let options = options.clone();
        let cancel = cancel.clone();
        self.submit(
            ctx,
            job(move |ctx: &RestoreContext| {
                match ctx.files.write(ctx, &header, Source::Bytes(content), &item, &logical_path, &options, &cancel) {
                    Ok(_) | Err(Error::Cancelled) => {}
                    Err(e @ Error::DiskFull(_)) => {
                        // Stops the restore at the next file (or when the engine drains).
                        ctx.files.fatal.lock().unwrap().get_or_insert(e);
                    }
                    Err(e) => {
                        log::error(format!("Writing {logical_path} failed: {e}"));
                        ctx.results.file_failed(&item, &logical_path, &e.to_string());
                    }
                }
            }),
        );
        Ok(FileOutcome::Written)
    }

    /// Decides, writes (from the entry or from bytes already read), journals and finishes one file.
    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        ctx: &RestoreContext,
        header: &EntryHeader,
        mut source: Source,
        item: &InventoryItem,
        logical_path: &str,
        options: &RestoreFileOptions,
        cancel: &CancelToken,
    ) -> Result<FileOutcome> {
        let mut target = ctx.redirect(logical_path);
        let mut temp: Option<String> = None;
        let result = self.write_inner(ctx, header, &mut source, item, &mut target, &mut temp, options, cancel);
        // Cancelled, damaged package, or a failed write: never leave a half-written file behind. A new file is
        // written straight to its name and journaled first (so undo removes a partial file if Ferry dies
        // mid-write); once that partial is gone, a compensating record stops undo from later removing some other
        // file at the same path.
        if let Some(temp) = temp {
            let _ = fs::remove_file(&temp);
            if temp == target && !Path::new(&target).is_file() {
                ctx.journal.file_create_abandoned(Path::new(&target));
            }
        }
        // A hash compare may have kept a copy of the entry. Drop it when the write never took it.
        if let Source::Entry(entry) = &mut source {
            entry.release_unused_replay();
        }
        match result {
            Ok(outcome) => Ok(outcome),
            // The old PC gave up on this file and already reported it; a retry entry may follow.
            Err(Error::EntryAborted) => Ok(FileOutcome::Failed),
            Err(e) if e.io().is_some_and(is_disk_full) && !matches!(e, Error::PackageRead(_)) => {
                Err(Error::DiskFull(target))
            }
            Err(Error::Io(e)) => {
                // A problem writing this one file. (Problems reading the package itself are fatal and propagate.)
                if let Source::Entry(entry) = &mut source {
                    let _ = entry.skip();
                }
                ctx.results.file_failed(item, logical_path, &io_message(&e));
                Ok(FileOutcome::Failed)
            }
            Err(e) => Err(e),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_inner(
        &self,
        ctx: &RestoreContext,
        header: &EntryHeader,
        source: &mut Source,
        item: &InventoryItem,
        target: &mut String,
        temp: &mut Option<String>,
        options: &RestoreFileOptions,
        cancel: &CancelToken,
    ) -> Result<FileOutcome> {
        let results = &ctx.results;
        let policy = options.policy.unwrap_or(ctx.options.conflicts);
        let outcome = decide(header, target, policy, ctx.source_computer(), &mut PackageHash::new(source))?;
        if matches!(outcome, FileOutcome::SkippedIdentical | FileOutcome::SkippedExisting) {
            if let Source::Entry(entry) = source {
                entry.skip()?;
            }
            results.file_skipped(item, None);
            return Ok(outcome);
        }
        if ctx.dry_run() {
            if let Source::Entry(entry) = source {
                entry.skip()?;
            }
            results.file_done(item, header.length);
            return Ok(outcome);
        }

        if let Some(parent) = paths::parent(target) {
            self.ensure_directory(ctx, &parent)?;
        }
        // A file that replaces another is written aside first so the original stays intact until the new one is
        // complete. A new file goes straight to its name: it's journaled first, so undo removes it even if Ferry
        // dies part-way, and a failed write deletes it.
        let replacing = outcome == FileOutcome::Replaced;
        if !replacing {
            ctx.journal.file_created(Path::new(target.as_str()));
        }
        let write_path = if replacing { format!("{target}.ferrytmp") } else { target.clone() };
        *temp = Some(write_path.clone());
        let is_shortcut = options.remap.as_ref().is_some_and(|r| !r.is_empty()) && paths::ends_with_ci(target, ".lnk");
        let written: i64;
        {
            let mut output = OpenOptions::new().write(true).create(true).truncate(true).open(&write_path)?;
            let remap_text = options
                .remap
                .as_ref()
                .filter(|r| options.remap_text && !r.is_empty() && is_text_setting(target) && header.length < 16 << 20);
            match (remap_text, &mut *source) {
                (Some(remap), source) => {
                    let content = match source {
                        Source::Entry(entry) => entry.read_all_bytes()?,
                        Source::Bytes(bytes) => std::mem::take(bytes),
                    };
                    output.write_all(&remap_text_content(&content, remap))?;
                    written = content.len() as i64;
                }
                (None, Source::Entry(entry)) => {
                    let mut buffered = io::BufWriter::with_capacity(1 << 20, &mut output);
                    written = entry.copy_to(&mut buffered)? as i64;
                    buffered.flush()?;
                }
                (None, Source::Bytes(bytes)) => {
                    output.write_all(bytes)?;
                    written = bytes.len() as i64;
                }
            }
            cancel.check()?;
            // Setting times on the open handle saves reopening the file (each open is another antivirus scan).
            if !is_shortcut {
                try_set_times_on(&output, header);
            }
        }

        if replacing {
            // Renaming works on read-only files, so the original keeps its attributes in undo storage.
            ctx.journal.backup_file(Path::new(target.as_str()))?;
            fs::rename(&write_path, target.as_str())?;
        }
        *temp = None;

        if is_shortcut {
            shell_link::retarget(Path::new(target.as_str()), options.remap.as_ref().unwrap());
            try_set_times(target, header);
        }
        apply_attributes(target, header);
        results.file_done(item, written);
        Ok(outcome)
    }

    /// Writes in-memory data as a file (used for settings rebuilt on the new PC).
    pub(crate) fn write_bytes(
        &self,
        ctx: &RestoreContext,
        item: &InventoryItem,
        logical_path: &str,
        data: &[u8],
        replace: bool,
    ) -> Result<()> {
        let target = ctx.redirect(logical_path);
        if ctx.dry_run() {
            return Ok(());
        }
        if let Some(parent) = paths::parent(&target) {
            self.ensure_directory(ctx, &parent)?;
        }
        let path = Path::new(&target);
        if path.is_file() {
            if !replace {
                return Ok(());
            }
            ctx.journal.backup_file(path)?;
            fs::write(path, data)?;
        } else {
            ctx.journal.file_created(path);
            if let Err(e) = fs::write(path, data) {
                // Same rule as a restored file: no partial left behind, and undo must not later delete
                // something else that appears at this path.
                let _ = fs::remove_file(path);
                if !path.is_file() {
                    ctx.journal.file_create_abandoned(path);
                }
                return Err(e.into());
            }
        }
        ctx.results.file_done(item, data.len() as i64);
        Ok(())
    }

    pub(crate) fn restore_directory(
        &self,
        ctx: &RestoreContext,
        header: &EntryHeader,
        logical_path: &str,
    ) -> Result<()> {
        if ctx.dry_run() {
            return Ok(());
        }
        let target = ctx.redirect(logical_path);
        self.ensure_directory(ctx, &target)?;
        try_set_times(&target, header);
        Ok(())
    }

    /// Creates a directory (and missing parents), journaling each one created.
    pub(crate) fn ensure_directory(&self, ctx: &RestoreContext, path: &str) -> io::Result<()> {
        let key = path.to_lowercase();
        if ctx.dry_run() || self.known_folders.lock().unwrap().contains(&key) {
            return Ok(());
        }
        let mut missing = Vec::new();
        let mut dir = Some(path.to_string());
        while let Some(d) = dir.filter(|d| !d.is_empty() && !Path::new(d).is_dir()) {
            dir = paths::parent(&d);
            missing.push(d);
        }
        for d in missing.iter().rev() {
            match fs::create_dir(d) {
                Ok(()) => ctx.journal.directory_created(Path::new(d)),
                // Background writers can race to create the same folder; only the one that creates it records it.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        self.known_folders.lock().unwrap().insert(key);
        Ok(())
    }

    /// Moves an existing directory aside (into undo storage) so a fresh copy can take its place.
    pub(crate) fn replace_directory(&self, ctx: &RestoreContext, logical_path: &str) -> io::Result<()> {
        let target = ctx.redirect(logical_path);
        if ctx.dry_run() || !Path::new(&target).is_dir() {
            return Ok(());
        }
        ctx.journal.backup_directory(Path::new(&target))?;
        self.known_folders.lock().unwrap().retain(|k| !paths::is_under_str(k, &target));
        Ok(())
    }
}

/// The package's recorded SHA-256 for the file being restored, looked up at most once. Content already in memory is
/// hashed directly (it was checked against that record when it was read).
struct PackageHash<'s, 'e, 'r> {
    source: &'s mut Source<'e, 'r>,
    resolved: Option<Option<[u8; 32]>>,
}

impl<'s, 'e, 'r> PackageHash<'s, 'e, 'r> {
    fn new(source: &'s mut Source<'e, 'r>) -> Self {
        Self { source, resolved: None }
    }

    fn get(&mut self) -> Result<Option<[u8; 32]>> {
        if let Some(hash) = self.resolved {
            return Ok(hash);
        }
        let hash = match &mut *self.source {
            Source::Bytes(bytes) => Some(Sha256::digest(bytes.as_slice()).into()),
            Source::Entry(entry) => entry.ensure_content_hash()?,
        };
        self.resolved = Some(hash);
        Ok(hash)
    }
}

fn decide(
    header: &EntryHeader,
    target: &mut String,
    policy: ConflictPolicy,
    source_computer: &str,
    hash: &mut PackageHash,
) -> Result<FileOutcome> {
    let Ok(existing) = fs::metadata(target.as_str()) else { return Ok(FileOutcome::Written) };
    if !existing.is_file() {
        return Ok(FileOutcome::Written);
    }
    if is_same(Path::new(target.as_str()), &existing, header, hash)? {
        return Ok(FileOutcome::SkippedIdentical);
    }
    Ok(match policy {
        ConflictPolicy::Skip => FileOutcome::SkippedExisting,
        ConflictPolicy::Overwrite => FileOutcome::Replaced,
        ConflictPolicy::OverwriteIfNewer => {
            let existing_time = existing.modified().map(Timestamp::from_system_time).unwrap_or_default();
            if header.modified().seconds_since(existing_time) > 2.0 {
                FileOutcome::Replaced
            } else {
                FileOutcome::SkippedExisting
            }
        }
        ConflictPolicy::KeepBoth => {
            // Re-running a migration must not pile up copies: an identical "(from OLDPC)" file counts as done.
            for n in 1..100 {
                let candidate = alternate_name(target, source_computer, n);
                match fs::metadata(&candidate) {
                    Err(_) => {
                        *target = candidate;
                        return Ok(FileOutcome::KeptBoth);
                    }
                    Ok(m) if is_same(Path::new(&candidate), &m, header, hash)? => {
                        return Ok(FileOutcome::SkippedIdentical);
                    }
                    Ok(_) => {}
                }
            }
            FileOutcome::SkippedExisting
        }
    })
}

/// Same length and a modified time within two seconds (FAT's resolution). That pair is only a pre-filter: when the
/// package recorded a SHA-256, the existing bytes have to match it too. With no hash, length and time still count
/// as the same file.
fn is_same(path: &Path, existing: &fs::Metadata, header: &EntryHeader, hash: &mut PackageHash) -> Result<bool> {
    let modified = existing.modified().map(Timestamp::from_system_time).unwrap_or_default();
    if existing.len() as i64 != header.length || header.modified().seconds_since(modified).abs() > 2.0 {
        return Ok(false);
    }
    // The bytes couldn't be checked: let the conflict policy run instead of skipping a file that may differ.
    let Ok(existing_hash) = hash_file(path) else { return Ok(false) };
    Ok(match hash.get()? {
        None => true,
        Some(recorded) => recorded == existing_hash,
    })
}

fn hash_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = open_shared_read(path)?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher)?;
    Ok(hasher.finalize().into())
}

/// "Report.docx" → "Report (from OLDPC).docx", then "Report (from OLDPC 2).docx" and so on.
pub fn alternate_name(path: &str, source_computer: &str, n: u32) -> String {
    let dir = paths::parent(path).unwrap_or_default();
    let name = paths::file_stem(path);
    let ext = paths::extension(path);
    let suffix = if n <= 1 { format!("from {source_computer}") } else { format!("from {source_computer} {n}") };
    paths::join(&dir, &format!("{name} ({suffix}){ext}"))
}

/// Rewrites paths in a text settings file. Settings files are overwhelmingly UTF-8 or UTF-16 with a BOM; anything
/// else is left untouched.
fn remap_text_content(content: &[u8], remap: &PathRemapper) -> Vec<u8> {
    if content.len() >= 2 && content[0] == 0xFF && content[1] == 0xFE {
        let units: Vec<u16> =
            content[2..].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let text = String::from_utf16_lossy(&units);
        let remapped = remap.remap(&text);
        if remapped == text {
            return content.to_vec();
        }
        let mut out = vec![0xFF, 0xFE];
        out.extend(remapped.encode_utf16().flat_map(u16::to_le_bytes));
        return out;
    }
    let (offset, text) = if content.starts_with(&[0xEF, 0xBB, 0xBF]) {
        (3, String::from_utf8_lossy(&content[3..]).into_owned())
    } else {
        match std::str::from_utf8(content) {
            Ok(t) => (0, t.to_string()),
            Err(_) => return content.to_vec(),
        }
    };
    let remapped = remap.remap(&text);
    if remapped == text {
        return content.to_vec();
    }
    let mut out = content[..offset].to_vec();
    out.extend_from_slice(remapped.as_bytes());
    out
}

/// Applies read-only, hidden and system. A new file already has Archive, so plain files need no call at all.
fn apply_attributes(path: &str, header: &EntryHeader) {
    let attributes = header.attributes as u32 & KEPT_ATTRIBUTES;
    if attributes & !ATTR_ARCHIVE == 0 {
        return;
    }
    if let Err(e) = set_attributes(Path::new(path), attributes) {
        log::debug(format!("Could not set attributes on {path}: {}", io_message(&e)));
    }
}

fn try_set_times_on(file: &File, header: &EntryHeader) {
    if let Err(e) = set_times_on(file, Some(header.created()), Some(header.modified())) {
        log::debug(format!("Could not set file times: {}", io_message(&e)));
    }
}

fn try_set_times(path: &str, header: &EntryHeader) {
    if let Err(e) = set_times(Path::new(path), Some(header.created()), Some(header.modified())) {
        log::debug(format!("Could not set times on {path}: {}", io_message(&e)));
    }
}

fn is_disk_full(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(0x70) | Some(0x27))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternate_names_keep_the_extension() {
        assert_eq!(alternate_name(r"C:\Docs\Report.docx", "OLDPC", 1), r"C:\Docs\Report (from OLDPC).docx");
        assert_eq!(alternate_name(r"C:\Docs\Report.docx", "OLDPC", 2), r"C:\Docs\Report (from OLDPC 2).docx");
        assert_eq!(alternate_name(r"C:\Docs\.gitconfig", "OLDPC", 1), r"C:\Docs\ (from OLDPC).gitconfig");
    }

    #[test]
    fn remaps_text_in_each_encoding() {
        let mut remap = PathRemapper::new();
        remap.add(r"C:\Users\old", r"C:\Users\new");
        let remap = remap.prepared();
        let utf8 = br#"{"dir":"C:\\Users\\old\\x"}"#;
        assert_eq!(remap_text_content(utf8, &remap), br#"{"dir":"C:\\Users\\new\\x"}"#.to_vec());
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(br"path=C:\Users\old\y");
        assert_eq!(&remap_text_content(&bom, &remap)[3..], br"path=C:\Users\new\y");
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend(r"C:\Users\old".encode_utf16().flat_map(u16::to_le_bytes));
        let out = remap_text_content(&utf16, &remap);
        let units: Vec<u16> = out[2..].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(String::from_utf16(&units).unwrap(), r"C:\Users\new");
        let binary = [0xC3u8, 0x28, b'C', b':'];
        assert_eq!(remap_text_content(&binary, &remap), binary.to_vec());
    }
}
