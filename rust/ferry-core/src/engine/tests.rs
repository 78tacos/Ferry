//! Restore, conflict handling and undo, ported from Ferry 1.0's RestoreAndUndoTests and UserFilesRoundTripTests.

use std::fs;
use std::io::Cursor;
use std::path::Path;

use super::*;
use crate::error::CancelToken;
use crate::infrastructure::exclusions::ExclusionRules;
use crate::infrastructure::registry::{
    HiveCache, KIND_BINARY, KIND_DWORD, KIND_EXPAND_STRING, KIND_STRING, RegKey, RegKeyData, RegValueData, RegistryExport,
    RegistryRoot, UserHive,
};
use crate::infrastructure::remap::PathRemapper;
use crate::infrastructure::{elevation, known_folders, paths, registry, user_profiles};
use crate::json;
use crate::migrators::Migrator;
use crate::migrators::files::UserFilesMigrator;
use crate::model::{
    CaptureOptions, ConflictPolicy, Inventory, InventoryItem, ItemStatus, MachineInfo, RestoreOptions, ScanOptions,
    Selection, UserProfileInfo,
};
use crate::packaging::{FileMeta, PackageHeader, PackageReader, PackageWriter};
use crate::rollback::{self, ChangeJournal, NullJournal, RollbackJournal, UndoStatus};
use crate::test_support;
use crate::time::{Civil, Timestamp};

fn time(year: i64) -> Timestamp {
    Timestamp::from_civil(Civil { year, month: 1, day: 1, hour: 12, ..Default::default() })
}

fn item() -> InventoryItem {
    InventoryItem { id: "test:1".into(), migrator_id: "test".into(), name: "Test item".into(), ..Default::default() }
}

/// A package holding one file entry with `content`, opened for reading.
fn package_with(content: &str, modified: Timestamp) -> PackageReader {
    let mut writer = PackageWriter::create(Vec::new(), PackageHeader::default(), None).unwrap();
    let meta = FileMeta { attributes: 0x80, created: modified, modified, length: content.len() as i64 };
    writer.write_file("test/file.txt", "test:1", &mut content.as_bytes(), meta, None).unwrap();
    writer.complete(false).unwrap();
    let bytes = writer.into_inner().unwrap();
    PackageReader::open(Box::new(Cursor::new(bytes)) as Box<dyn std::io::Read + Send>, |_| None).unwrap()
}

struct Fixture {
    folder: String,
    inventory: Inventory,
    selection: Selection,
    options: RestoreOptions,
}

impl Fixture {
    fn new(policy: ConflictPolicy, dry_run: bool) -> Self {
        test_support::init();
        Fixture {
            folder: test_support::new_folder("restore").to_string_lossy().into_owned(),
            inventory: Inventory { machine: MachineInfo { computer_name: "OLDPC".into(), ..Default::default() }, ..Default::default() },
            selection: Selection::default(),
            options: RestoreOptions { conflicts: policy, dry_run, ..Default::default() },
        }
    }

    fn context<'a>(&'a self, journal: &'a dyn ChangeJournal) -> RestoreContext<'a> {
        RestoreContext::new(
            &self.inventory,
            &self.selection,
            &self.options,
            MachineInfo::default(),
            Vec::new(),
            HiveCache::new(true),
            journal,
            None,
        )
    }

    fn existing(&self, name: &str, content: &str, modified: Timestamp) -> String {
        let path = paths::join(&self.folder, name);
        fs::create_dir_all(paths::parent(&path).unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        crate::infrastructure::fs_util::set_times(Path::new(&path), None, Some(modified)).unwrap();
        path
    }
}

fn restore(ctx: &RestoreContext, content: &str, modified: Timestamp, target: &str, options: &RestoreFileOptions) -> FileOutcome {
    let mut reader = package_with(content, modified);
    let entry = reader.next_entry().unwrap().unwrap();
    let mut stream = EntryStream::new(entry, &mut reader);
    ctx.restore_file(&mut stream, &item(), target, options, &CancelToken::new()).unwrap()
}

fn modified_of(path: &str) -> Timestamp {
    Timestamp::from_system_time(fs::metadata(path).unwrap().modified().unwrap())
}

fn report_item(ctx: &RestoreContext) -> crate::model::ItemResult {
    let mut report = crate::model::MigrationReport::default();
    ctx.results.fill_report(&mut report, [&item()]);
    report.items.remove(0)
}

#[test]
fn new_files_are_written_with_their_timestamps_and_undo_removes_them() {
    let f = Fixture::new(ConflictPolicy::KeepBoth, false);
    let journal = RollbackJournal::create("OLDPC", vec!["tester".into()]).unwrap();
    let target = paths::join(&f.folder, r"deep\new\file.txt");
    {
        let ctx = f.context(&journal);
        assert_eq!(restore(&ctx, "hello", time(2023), &target, &Default::default()), FileOutcome::Written);
        assert_eq!(fs::read_to_string(&target).unwrap(), "hello");
        assert_eq!(modified_of(&target), time(2023));
        assert_eq!(report_item(&ctx).files_done, 1);
    }
    journal.complete(UndoStatus::Completed);
    let id = journal.id().to_string();
    drop(journal);
    let report = rollback::undo(&id, None, &CancelToken::new()).unwrap();
    assert!(!report.has_failures());
    assert!(!Path::new(&target).exists());
    assert!(!Path::new(&paths::join(&f.folder, "deep")).exists());
    assert_eq!(rollback::find(&id).unwrap().status, UndoStatus::Undone);
}

#[test]
fn keep_both_saves_alongside_and_does_not_pile_up_on_rerun() {
    let f = Fixture::new(ConflictPolicy::KeepBoth, false);
    let existing = f.existing("report.docx", "mine", time(2026));
    let journal = RollbackJournal::create("OLDPC", Vec::new()).unwrap();
    let ctx = f.context(&journal);
    assert_eq!(restore(&ctx, "theirs", time(2023), &existing, &Default::default()), FileOutcome::KeptBoth);
    assert_eq!(fs::read_to_string(&existing).unwrap(), "mine");
    assert_eq!(fs::read_to_string(paths::join(&f.folder, "report (from OLDPC).docx")).unwrap(), "theirs");
    assert_eq!(restore(&ctx, "theirs", time(2023), &existing, &Default::default()), FileOutcome::SkippedIdentical);
    assert!(!Path::new(&paths::join(&f.folder, "report (from OLDPC 2).docx")).exists());
}

#[test]
fn overwrite_backs_up_the_original_for_undo() {
    let f = Fixture::new(ConflictPolicy::Overwrite, false);
    let existing = f.existing("settings.ini", "original", time(2026));
    let journal = RollbackJournal::create("OLDPC", Vec::new()).unwrap();
    {
        let ctx = f.context(&journal);
        assert_eq!(restore(&ctx, "migrated", time(2023), &existing, &Default::default()), FileOutcome::Replaced);
    }
    assert_eq!(fs::read_to_string(&existing).unwrap(), "migrated");
    let id = journal.id().to_string();
    drop(journal);
    rollback::undo(&id, None, &CancelToken::new()).unwrap();
    assert_eq!(fs::read_to_string(&existing).unwrap(), "original");
}

#[test]
fn conflict_policies_decide_who_wins() {
    let mid = Timestamp::from_civil(Civil { year: 2024, month: 6, day: 1, ..Default::default() });
    for (policy, incoming, expected, winner) in [
        (ConflictPolicy::OverwriteIfNewer, 2026, FileOutcome::Replaced, "incoming"),
        (ConflictPolicy::OverwriteIfNewer, 2023, FileOutcome::SkippedExisting, "current"),
        (ConflictPolicy::Skip, 2026, FileOutcome::SkippedExisting, "current"),
    ] {
        let f = Fixture::new(policy, false);
        let existing = f.existing(&format!("c-{policy}-{incoming}.txt"), "current", mid);
        let journal = NullJournal;
        let ctx = f.context(&journal);
        assert_eq!(restore(&ctx, "incoming", time(incoming), &existing, &Default::default()), expected, "{policy} {incoming}");
        assert_eq!(fs::read_to_string(&existing).unwrap(), winner);
    }
}

#[test]
fn identical_files_are_skipped() {
    let f = Fixture::new(ConflictPolicy::Overwrite, false);
    let existing = f.existing("same.txt", "same", time(2023));
    let journal = NullJournal;
    let ctx = f.context(&journal);
    assert_eq!(restore(&ctx, "same", time(2023), &existing, &Default::default()), FileOutcome::SkippedIdentical);
    assert_eq!(report_item(&ctx).files_skipped, 1);
}

#[test]
fn dry_run_changes_nothing() {
    let f = Fixture::new(ConflictPolicy::Overwrite, true);
    let journal = NullJournal;
    let ctx = f.context(&journal);
    let target = paths::join(&f.folder, r"dry\file.txt");
    restore(&ctx, "hello", time(2023), &target, &Default::default());
    assert!(!Path::new(&paths::join(&f.folder, "dry")).exists());
    assert_eq!(report_item(&ctx).files_done, 1);
}

#[test]
fn text_settings_get_the_new_users_paths() {
    let f = Fixture::new(ConflictPolicy::Overwrite, false);
    let journal = NullJournal;
    let ctx = f.context(&journal);
    let mut remap = PathRemapper::new();
    remap.add(r"C:\Users\old", r"C:\Users\new");
    let options = RestoreFileOptions { remap: Some(std::sync::Arc::new(remap.prepared())), remap_text: true, ..Default::default() };
    let target = paths::join(&f.folder, "config.json");
    restore(&ctx, r#"{"downloads":"C:\\Users\\old\\Downloads"}"#, time(2023), &target, &options);
    assert_eq!(fs::read_to_string(&target).unwrap(), r#"{"downloads":"C:\\Users\\new\\Downloads"}"#);
}

#[test]
fn background_writes_finish_before_drain_returns() {
    let f = Fixture::new(ConflictPolicy::KeepBoth, false);
    let journal = NullJournal;
    let ctx = f.context(&journal);
    let options = RestoreFileOptions { background: true, ..Default::default() };
    std::thread::scope(|scope| {
        file_restorer::FileRestorer::start_workers(&ctx, scope);
        for i in 0..40 {
            let target = paths::join(&f.folder, &format!(r"bg\{i}.txt"));
            restore(&ctx, &format!("file {i}"), time(2023), &target, &options);
        }
        ctx.drain_files().unwrap();
        ctx.files.stop_workers();
    });
    for i in 0..40 {
        assert_eq!(fs::read_to_string(paths::join(&f.folder, &format!(r"bg\{i}.txt"))).unwrap(), format!("file {i}"));
    }
    assert_eq!(report_item(&ctx).files_done, 40);
}

#[test]
fn registry_changes_are_undone_exactly() {
    test_support::init();
    let name = format!("test-{}", uuid::Uuid::new_v4().simple());
    let root = RegistryRoot::sandbox(&name, "HKCU").unwrap();
    root.key().create(r"App\Settings").unwrap().set_string("Keep", "old").unwrap();

    let value = |name: &str, kind: i32| RegValueData { name: name.into(), kind, ..Default::default() };
    let export = RegistryExport {
        root: "HKCU".into(),
        path: r"App\Settings".into(),
        keys: vec![
            RegKeyData {
                path: String::new(),
                values: vec![
                    RegValueData { s: Some("new".into()), ..value("Keep", KIND_STRING) },
                    RegValueData { s: Some(r"C:\Users\old\Data".into()), ..value("Folder", KIND_EXPAND_STRING) },
                    RegValueData { n: Some(42), ..value("Count", KIND_DWORD) },
                ],
            },
            RegKeyData { path: "Sub".into(), values: vec![RegValueData { b: Some("AQID".into()), ..value("Flag", KIND_BINARY) }] },
        ],
        ..Default::default()
    };
    let journal = RollbackJournal::create("OLDPC", Vec::new()).unwrap();
    let mut remap = PathRemapper::new();
    remap.add(r"C:\Users\old", r"C:\Users\new");
    let result = root.apply(&export, &journal, false, Some(&remap.prepared()), None);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    let key = root.key().open(r"App\Settings").unwrap();
    assert_eq!(key.get_string("Keep").as_deref(), Some("new"));
    assert_eq!(key.get_string("Folder").as_deref(), Some(r"C:\Users\new\Data"));
    assert_eq!(key.get_dword("Count"), Some(42));
    assert_eq!(root.key().open(r"App\Settings\Sub").unwrap().get_binary("Flag"), Some(vec![1, 2, 3]));
    drop(key);

    let id = journal.id().to_string();
    drop(journal);
    let report = rollback::undo(&id, None, &CancelToken::new()).unwrap();
    assert!(!report.has_failures(), "{:?}", report.items);
    let key = root.key().open(r"App\Settings").unwrap();
    assert_eq!(key.get_string("Keep").as_deref(), Some("old"));
    assert!(!key.has_value("Folder"));
    assert!(!key.has_value("Count"));
    assert!(!key.exists("Sub"));

    // A capture of what's there now round-trips through JSON.
    let captured = registry::capture(root.key(), "HKCU", "App", &Default::default()).unwrap();
    let copy: RegistryExport = json::from_bytes(&json::to_bytes(&captured)).unwrap();
    let settings = copy.keys.iter().find(|k| k.path == "Settings").unwrap();
    assert_eq!(settings.values.iter().find(|v| v.name == "Keep").unwrap().s.as_deref(), Some("old"));

    drop(key);
    drop(root);
    let _ = RegKey::hkcu().delete_tree(&format!(r"Software\FerrySandbox\{name}"));
}

/// Captures a fake old user's profile with the real files migrator and restores it, sandboxed, onto the account
/// running the tests: files must land in that account's own known folders (wherever Windows has them).
#[test]
fn files_land_in_the_new_users_own_folders() {
    test_support::init();
    let old_profile = test_support::new_folder("oldprofile");
    let p = |rel: &str| old_profile.join(rel);
    fs::create_dir_all(p(r"Documents\Taxes")).unwrap();
    fs::create_dir_all(p(r"Documents\Empty folder")).unwrap();
    fs::create_dir_all(p("Desktop")).unwrap();
    fs::create_dir_all(p(".ssh")).unwrap();
    fs::write(p(r"Documents\Taxes\2025.txt"), "refund").unwrap();
    fs::write(p(r"Documents\desktop.ini"), "[.ShellClassInfo]").unwrap();
    fs::write(p(r"Documents\~$lock.docx"), "junk").unwrap();
    fs::write(p(r"Desktop\note.txt"), "hello").unwrap();
    fs::write(p(r".ssh\config"), "Host *").unwrap();
    fs::write(p(".gitconfig"), "[user]").unwrap();

    const OLD_SID: &str = "S-1-5-21-1111111111-2222222222-3333333333-1001";
    let profile_text = old_profile.to_string_lossy().into_owned();
    let mut old_user = UserProfileInfo {
        sid: OLD_SID.into(),
        account_name: r"OLDPC\joe".into(),
        user_name: "joe".into(),
        profile_path: profile_text.clone(),
        ..Default::default()
    };
    for folder in known_folders::ALL {
        old_user.folder_paths.insert(folder.key, paths::join(&profile_text, folder.default_relative_path));
    }

    let machine = MachineInfo { computer_name: "OLDPC".into(), ..Default::default() };
    let scan = ScanContext::new(
        ScanOptions::default(),
        machine.clone(),
        vec![old_user.clone()],
        HiveCache::new(false),
        ExclusionRules::built_in(),
        |_| {},
    );
    UserFilesMigrator.scan(&scan, &CancelToken::new()).unwrap();
    let inventory = Inventory { machine, users: vec![old_user], items: scan.items(), ..Default::default() };
    assert!(inventory.items.iter().any(|i| i.name == "Documents" && i.file_count == 1), "{:#?}", inventory.items);
    assert!(inventory.items.iter().any(|i| i.name == ".ssh"));
    assert!(inventory.items.iter().any(|i| i.name == "Files in the user folder"));

    let engine = MigrationEngine::new(vec![Box::new(UserFilesMigrator)]);
    // Capture into a file so the bytes can be read back.
    let package_path = test_support::new_folder("package").join("test.ferry");
    let mut writer_file = PackageWriter::create(
        Box::new(fs::File::create(&package_path).unwrap()) as Box<dyn std::io::Write + Send>,
        PackageHeader::default(),
        None,
    )
    .unwrap();
    let capture = engine
        .capture(
            &inventory,
            &Selection::all(&inventory),
            &CaptureOptions { use_shadow_copy: false, ..Default::default() },
            &mut writer_file,
            None,
            &CancelToken::new(),
        )
        .unwrap();
    assert!(capture.fatal_error.is_none(), "{:?}", capture.fatal_error);
    drop(writer_file);

    let me = user_profiles::enumerate().into_iter().find(|u| u.sid == elevation::current_user_sid()).unwrap();
    let sandbox = test_support::new_folder("sandbox").to_string_lossy().into_owned();
    let mut reader = PackageReader::open_file(&package_path, None).unwrap();
    let (manifest, _) = reader.read_manifest().unwrap();
    let mut options = RestoreOptions { sandbox_root: Some(sandbox.clone()), create_restore_point: false, ..Default::default() };
    options.user_map.insert(OLD_SID, me.sid.as_str());
    let report =
        engine.restore(&mut reader, &manifest, &Selection::all(&manifest), &options, None, &CancelToken::new()).unwrap();
    assert!(report.fatal_error.is_none(), "{:?}", report.fatal_error);
    assert!(!report.items.iter().any(|i| i.status == ItemStatus::Failed), "{:#?}", report.items);

    let sandboxed = |path: &str| paths::join(&paths::join(&sandbox, &path[..1]), &path[3..]);
    let hive = UserHive::open_user(&me, false).unwrap();
    let my_documents = known_folders::resolve(known_folders::DOCUMENTS, &me.profile_path, Some(&hive.root));
    let my_desktop = known_folders::resolve(known_folders::DESKTOP, &me.profile_path, Some(&hive.root));
    let read = |path: String| fs::read_to_string(sandboxed(&path)).unwrap();

    assert_eq!(read(paths::join(&my_documents, r"Taxes\2025.txt")), "refund");
    assert!(Path::new(&sandboxed(&paths::join(&my_documents, "Empty folder"))).is_dir());
    assert!(!Path::new(&sandboxed(&paths::join(&my_documents, "desktop.ini"))).exists());
    assert!(!Path::new(&sandboxed(&paths::join(&my_documents, "~$lock.docx"))).exists());
    assert_eq!(read(paths::join(&my_desktop, "note.txt")), "hello");
    assert_eq!(read(paths::join(&me.profile_path, r".ssh\config")), "Host *");
    assert_eq!(read(paths::join(&me.profile_path, ".gitconfig")), "[user]");
    assert!(report.undo_id.is_some());
}
