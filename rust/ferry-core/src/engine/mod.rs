//! Runs scans, captures and restores across all migrators.

mod capture;
mod file_restorer;
mod plan;
mod preflight;
mod restore;
mod results;
mod runner;
mod scan;
#[cfg(test)]
mod tests;

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub use capture::CaptureContext;
pub use file_restorer::{FileOutcome, FileRestorer, RestoreFileOptions, alternate_name};
pub use plan::MigrationPlan;
pub use preflight::{PreflightIssue, blocking_processes, effective_size, for_capture, for_restore};
pub use restore::RestoreContext;
pub use results::ResultSet;
pub use runner::MigrationEngine;
pub use scan::ScanContext;

use crate::error::{Error, Result};
use crate::infrastructure::app_paths;
use crate::model::MigrationProgress;
use crate::packaging::{EntryHeader, PackageEntry, PackageReader};

/// Receives progress snapshots; called from worker threads.
pub type ProgressSink = Arc<dyn Fn(&MigrationProgress) + Send + Sync>;

/// Content larger than this is spilled to a temp file when it has to be read early to learn its hash.
pub(crate) const REPLAY_IN_MEMORY_LIMIT: i64 = 32 << 20;

/// Content read early (to learn the package's recorded hash) and handed back once to whoever reads it next.
enum Replay {
    Bytes(Vec<u8>),
    File(PathBuf),
}

/// One package entry being restored, with access to its content. Content left unread is skipped when the next
/// entry is read.
pub struct EntryStream<'a> {
    pub entry: PackageEntry,
    reader: &'a mut PackageReader,
    replay: Option<Replay>,
}

impl<'a> EntryStream<'a> {
    pub fn new(entry: PackageEntry, reader: &'a mut PackageReader) -> Self {
        Self { entry, reader, replay: None }
    }

    pub fn name(&self) -> &str {
        self.entry.name()
    }

    pub fn item_id(&self) -> &str {
        self.entry.item_id()
    }

    pub fn header(&self) -> &EntryHeader {
        &self.entry.header
    }

    pub fn read_all_bytes(&mut self) -> Result<Vec<u8>> {
        match self.replay.take() {
            Some(Replay::Bytes(bytes)) => Ok(bytes),
            Some(Replay::File(path)) => {
                let bytes = fs::read(&path);
                let _ = fs::remove_file(&path);
                Ok(bytes?)
            }
            None => self.reader.read_all_bytes(self.entry.header.length),
        }
    }

    /// The entry's content as JSON. Content that is not valid JSON fails only the item that owns it, as in Ferry
    /// 1.0; a package that fails its integrity checks still stops the restore.
    pub fn read_json<T: serde::de::DeserializeOwned>(&mut self) -> Result<T> {
        let bytes = self.read_all_bytes()?;
        crate::json::from_bytes(&bytes).map_err(|e| Error::msg(format!("its settings could not be read ({e})")))
    }

    /// Copies the rest of the content to `out`. Package problems come back as their own errors; failures writing to
    /// `out` come back as `Error::Io`.
    pub fn copy_to(&mut self, out: &mut dyn Write) -> Result<u64> {
        match self.replay.take() {
            Some(Replay::Bytes(bytes)) => {
                out.write_all(&bytes)?;
                Ok(bytes.len() as u64)
            }
            Some(Replay::File(path)) => {
                let copied = fs::File::open(&path).and_then(|mut file| std::io::copy(&mut file, out));
                let _ = fs::remove_file(&path);
                Ok(copied?)
            }
            None => self.reader.copy_content_to(out),
        }
    }

    pub fn skip(&mut self) -> Result<()> {
        self.release_unused_replay();
        self.reader.skip_content()
    }

    /// The SHA-256 the package stored after this entry. Reads (and verifies) the content when it has not been read
    /// yet and keeps those bytes so the next read still returns them. None when the content was already partly
    /// read, or the entry has none.
    pub(crate) fn ensure_content_hash(&mut self) -> Result<Option<[u8; 32]>> {
        if let Some(hash) = self.reader.content_hash() {
            return Ok(Some(hash));
        }
        if !self.entry.header.has_content() || self.replay.is_some() || self.reader.content_started() {
            return Ok(None);
        }
        if self.entry.header.length > REPLAY_IN_MEMORY_LIMIT {
            let path = app_paths::temp().join(format!("replay-{}", uuid::Uuid::new_v4().simple()));
            let spilled = (|| -> Result<()> {
                let file = fs::File::create_new(&path)?;
                let mut writer = std::io::BufWriter::with_capacity(1 << 20, file);
                self.reader.copy_content_to(&mut writer)?;
                writer.flush()?;
                Ok(())
            })();
            if let Err(e) = spilled {
                let _ = fs::remove_file(&path);
                return Err(e);
            }
            self.replay = Some(Replay::File(path));
        } else {
            self.replay = Some(Replay::Bytes(self.reader.read_all_bytes(self.entry.header.length)?));
        }
        Ok(self.reader.content_hash())
    }

    /// Drops bytes kept by [`Self::ensure_content_hash`] when they will not be written.
    pub(crate) fn release_unused_replay(&mut self) {
        if let Some(Replay::File(path)) = self.replay.take() {
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for EntryStream<'_> {
    fn drop(&mut self) {
        self.release_unused_replay();
    }
}

/// Throttled progress reporting shared by the engine, its contexts and the package's byte counter.
pub(crate) struct Reporter {
    sink: Option<ProgressSink>,
    state: Mutex<ReporterState>,
}

struct ReporterState {
    progress: MigrationProgress,
    last: Option<Instant>,
}

impl Reporter {
    pub(crate) fn new(sink: Option<ProgressSink>, phase: &str, bytes_total: i64, items_total: i32) -> Arc<Self> {
        Arc::new(Reporter {
            sink,
            state: Mutex::new(ReporterState {
                progress: MigrationProgress { phase: phase.into(), bytes_total, items_total, ..Default::default() },
                last: None,
            }),
        })
    }

    fn update(&self, force: bool, change: impl FnOnce(&mut MigrationProgress)) {
        let Some(sink) = &self.sink else { return };
        let snapshot = {
            let mut state = self.state.lock().unwrap();
            change(&mut state.progress);
            let p = &mut state.progress;
            p.bytes_total = p.bytes_total.max(p.bytes_done);
            if !force && state.last.is_some_and(|l| l.elapsed() < Duration::from_millis(200)) {
                return;
            }
            state.last = Some(Instant::now());
            state.progress.clone()
        };
        sink(&snapshot);
    }

    /// The package's running content-byte total.
    pub(crate) fn bytes(&self, bytes: i64) {
        self.update(false, |p| p.bytes_done = bytes);
    }

    pub(crate) fn status(&self, item: Option<&str>, detail: Option<&str>) {
        self.update(false, |p| {
            if let Some(item) = item {
                p.current_item = Some(item.to_string());
            }
            p.current_detail = detail.map(str::to_string);
        });
    }

    pub(crate) fn item(&self, item: &str, phase: Option<&str>) {
        self.update(true, |p| {
            p.current_item = Some(item.to_string());
            if let Some(phase) = phase {
                p.phase = phase.to_string();
            }
        });
    }

    pub(crate) fn items_done(&self, done: i32) {
        self.update(false, |p| p.items_done = done);
    }

    pub(crate) fn force(&self) {
        self.update(true, |_| ());
    }

    pub(crate) fn current_item(&self) -> Option<String> {
        self.state.lock().unwrap().progress.current_item.clone()
    }
}
