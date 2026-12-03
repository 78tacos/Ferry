//! Journal and undo regressions, ported from Ferry 1.0's RestoreAndUndoTests and ReviewRegressionTests.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::journal::{incomplete_backup_marker, is_complete_directory_backup};
use super::*;
use crate::error::CancelToken;
use crate::test_support;

fn folder(name: &str) -> PathBuf {
    test_support::init();
    test_support::new_folder(name)
}

fn backup_entries(journal: &RollbackJournal) -> Vec<PathBuf> {
    fs::read_dir(journal.directory().join("backup")).unwrap().map(|e| e.unwrap().path()).collect()
}

fn undo_finished(journal: RollbackJournal) -> crate::model::MigrationReport {
    let id = journal.id().to_string();
    drop(journal);
    undo(&id, None, &CancelToken::new()).unwrap()
}

fn disk_full() -> io::Error {
    io::Error::other("The disk is full.")
}

#[test]
fn cross_volume_directory_replace_copies_the_original_and_undo_restores_it() {
    let dir = folder("xvol-dir").join("xvol-profile");
    fs::create_dir_all(dir.join("Local")).unwrap();
    fs::write(dir.join("Preferences"), "original").unwrap();
    fs::write(dir.join("Local").join("Cookies"), "session").unwrap();

    let journal = RollbackJournal::create("OLDPC", Vec::new()).unwrap();
    let copied = Arc::new(AtomicUsize::new(0));
    let counter = copied.clone();
    journal.use_cross_volume_copy(Some(Box::new(move |source: &Path, _: &Path| {
        assert!(source.is_file());
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(())
    })));
    journal.backup_directory(&dir).unwrap();

    assert!(!dir.exists());
    assert_eq!(copied.load(Ordering::SeqCst), 2);
    let saved = backup_entries(&journal).into_iter().filter(|p| p.is_dir()).collect::<Vec<_>>();
    assert_eq!(saved.len(), 1);
    let saved = &saved[0];
    assert!(!incomplete_backup_marker(saved).exists());
    assert_eq!(fs::read_to_string(saved.join("Preferences")).unwrap(), "original");
    assert_eq!(fs::read_to_string(saved.join("Local").join("Cookies")).unwrap(), "session");

    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("Preferences"), "migrated").unwrap();
    let report = undo_finished(journal);
    assert!(!report.has_failures());
    assert_eq!(fs::read_to_string(dir.join("Preferences")).unwrap(), "original");
    assert_eq!(fs::read_to_string(dir.join("Local").join("Cookies")).unwrap(), "session");
    assert!(!saved.exists());
}

#[test]
fn rerunning_a_partial_undo_never_deletes_restored_originals() {
    use std::os::windows::fs::OpenOptionsExt;

    let root = folder("undo-rerun");
    let replaced = root.join("settings.ini");
    let created = root.join("new.txt");
    fs::write(&replaced, "original").unwrap();

    let journal = RollbackJournal::create("OLDPC", Vec::new()).unwrap();
    journal.backup_file(&replaced).unwrap();
    fs::write(&replaced, "migrated").unwrap();
    journal.file_created(&created);
    fs::write(&created, "new").unwrap();
    journal.complete(UndoStatus::Completed);
    let id = journal.id().to_string();
    drop(journal);

    // First attempt: the new file is open elsewhere, so only part of the undo succeeds.
    let first = {
        let _locked = fs::OpenOptions::new().read(true).share_mode(0).open(&created).unwrap();
        undo(&id, None, &CancelToken::new()).unwrap()
    };
    assert!(first.items.iter().map(|i| i.files_failed).sum::<i32>() > 0);
    assert_eq!(fs::read_to_string(&replaced).unwrap(), "original");
    assert_eq!(find(&id).unwrap().status, UndoStatus::PartiallyUndone);

    // The second attempt finishes the job and must leave the restored original alone.
    let second = undo(&id, None, &CancelToken::new()).unwrap();
    assert!(!second.has_failures());
    assert_eq!(fs::read_to_string(&replaced).unwrap(), "original");
    assert!(!created.exists());
    assert_eq!(find(&id).unwrap().status, UndoStatus::Undone);
}

#[test]
fn a_failed_cross_volume_file_copy_does_not_lose_the_original_on_undo() {
    let path = folder("undo-xvol-file").join("settings.ini");
    fs::write(&path, "original").unwrap();
    let journal = RollbackJournal::create("OLDPC", Vec::new()).unwrap();
    journal.use_cross_volume_copy(Some(Box::new(|_: &Path, _: &Path| Err(disk_full()))));

    let error = journal.backup_file(&path).unwrap_err();
    assert_eq!(error.to_string(), "The disk is full.");
    assert_eq!(fs::read_to_string(&path).unwrap(), "original");
    assert!(backup_entries(&journal).is_empty());

    let report = undo_finished(journal);
    assert!(!report.has_failures());
    assert_eq!(fs::read_to_string(&path).unwrap(), "original");
}

#[test]
fn a_failed_cross_volume_directory_copy_does_not_lose_the_original_on_undo() {
    let dir = folder("undo-xvol-dir").join("Profile");
    fs::create_dir_all(dir.join("Local")).unwrap();
    fs::write(dir.join("Preferences"), "settings").unwrap();
    fs::write(dir.join("Local").join("Cookies"), "session").unwrap();

    let journal = RollbackJournal::create("OLDPC", Vec::new()).unwrap();
    let copies = AtomicUsize::new(0);
    journal.use_cross_volume_copy(Some(Box::new(move |_: &Path, _: &Path| {
        if copies.fetch_add(1, Ordering::SeqCst) + 1 >= 2 { Err(disk_full()) } else { Ok(()) }
    })));

    let error = journal.backup_directory(&dir).unwrap_err();
    assert_eq!(error.to_string(), "The disk is full.");
    assert_eq!(fs::read_to_string(dir.join("Preferences")).unwrap(), "settings");
    assert_eq!(fs::read_to_string(dir.join("Local").join("Cookies")).unwrap(), "session");
    assert!(backup_entries(&journal).is_empty());

    let report = undo_finished(journal);
    assert!(!report.has_failures());
    assert_eq!(fs::read_to_string(dir.join("Preferences")).unwrap(), "settings");
    assert_eq!(fs::read_to_string(dir.join("Local").join("Cookies")).unwrap(), "session");
}

#[test]
fn an_unfinished_directory_backup_does_not_replace_the_original_on_undo() {
    // A cross-volume copy that dies after creating the backup folder leaves the marker behind. Undo must not
    // delete the surviving original and put that partial tree back.
    let dir = folder("undo-partial-dir").join("Profile");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("Preferences"), "original").unwrap();

    let journal = RollbackJournal::create("OLDPC", Vec::new()).unwrap();
    journal.backup_directory(&dir).unwrap();
    let saved = backup_entries(&journal).into_iter().find(|p| p.is_dir()).unwrap();
    fs::rename(&saved, &dir).unwrap();
    fs::create_dir_all(&saved).unwrap();
    fs::write(saved.join("Preferences"), "partial").unwrap();
    fs::write(incomplete_backup_marker(&saved), "").unwrap();
    assert!(!is_complete_directory_backup(&saved));

    let report = undo_finished(journal);
    assert!(!report.has_failures());
    assert_eq!(fs::read_to_string(dir.join("Preferences")).unwrap(), "original");
    assert_eq!(fs::read_to_string(saved.join("Preferences")).unwrap(), "partial");
    assert!(dir.is_dir());
}

#[test]
fn a_backup_record_without_a_backup_leaves_the_file_alone() {
    // The journal records a backup before moving the original; if the move never happened, undo must not delete it.
    let path = folder("undo-intent").join("keep.txt");
    fs::write(&path, "original").unwrap();
    let journal = RollbackJournal::create("OLDPC", Vec::new()).unwrap();
    journal.backup_file(&path).unwrap();
    // Simulate the crash between record and move by putting the original back by hand.
    let saved = backup_entries(&journal).pop().unwrap();
    fs::rename(saved, &path).unwrap();

    undo_finished(journal);
    assert_eq!(fs::read_to_string(&path).unwrap(), "original");
}

#[test]
fn an_abandoned_create_cancels_only_the_create_it_follows() {
    // A failed write, then a retry that did write the file: undo still removes the retry's file.
    let path = folder("undo-retry").join("retried.txt");
    let journal = RollbackJournal::create("OLDPC", Vec::new()).unwrap();
    journal.file_created(&path);
    journal.file_create_abandoned(&path);
    journal.file_created(&path);
    fs::write(&path, "written by the retry").unwrap();
    journal.complete(UndoStatus::Completed);

    let report = undo_finished(journal);
    assert!(!report.has_failures());
    assert!(!path.exists());
}
