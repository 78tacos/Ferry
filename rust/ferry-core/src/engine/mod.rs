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

use std::io::{Read, Write};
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

use crate::error::Result;
use crate::model::MigrationProgress;
use crate::packaging::{EntryHeader, PackageEntry, PackageReader};

/// Receives progress snapshots; called from worker threads.
pub type ProgressSink = Arc<dyn Fn(&MigrationProgress) + Send + Sync>;

/// One package entry being restored, with access to its content. Content left unread is skipped when the next
/// entry is read.
pub struct EntryStream<'a> {
    pub entry: PackageEntry,
    reader: &'a mut PackageReader,
}

impl<'a> EntryStream<'a> {
    pub fn new(entry: PackageEntry, reader: &'a mut PackageReader) -> Self {
        Self { entry, reader }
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
        self.reader.read_all_bytes(self.entry.header.length)
    }

    pub fn read_json<T: serde::de::DeserializeOwned>(&mut self) -> Result<T> {
        self.reader.read_json()
    }

    pub fn content(&mut self) -> impl Read + '_ {
        self.reader.content()
    }

    pub fn copy_to(&mut self, out: &mut dyn Write) -> Result<u64> {
        self.reader.copy_content_to(out)
    }

    pub fn skip(&mut self) -> Result<()> {
        self.reader.skip_content()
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
