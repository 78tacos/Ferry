use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::file_restorer::FileRestorer;
use super::{
    CaptureContext, EntryStream, ProgressSink, Reporter, RestoreContext, ResultSet, ScanContext, effective_size,
};
use crate::error::{CancelToken, Error, Result};
use crate::infrastructure::exclusions::ExclusionRules;
use crate::infrastructure::process::powershell;
use crate::infrastructure::registry::HiveCache;
use crate::infrastructure::shadow_copy::ShadowCopyManager;
use crate::infrastructure::{app_paths, elevation, format, keep_awake, known_folders, log, system_info, user_profiles};
use crate::migrators::{self, Migrator};
use crate::model::{
    CaptureOptions, Inventory, InventoryItem, ItemStatus, MigrationCategory, MigrationProgress, MigrationReport,
    OperationKind, RestoreOptions, ScanOptions, Selection, UserProfileInfo,
};
use crate::packaging::{
    CAPTURE_INFO_ENTRY, CaptureInfo, MANIFEST_ENTRY, PackageReader, PackageWriter, entry_split_first,
};
use crate::rollback::{ChangeJournal, NullJournal, RollbackJournal, UndoStatus};
use crate::time::Timestamp;

/// Runs scans, captures and restores across all migrators.
pub struct MigrationEngine {
    pub migrators: Vec<Box<dyn Migrator>>,
}

impl Default for MigrationEngine {
    fn default() -> Self {
        Self::new(migrators::create_all())
    }
}

impl MigrationEngine {
    pub fn new(mut migrators: Vec<Box<dyn Migrator>>) -> Self {
        migrators.sort_by_key(|m| m.order());
        Self { migrators }
    }

    fn migrator(&self, id: &str) -> Option<&dyn Migrator> {
        self.migrators.iter().find(|m| m.id() == id).map(|m| m.as_ref())
    }

    // ───────────────────────────── Scan (old PC) ─────────────────────────────

    pub fn scan(
        &self,
        options: &ScanOptions,
        progress: Option<ProgressSink>,
        cancel: &CancelToken,
    ) -> Result<Inventory> {
        let started = Instant::now();
        let _awake = keep_awake::start("Ferry is scanning this PC for a migration");
        log::info("Scanning this PC");
        if let Some(p) = &progress {
            p(&MigrationProgress { phase: "Looking at this PC".into(), ..Default::default() });
        }

        let machine = system_info::collect();
        let mut users = filter_users(user_profiles::enumerate(), &options.users);
        let hives = HiveCache::new(false);
        for user in &mut users {
            let hive = hives.get(user).ok();
            let root = hive.as_ref().map(|h| &h.root);
            for folder in known_folders::ALL {
                user.folder_paths.insert(folder.key, known_folders::resolve(folder, &user.profile_path, root));
            }
            user.one_drive_roots = known_folders::one_drive_roots(root, &user.profile_path);
        }

        let exclusions = ExclusionRules::new(&options.exclude_patterns, true);
        let status_sink = progress.clone();
        let context = ScanContext::new(options.clone(), machine, users, hives, exclusions, move |text: &str| {
            if let Some(p) = &status_sink {
                p(&MigrationProgress {
                    phase: "Scanning".into(),
                    current_detail: Some(text.to_string()),
                    ..Default::default()
                });
            }
        });
        if !elevation::is_administrator() {
            context.warn(
                "Ferry is not running as administrator, so only your own account was scanned and Wi-Fi passwords, \
                 machine settings and other users' data can't be included. Restart Ferry as administrator to include them.",
            );
        }

        // Up to four migrators scan at once.
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4.min(self.migrators.len()) {
                scope.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(migrator) = self.migrators.get(i) else { break };
                        if cancel.is_cancelled() {
                            break;
                        }
                        match migrator.scan(&context, cancel) {
                            Ok(()) | Err(Error::Cancelled) => {}
                            Err(e) => {
                                log::error(format!("Scan of {} failed: {e}", migrator.id()));
                                context.warn(format!("Part of the scan ({}) failed: {e}", migrator.id()));
                            }
                        }
                    }
                });
            }
        });
        cancel.check()?;

        let order: HashMap<&str, usize> = self.migrators.iter().enumerate().map(|(i, m)| (m.id(), i)).collect();
        let category_index = |c: MigrationCategory| MigrationCategory::ALL.iter().position(|x| *x == c).unwrap_or(0);
        let mut items = context.take_items();
        items.sort_by(|a, b| {
            category_index(a.category)
                .cmp(&category_index(b.category))
                .then(order.get(a.migrator_id.as_str()).cmp(&order.get(b.migrator_id.as_str())))
                .then(a.group.to_lowercase().cmp(&b.group.to_lowercase()))
                .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        let warnings = context.warnings();
        let ScanContext { machine, users, .. } = context;
        let inventory = Inventory { machine, users, warnings, items, ..Inventory::default() };
        log::info(format!(
            "Scan found {} items ({}) in {}",
            inventory.items.len(),
            format::bytes(inventory.items.iter().map(|i| i.size_bytes).sum()),
            format::duration(started.elapsed().as_secs_f64())
        ));
        Ok(inventory)
    }

    // ──────────────────────────── Capture (old PC) ───────────────────────────

    pub fn capture(
        &self,
        inventory: &Inventory,
        selection: &Selection,
        options: &CaptureOptions,
        writer: &mut PackageWriter,
        progress: Option<ProgressSink>,
        cancel: &CancelToken,
    ) -> Result<MigrationReport> {
        let _awake = keep_awake::start("Ferry is copying this PC's files for a migration");
        let mut report = MigrationReport::new(OperationKind::Capture);
        report.source = Some(inventory.machine.clone());
        report.log_path = log::file_path().map(|p| p.to_string_lossy().into_owned());
        let selected: Vec<&InventoryItem> = inventory.items.iter().filter(|i| selection.contains(&i.id)).collect();
        let total_bytes: i64 = selected.iter().map(|i| effective_size(i, selection)).sum();
        log::info(format!("Capturing {} items ({})", selected.len(), format::bytes(total_bytes)));

        // The package's manifest lists only what is inside it, with the handling chosen for each item.
        let manifest = Inventory {
            format_version: inventory.format_version,
            scan_id: inventory.scan_id,
            created_utc: inventory.created_utc,
            machine: inventory.machine.clone(),
            users: inventory
                .users
                .iter()
                .filter(|u| selected.iter().any(|i| i.user_sid.as_deref() == Some(u.sid.as_str())))
                .cloned()
                .collect(),
            warnings: inventory.warnings.clone(),
            items: selected.iter().map(|i| with_mode(i, selection.mode_for(i))).collect(),
        };
        writer.write_json(MANIFEST_ENTRY, "", &manifest, None)?;
        writer.write_json(
            CAPTURE_INFO_ENTRY,
            "",
            &CaptureInfo {
                included_item_ids: selected.iter().map(|i| i.id.clone()).collect(),
                modes: selection.modes.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                estimated_bytes: total_bytes,
            },
            None,
        )?;

        let results = ResultSet::new();
        for item in &selected {
            results.register(item);
        }
        let reporter = Reporter::new(progress, "Copying from this PC", total_bytes, selected.len() as i32);
        let bytes_reporter = reporter.clone();
        writer.set_progress(move |b| bytes_reporter.bytes(b));
        writer.set_cancel(cancel.clone());

        let hives = HiveCache::new(false);
        let shadow = (options.use_shadow_copy && elevation::is_administrator()).then(ShadowCopyManager::new);
        let outcome = {
            let mut context = CaptureContext::new(
                writer,
                inventory,
                selection,
                options,
                &hives,
                shadow.as_ref(),
                &results,
                reporter.clone(),
            );
            let mut items_done = 0;
            let run = (|| -> Result<()> {
                for migrator in &self.migrators {
                    let items: Vec<InventoryItem> =
                        selected.iter().filter(|i| i.migrator_id == migrator.id()).map(|i| (*i).clone()).collect();
                    if items.is_empty() {
                        continue;
                    }
                    cancel.check()?;
                    reporter.item(&items[0].name, None);
                    match migrator.capture(&mut context, &items, cancel) {
                        Ok(()) => {}
                        Err(e @ (Error::Cancelled | Error::Destination(_))) => return Err(e),
                        Err(e) => {
                            log::error(format!("Capture of {} failed: {e}", migrator.id()));
                            for item in &items {
                                results.error(item, format!("Could not be saved: {e}"));
                            }
                        }
                    }
                    items_done += items.len() as i32;
                    reporter.items_done(items_done);
                }
                context.writer.complete(false)
            })();
            outcome_of(run)
        };
        drop(shadow);
        match outcome {
            Outcome::Done => {}
            Outcome::Cancelled => {
                report.cancelled = true;
                log::warn("Capture cancelled");
            }
            Outcome::Fatal(e) => {
                log::error(format!("Capture stopped: destination failed: {e}"));
                report.fatal_error = Some(e);
            }
        }

        results.fill_report(&mut report, selected.iter().copied());
        report.finished_utc = Timestamp::now();
        report.refresh();
        reporter.bytes(writer.content_bytes());
        reporter.force();
        log::info(format!(
            "Capture finished: {} in {} entries",
            format::bytes(writer.content_bytes()),
            writer.entry_count()
        ));
        Ok(report)
    }

    // ──────────────────────────── Restore (new PC) ───────────────────────────

    /// Applies a package. The reader must be positioned just after the manifest (see
    /// [`PackageReader::read_manifest`]).
    pub fn restore(
        &self,
        reader: &mut PackageReader,
        inventory: &Inventory,
        selection: &Selection,
        options: &RestoreOptions,
        progress: Option<ProgressSink>,
        cancel: &CancelToken,
    ) -> Result<MigrationReport> {
        let _awake = keep_awake::start("Ferry is moving files and settings onto this PC");
        let mut report = MigrationReport::new(OperationKind::Restore);
        report.source = Some(inventory.machine.clone());
        let target = system_info::collect();
        report.target = Some(target.clone());
        report.dry_run = options.dry_run;
        report.log_path = log::file_path().map(|p| p.to_string_lossy().into_owned());
        let target_users = user_profiles::enumerate();
        let selected: Vec<&InventoryItem> = inventory.items.iter().filter(|i| selection.contains(&i.id)).collect();
        let items: HashMap<&str, &InventoryItem> = selected.iter().map(|i| (i.id.as_str(), *i)).collect();
        let total_bytes: i64 = selected.iter().map(|i| effective_size(i, selection)).sum();
        log::info(format!(
            "Restoring {} items from {}{}{}",
            selected.len(),
            inventory.machine.computer_name,
            if options.dry_run { " (dry run)" } else { "" },
            options.sandbox_root.as_ref().map(|s| format!(" into sandbox {s}")).unwrap_or_default()
        ));

        if options.create_restore_point && !options.dry_run && options.sandbox_root.is_none() {
            create_restore_point(&mut report, progress.as_ref(), cancel)?;
        }

        let mut mapped_targets: Vec<String> = Vec::new();
        for sid in options.user_map.values() {
            let name = target_users
                .iter()
                .find(|u| u.sid.eq_ignore_ascii_case(sid))
                .map(|u| u.account_name.clone())
                .unwrap_or_else(|| sid.to_string());
            if !mapped_targets.iter().any(|m| m.eq_ignore_ascii_case(&name)) {
                mapped_targets.push(name);
            }
        }
        let rollback = if options.dry_run {
            None
        } else {
            Some(RollbackJournal::create(&inventory.machine.computer_name, mapped_targets)?)
        };
        let null = NullJournal;
        let journal: &dyn ChangeJournal = match &rollback {
            Some(r) => r,
            None => &null,
        };

        let reporter = Reporter::new(progress, "Moving your stuff", total_bytes, 0);
        let bytes_reporter = reporter.clone();
        reader.set_progress(move |b| bytes_reporter.bytes(b));

        {
            let context = RestoreContext::new(
                inventory,
                selection,
                options,
                target,
                target_users,
                HiveCache::new(true),
                journal,
                Some(reporter.clone()),
            );
            std::thread::scope(|scope| {
                FileRestorer::start_workers(&context, scope);
                let _stop = StopWorkers(&context.files);

                let mut unknown_migrators: HashSet<String> = HashSet::new();
                let read = (|| -> Result<()> {
                    while let Some(entry) = reader.next_entry()? {
                        cancel.check()?;
                        if entry.name().starts_with("manifest/") {
                            continue;
                        }
                        let Some(item) = items.get(entry.item_id()).copied() else { continue };
                        if matches!(context.results.status_of(item), ItemStatus::Skipped | ItemStatus::Failed) {
                            continue;
                        }
                        let (migrator_id, tail) = entry_split_first(entry.name());
                        let tail = tail.to_string();
                        let Some(migrator) = self.migrator(migrator_id) else {
                            if unknown_migrators.insert(migrator_id.to_string()) {
                                report.notes.push(format!(
                                    "This version of Ferry doesn't know how to restore \"{migrator_id}\" data; it was skipped. \
                                     Update Ferry and run the migration again."
                                ));
                            }
                            continue;
                        };
                        if reporter.current_item().as_deref() != Some(item.name.as_str()) {
                            reporter.item(&item.name, None);
                        }
                        let mut stream = EntryStream::new(entry, reader);
                        match migrator.restore_entry(&context, item, &mut stream, cancel) {
                            Ok(()) => {}
                            Err(
                                e @ (Error::Cancelled
                                | Error::DiskFull(_)
                                | Error::InvalidData(_)
                                | Error::PackageRead(_)
                                | Error::Remote(_)),
                            ) => return Err(e),
                            Err(e) => {
                                log::error(format!("Restoring {} failed: {e}", stream.name()));
                                context.results.error(item, format!("{tail}: {e}"));
                            }
                        }
                    }
                    // Files still being written in the background; a full disk there is reported here.
                    context.files.drain(true)
                })();
                match outcome_of(read) {
                    Outcome::Done => {}
                    Outcome::Cancelled => {
                        report.cancelled = true;
                        log::warn("Restore cancelled");
                    }
                    Outcome::Fatal(e) => {
                        // Disk full, a damaged package, the other PC going away, or anything unexpected: stop, but
                        // still finish what arrived and close the undo journal properly.
                        log::error(format!("Restore stopped: {e}"));
                        report.fatal_error = Some(e);
                    }
                }

                // After a stop, let in-flight background writes settle so the journal is complete.
                let _ = context.files.drain(false);

                // Finishing steps (app installs, Wi-Fi, printers) still run for what arrived, unless cancelled.
                if !report.cancelled {
                    for migrator in &self.migrators {
                        let owned: Vec<InventoryItem> = selected
                            .iter()
                            .filter(|i| {
                                i.migrator_id == migrator.id() && context.results.status_of(i) != ItemStatus::Skipped
                            })
                            .map(|i| (*i).clone())
                            .collect();
                        if owned.is_empty() {
                            continue;
                        }
                        reporter.item(&owned[0].name, Some("Finishing up"));
                        match migrator.complete_restore(&context, &owned, cancel) {
                            Ok(()) => {}
                            Err(Error::Cancelled) => {
                                report.cancelled = true;
                                break;
                            }
                            Err(e) => {
                                log::error(format!("Finishing {} failed: {e}", migrator.id()));
                                for item in &owned {
                                    context.results.error(item, format!("Could not finish: {e}"));
                                }
                            }
                        }
                    }
                }
                let _ = context.files.drain(false);
                context.results.fill_report(&mut report, selected.iter().copied());
            });
        }

        if let Some(rollback) = rollback {
            rollback.complete(if report.cancelled {
                UndoStatus::Cancelled
            } else if report.fatal_error.is_some() {
                UndoStatus::Failed
            } else {
                UndoStatus::Completed
            });
            let changes = rollback.change_count();
            let id = rollback.id().to_string();
            let directory = rollback.directory().to_path_buf();
            drop(rollback);
            if changes > 0 {
                report.undo_id = Some(id);
            } else {
                app_paths::try_delete_directory(&directory);
            }
        }
        if !options.dry_run
            && report.items.iter().any(|i| matches!(i.status, ItemStatus::Succeeded | ItemStatus::Warnings))
        {
            report
                .notes
                .push("Sign out and back in (or restart) so Windows and your apps pick up the moved settings.".into());
        }
        report.finished_utc = Timestamp::now();
        report.refresh();
        log::info(format!("Restore finished: {} files, {}", report.total_files, format::bytes(report.total_bytes)));
        Ok(report)
    }
}

/// Stops the background file writers when the restore's thread scope ends, however it ends.
struct StopWorkers<'f>(&'f FileRestorer);

impl Drop for StopWorkers<'_> {
    fn drop(&mut self) {
        self.0.stop_workers();
    }
}

enum Outcome {
    Done,
    Cancelled,
    Fatal(String),
}

fn outcome_of(result: Result<()>) -> Outcome {
    match result {
        Ok(()) => Outcome::Done,
        Err(Error::Cancelled) => Outcome::Cancelled,
        Err(e) => Outcome::Fatal(e.to_string()),
    }
}

fn filter_users(all: Vec<UserProfileInfo>, wanted: &[String]) -> Vec<UserProfileInfo> {
    if !wanted.is_empty() {
        return all
            .into_iter()
            .filter(|u| {
                wanted.iter().any(|w| {
                    w.eq_ignore_ascii_case(&u.sid)
                        || w.eq_ignore_ascii_case(&u.account_name)
                        || w.eq_ignore_ascii_case(&u.user_name)
                })
            })
            .collect();
    }
    if !elevation::is_administrator() {
        // Without admin rights other profiles can't be read anyway.
        let me = elevation::current_user_sid();
        return all.into_iter().filter(|u| u.sid == me).collect();
    }
    all
}

fn with_mode(item: &InventoryItem, mode: Option<&str>) -> InventoryItem {
    let mut copy = item.clone();
    if let Some(mode) = mode.filter(|m| Some(*m) != item.default_mode.as_deref()) {
        copy.default_mode = Some(mode.to_string());
    }
    copy
}

fn create_restore_point(
    report: &mut MigrationReport,
    progress: Option<&ProgressSink>,
    cancel: &CancelToken,
) -> Result<()> {
    if !elevation::is_administrator() {
        return Ok(());
    }
    if let Some(p) = progress {
        p(&MigrationProgress { phase: "Creating a System Restore point".into(), ..Default::default() });
    }
    // Windows makes at most one restore point a day; when it skips one, Checkpoint-Computer only warns, so a warning
    // counts as failure rather than reporting a restore point that doesn't exist.
    let result = powershell::run(
        "Checkpoint-Computer -Description 'Before Ferry migration' -RestorePointType APPLICATION_INSTALL \
         -WarningAction SilentlyContinue -WarningVariable w;\
         if ($w) { [Console]::Error.WriteLine(($w | Out-String).Trim()); exit 3 }",
        cancel,
        Some(Duration::from_secs(300)),
    )?;
    if result.succeeded() {
        report.notes.push("A System Restore point named \"Before Ferry migration\" was created.".into());
    } else {
        log::warn(format!("Restore point not created: {}", result.stderr.trim()));
        report.notes.push(
            "No System Restore point was created (System Protection may be off, or Windows already made one in the last \
             24 hours). Ferry's own undo is still available."
                .into(),
        );
    }
    Ok(())
}
