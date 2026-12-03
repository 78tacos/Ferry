//! Restore, conflict handling and undo, ported from Ferry 1.0's RestoreAndUndoTests and UserFilesRoundTripTests.

use std::fs;
use std::io::Cursor;
use std::path::Path;

use super::*;
use crate::error::CancelToken;
use crate::infrastructure::exclusions::ExclusionRules;
use crate::infrastructure::registry::{
    HiveCache, KIND_BINARY, KIND_DWORD, KIND_EXPAND_STRING, KIND_STRING, RegKey, RegKeyData, RegValueData,
    RegistryExport, RegistryRoot, UserHive,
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
            inventory: Inventory {
                machine: MachineInfo { computer_name: "OLDPC".into(), ..Default::default() },
                ..Default::default()
            },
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

fn restore(
    ctx: &RestoreContext,
    content: &str,
    modified: Timestamp,
    target: &str,
    options: &RestoreFileOptions,
) -> FileOutcome {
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
        assert_eq!(
            restore(&ctx, "incoming", time(incoming), &existing, &Default::default()),
            expected,
            "{policy} {incoming}"
        );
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
    let options = RestoreFileOptions {
        remap: Some(std::sync::Arc::new(remap.prepared())),
        remap_text: true,
        ..Default::default()
    };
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
            RegKeyData {
                path: "Sub".into(),
                values: vec![RegValueData { b: Some("AQID".into()), ..value("Flag", KIND_BINARY) }],
            },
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

const OLD_SID: &str = "S-1-5-21-1111111111-2222222222-3333333333-1001";

/// The result of capturing a fake old user's profile and restoring it, sandboxed, onto the account running the
/// tests.
struct RoundTrip {
    inventory: Inventory,
    report: crate::model::MigrationReport,
    sandbox: String,
    me: UserProfileInfo,
    hive: UserHive,
}

impl RoundTrip {
    /// Where a path on the new PC ended up inside the sandbox.
    fn sandboxed(&self, path: &str) -> String {
        paths::join(&paths::join(&self.sandbox, &path[..1]), &path[3..])
    }

    /// The test account's own known folder, plus `relative`, inside the sandbox.
    fn in_folder(&self, folder: known_folders::KnownFolder, relative: &str) -> String {
        let root = known_folders::resolve(folder, &self.me.profile_path, Some(&self.hive.root));
        self.sandboxed(&paths::join(&root, relative))
    }

    fn read(&self, folder: known_folders::KnownFolder, relative: &str) -> String {
        let path = self.in_folder(folder, relative);
        fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    fn exists(&self, folder: known_folders::KnownFolder, relative: &str) -> bool {
        Path::new(&self.in_folder(folder, relative)).exists()
    }
}

/// Scans a fake old user whose profile is `old_profile` with `migrators`, captures everything into a package file
/// and restores it, sandboxed, onto the account running the tests.
fn round_trip(old_profile: &Path, migrators: impl Fn() -> Vec<Box<dyn Migrator>>) -> RoundTrip {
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
    for migrator in migrators() {
        migrator.scan(&scan, &CancelToken::new()).unwrap();
    }
    let inventory = Inventory { machine, users: vec![old_user], items: scan.items(), ..Default::default() };

    let engine = MigrationEngine::new(migrators());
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
    let mut options =
        RestoreOptions { sandbox_root: Some(sandbox.clone()), create_restore_point: false, ..Default::default() };
    options.user_map.insert(OLD_SID, me.sid.as_str());
    let report = engine
        .restore(&mut reader, &manifest, &Selection::all(&manifest), &options, None, &CancelToken::new())
        .unwrap();
    assert!(report.fatal_error.is_none(), "{:?}", report.fatal_error);
    assert!(!report.items.iter().any(|i| i.status == ItemStatus::Failed), "{:#?}", report.items);
    let hive = UserHive::open_user(&me, false).unwrap();
    RoundTrip { inventory, report, sandbox, me, hive }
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

    let rt = round_trip(&old_profile, || vec![Box::new(UserFilesMigrator)]);
    let items = &rt.inventory.items;
    assert!(items.iter().any(|i| i.name == "Documents" && i.file_count == 1), "{items:#?}");
    assert!(items.iter().any(|i| i.name == ".ssh"));
    assert!(items.iter().any(|i| i.name == "Files in the user folder"));

    use known_folders::{DESKTOP, DOCUMENTS};
    assert_eq!(rt.read(DOCUMENTS, r"Taxes\2025.txt"), "refund");
    assert!(Path::new(&rt.in_folder(DOCUMENTS, "Empty folder")).is_dir());
    assert!(!rt.exists(DOCUMENTS, "desktop.ini"));
    assert!(!rt.exists(DOCUMENTS, "~$lock.docx"));
    assert_eq!(rt.read(DESKTOP, "note.txt"), "hello");
    let in_profile = |rel: &str| fs::read_to_string(rt.sandboxed(&paths::join(&rt.me.profile_path, rel))).unwrap();
    assert_eq!(in_profile(r".ssh\config"), "Host *");
    assert_eq!(in_profile(".gitconfig"), "[user]");
    assert!(rt.report.undo_id.is_some());
}

/// Browser profiles, Office files and app settings from a fake old user: secrets and caches stay behind, the
/// browsers' profile lists are rebuilt for the new PC, and paths in settings files point at the new profile.
#[test]
fn browsers_office_and_app_settings_round_trip() {
    use crate::migrators::{appdata::AppSettingsMigrator, browsers::BrowsersMigrator, office::OfficeMigrator};
    use known_folders::{LOCAL_APP_DATA as LOCAL, ROAMING_APP_DATA as ROAMING};

    test_support::init();
    let old_profile = test_support::new_folder("oldprofile");
    let old_text = old_profile.to_string_lossy().into_owned();
    let put = |rel: &str, content: &str| {
        let path = old_profile.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    };
    let chrome = r"AppData\Local\Google\Chrome\User Data";
    put(
        &format!(r"{chrome}\Local State"),
        r#"{"os_crypt":{"encrypted_key":"secret"},"browser":{"enabled_labs_experiments":[]},
            "profile":{"info_cache":{"Default":{"name":"Personal"},"Profile 3":{"name":"Work","user_name":"w@example.com"}}}}"#,
    );
    put(&format!(r"{chrome}\Default\Bookmarks"), "{}");
    put(&format!(r"{chrome}\Default\Login Data"), "passwords");
    put(&format!(r"{chrome}\Default\Cache\Cache_Data\f_000001"), "cache");
    put(&format!(r"{chrome}\Profile 3\Bookmarks"), r#"{"work":true}"#);
    let firefox = r"AppData\Roaming\Mozilla\Firefox";
    put(
        &format!(r"{firefox}\profiles.ini"),
        "[Install308046B0AF4A39CB]\r\nDefault=Profiles/abcd.default-release\r\nLocked=1\r\n\r\n\
         [Profile0]\r\nName=default-release\r\nIsRelative=1\r\nPath=Profiles/abcd.default-release\r\nDefault=1\r\n\r\n\
         [General]\r\nStartWithLastProfile=1\r\nVersion=2\r\n",
    );
    put(&format!(r"{firefox}\Profiles\abcd.default-release\prefs.js"), "user_pref(\"a\", 1);");
    put(&format!(r"{firefox}\Profiles\abcd.default-release\cache2\entries\x"), "cache");
    put(r"AppData\Roaming\Microsoft\Signatures\Work.htm", "<p>Regards</p>");
    put(r"AppData\Local\Microsoft\Outlook\Archive.pst", "pst");
    put(r"AppData\Local\Microsoft\Outlook\~$Archive.pst", "lock");
    put(
        r"AppData\Roaming\SomeEditor\settings.json",
        &format!(r#"{{"lastFolder":"{}\\Documents"}}"#, old_text.replace('\\', "\\\\")),
    );
    put(r"AppData\Roaming\SomeEditor\logs\today.log", "log");
    put(r"AppData\Local\SomeTool\state.dat", "local");

    let rt = round_trip(&old_profile, || {
        vec![Box::new(BrowsersMigrator), Box::new(OfficeMigrator), Box::new(AppSettingsMigrator)]
    });

    // Scan: names, and what is ticked.
    let item = |name: &str| {
        rt.inventory
            .items
            .iter()
            .find(|i| i.name == name)
            .unwrap_or_else(|| panic!("{name}: {:#?}", rt.inventory.items))
    };
    assert_eq!(item("Google Chrome — Work (w@example.com)").prop("profile"), Some("Profile 3"));
    assert_eq!(item("Google Chrome — Personal").file_count, 1);
    assert_eq!(item("Firefox — default-release").file_count, 1);
    assert!(item("Outlook data files (.pst)").description.as_deref().unwrap().contains("Archive.pst"));
    assert_eq!(item("Outlook data files (.pst)").file_count, 1);
    assert!(item("SomeEditor (app data)").selected_by_default);
    assert_eq!(item("SomeEditor (app data)").file_count, 1);
    assert!(!item("SomeTool (local app data)").selected_by_default);

    // Chrome: profiles in place, secrets and caches left behind, profile list rebuilt without the old key.
    assert_eq!(rt.read(LOCAL, r"Google\Chrome\User Data\Default\Bookmarks"), "{}");
    assert_eq!(rt.read(LOCAL, r"Google\Chrome\User Data\Profile 3\Bookmarks"), r#"{"work":true}"#);
    assert!(!rt.exists(LOCAL, r"Google\Chrome\User Data\Default\Login Data"));
    assert!(!rt.exists(LOCAL, r"Google\Chrome\User Data\Default\Cache"));
    let local_state: serde_json::Value =
        serde_json::from_str(&rt.read(LOCAL, r"Google\Chrome\User Data\Local State")).unwrap();
    assert!(local_state.get("os_crypt").is_none(), "{local_state}");
    assert!(local_state.get("browser").is_some());
    let cache = local_state.pointer("/profile/info_cache").and_then(|c| c.as_object()).unwrap();
    assert_eq!(cache.keys().collect::<Vec<_>>(), ["Default", "Profile 3"]);
    assert_eq!(cache["Profile 3"]["name"], "Work");

    // Firefox: profile in place, registered as the default, and the install pinned to it.
    assert_eq!(rt.read(ROAMING, r"Mozilla\Firefox\Profiles\abcd.default-release\prefs.js"), "user_pref(\"a\", 1);");
    assert!(!rt.exists(ROAMING, r"Mozilla\Firefox\Profiles\abcd.default-release\cache2"));
    let ini = crate::infrastructure::ini::IniFile::parse(&rt.read(ROAMING, r"Mozilla\Firefox\profiles.ini"));
    assert_eq!(ini.get("Profile0", "Path"), Some("Profiles/abcd.default-release"));
    assert_eq!(ini.get("Profile0", "Default"), Some("1"));
    assert_eq!(ini.get("Install308046B0AF4A39CB", "Default"), Some("Profiles/abcd.default-release"));

    // Office: signatures, and the data file with a manual step to open it.
    assert_eq!(rt.read(ROAMING, r"Microsoft\Signatures\Work.htm"), "<p>Regards</p>");
    assert_eq!(rt.read(LOCAL, r"Microsoft\Outlook\Archive.pst"), "pst");
    assert!(!rt.exists(LOCAL, r"Microsoft\Outlook\~$Archive.pst"));
    assert!(rt.report.manual_steps.iter().any(|s| s.contains("Archive.pst")), "{:#?}", rt.report.manual_steps);

    // App settings: paths point at the new profile; logs stay behind.
    let settings = rt.read(ROAMING, r"SomeEditor\settings.json");
    assert!(settings.contains(&rt.me.profile_path.replace('\\', "\\\\")), "{settings}");
    assert!(!rt.exists(ROAMING, r"SomeEditor\logs"));
    assert_eq!(rt.read(LOCAL, r"SomeTool\state.dat"), "local");
}

/// A crafted entry name walking out of the folder the migrator chose is refused and counted as a failed file;
/// the rest of the item still restores. Ported from Ferry 1.0's PackagePathTests.
#[test]
fn dot_dot_entry_is_not_written_outside_the_destination() {
    use crate::migrators::folders::{FoldersMigrator, key_for};

    let mut fixture = Fixture::new(ConflictPolicy::Overwrite, false);
    let parent = fixture.folder.clone();
    let destination = paths::join(&parent, "dest");
    fs::create_dir_all(&destination).unwrap();
    // The migrator chose this absolute folder (as it would D:\Projects). Only the entry's tail is from the package.
    const SOURCE: &str = r"D:\Projects";
    fixture.options.folder_map.insert(SOURCE, destination.as_str());
    let key = key_for(SOURCE);
    let mut item = InventoryItem {
        id: format!("folders:{key}"),
        migrator_id: "folders".into(),
        name: "Projects".into(),
        ..Default::default()
    };
    item.set_prop("path", SOURCE);

    let meta = FileMeta { attributes: 0x80, created: time(2020), modified: time(2020), length: 5 };
    let mut writer = PackageWriter::create(Vec::new(), PackageHeader::default(), None).unwrap();
    writer.write_file(&format!("folders/{key}/readme.txt"), &item.id, &mut &b"hello"[..], meta, None).unwrap();
    // The shape the walker writes: a backslash-separated relative path, here walking out of the folder.
    writer.write_file(&format!("folders/{key}/..\\escaped.txt"), &item.id, &mut &b"pwned"[..], meta, None).unwrap();
    writer.complete(false).unwrap();
    let bytes = writer.into_inner().unwrap();
    let mut reader =
        PackageReader::open(Box::new(Cursor::new(bytes)) as Box<dyn std::io::Read + Send>, |_| None).unwrap();

    let ctx = fixture.context(&NullJournal);
    let migrator = FoldersMigrator::default();
    for _ in 0..2 {
        let entry = reader.next_entry().unwrap().unwrap();
        let mut stream = EntryStream::new(entry, &mut reader);
        migrator.restore_entry(&ctx, &item, &mut stream, &CancelToken::new()).unwrap();
    }
    ctx.drain_files().unwrap();

    assert_eq!(fs::read_to_string(paths::join(&destination, "readme.txt")).unwrap(), "hello");
    assert!(!Path::new(&paths::join(&parent, "escaped.txt")).exists());
    let mut report = crate::model::MigrationReport::default();
    ctx.results.fill_report(&mut report, [&item]);
    assert_eq!(report.items[0].files_done, 1);
    assert_eq!(report.items[0].files_failed, 1);
    for file in walkdir_files(Path::new(&parent)) {
        assert_ne!(fs::read_to_string(&file).unwrap_or_default(), "pwned", "{}", file.display());
    }
}

fn walkdir_files(root: &Path) -> Vec<std::path::PathBuf> {
    crate::infrastructure::walker::Walker::new(root, None, None)
        .filter(|e| !e.is_directory)
        .map(|e| e.full_path)
        .collect()
}

#[test]
fn same_size_and_timestamp_with_different_bytes_is_overwritten() {
    // Length and a timestamp within two seconds used to count as the same file, so Overwrite kept the old bytes.
    let f = Fixture::new(ConflictPolicy::Overwrite, false);
    let existing = f.existing("collision.txt", "aaaa", time(2023));
    assert!(modified_of(&existing).seconds_since(time(2023)).abs() <= 2.0);
    let journal = NullJournal;
    let ctx = f.context(&journal);

    assert_eq!(restore(&ctx, "bbbb", time(2023), &existing, &Default::default()), FileOutcome::Replaced);
    assert_eq!(fs::read_to_string(&existing).unwrap(), "bbbb");
    let result = report_item(&ctx);
    assert_eq!(result.files_skipped, 0);
    assert_eq!(result.files_done, 1);
}

#[test]
fn keep_both_does_not_treat_a_lookalike_copy_as_done() {
    // "(from OLDPC)" with the same size and time but other bytes is not this file: save another copy.
    let f = Fixture::new(ConflictPolicy::KeepBoth, false);
    let existing = f.existing("notes.txt", "mine", time(2026));
    f.existing("notes (from OLDPC).txt", "xxxx", time(2023));
    let journal = NullJournal;
    let ctx = f.context(&journal);

    assert_eq!(restore(&ctx, "ours", time(2023), &existing, &Default::default()), FileOutcome::KeptBoth);
    assert_eq!(fs::read_to_string(paths::join(&f.folder, "notes (from OLDPC 2).txt")).unwrap(), "ours");
}

#[test]
fn a_failed_create_does_not_let_undo_delete_a_file_planted_later() {
    // The create is journaled before the write. A directory already at the path fails that write, and a file
    // placed there afterwards is not one the migration kept.
    let f = Fixture::new(ConflictPolicy::KeepBoth, false);
    let journal = RollbackJournal::create("OLDPC", vec!["tester".into()]).unwrap();
    let target = paths::join(&f.folder, "created-then-removed.txt");
    fs::create_dir_all(&target).unwrap();
    {
        let ctx = f.context(&journal);
        assert_eq!(restore(&ctx, "migrated", time(2023), &target, &Default::default()), FileOutcome::Failed);
        assert_eq!(report_item(&ctx).files_failed, 1);
    }
    let _ = fs::remove_dir(&target);
    let _ = fs::remove_file(&target);
    fs::write(&target, "planted after the failed restore").unwrap();

    journal.complete(UndoStatus::Completed);
    let id = journal.id().to_string();
    drop(journal);
    let report = rollback::undo(&id, None, &CancelToken::new()).unwrap();
    assert!(!report.has_failures());
    assert_eq!(fs::read_to_string(&target).unwrap(), "planted after the failed restore");
}

#[test]
fn cross_volume_file_replace_copies_the_original_and_undo_restores_it() {
    let f = Fixture::new(ConflictPolicy::Overwrite, false);
    let existing = f.existing("xvol-settings.ini", "original", time(2026));
    let journal = RollbackJournal::create("OLDPC", Vec::new()).unwrap();
    journal.use_cross_volume_copy(Some(Box::new(|source: &Path, destination: &Path| {
        assert_eq!(fs::read_to_string(source).unwrap(), "original");
        assert!(!destination.exists());
        Ok(())
    })));
    {
        let ctx = f.context(&journal);
        assert_eq!(restore(&ctx, "migrated", time(2023), &existing, &Default::default()), FileOutcome::Replaced);
    }
    assert_eq!(fs::read_to_string(&existing).unwrap(), "migrated");
    let backups: Vec<_> =
        fs::read_dir(journal.directory().join("backup")).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(backups.len(), 1);
    assert_eq!(fs::read_to_string(&backups[0]).unwrap(), "original");

    let id = journal.id().to_string();
    drop(journal);
    let report = rollback::undo(&id, None, &CancelToken::new()).unwrap();
    assert!(!report.has_failures());
    assert_eq!(fs::read_to_string(&existing).unwrap(), "original");
    assert!(!backups[0].exists());
}

#[test]
fn large_entries_are_hash_checked_through_a_temp_copy_that_is_cleaned_up() {
    let f = Fixture::new(ConflictPolicy::Overwrite, false);
    let size = REPLAY_IN_MEMORY_LIMIT as usize + 1;
    let mut incoming = vec![0u8; size];
    incoming[size - 1] = 1;
    let target = paths::join(&f.folder, "big.bin");
    let replays = || {
        fs::read_dir(crate::infrastructure::app_paths::temp())
            .map(|d| {
                d.filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().starts_with("replay-")).count()
            })
            .unwrap_or(0)
    };
    let journal = NullJournal;
    let ctx = f.context(&journal);
    let restore_bytes = |bytes: &[u8]| {
        let meta = FileMeta { attributes: 0x80, created: time(2023), modified: time(2023), length: bytes.len() as i64 };
        let mut writer = PackageWriter::create(Vec::new(), PackageHeader::default(), None).unwrap();
        writer.write_file("test/big.bin", "test:1", &mut &bytes[..], meta, None).unwrap();
        writer.complete(false).unwrap();
        let package = writer.into_inner().unwrap();
        let mut reader =
            PackageReader::open(Box::new(Cursor::new(package)) as Box<dyn std::io::Read + Send>, |_| None).unwrap();
        let entry = reader.next_entry().unwrap().unwrap();
        let mut stream = EntryStream::new(entry, &mut reader);
        ctx.restore_file(&mut stream, &item(), &target, &Default::default(), &CancelToken::new()).unwrap()
    };

    // Same size and time, last byte differs: the spilled copy is what gets written.
    fs::write(&target, vec![0u8; size]).unwrap();
    crate::infrastructure::fs_util::set_times(Path::new(&target), None, Some(time(2023))).unwrap();
    assert_eq!(restore_bytes(&incoming), FileOutcome::Replaced);
    assert!(fs::read(&target).unwrap() == incoming);
    // Now identical: skipped, and the copy kept for the compare is dropped.
    assert_eq!(restore_bytes(&incoming), FileOutcome::SkippedIdentical);
    assert_eq!(replays(), 0);
}

/// A sandboxed restore context that maps the fake old user onto the account running the tests.
struct Sandboxed {
    inventory: Inventory,
    selection: Selection,
    options: RestoreOptions,
    me: UserProfileInfo,
}

impl Sandboxed {
    fn new(computer_name: &str) -> Self {
        test_support::init();
        let me = user_profiles::enumerate().into_iter().find(|u| u.sid == elevation::current_user_sid()).unwrap();
        let sandbox = test_support::new_folder("sandbox").to_string_lossy().into_owned();
        let mut options = RestoreOptions { sandbox_root: Some(sandbox), ..Default::default() };
        options.user_map.insert(OLD_SID, me.sid.as_str());
        Sandboxed {
            inventory: Inventory {
                machine: MachineInfo { computer_name: computer_name.into(), ..Default::default() },
                ..Default::default()
            },
            selection: Selection::default(),
            options,
            me,
        }
    }

    fn context<'a>(&'a self, journal: &'a dyn ChangeJournal) -> RestoreContext<'a> {
        RestoreContext::new(
            &self.inventory,
            &self.selection,
            &self.options,
            MachineInfo::default(),
            vec![self.me.clone()],
            HiveCache::new(true),
            journal,
            None,
        )
    }

    /// The sandbox registry restores for this account write to.
    fn registry(&self) -> RegistryRoot {
        RegistryRoot::sandbox(&format!("USER_{}", self.me.sid), "HKCU").unwrap()
    }
}

fn user_item(migrator_id: &str, id: &str) -> InventoryItem {
    InventoryItem {
        id: id.into(),
        migrator_id: migrator_id.into(),
        name: id.into(),
        user_sid: Some(OLD_SID.into()),
        ..Default::default()
    }
}

/// Restores one hand-made entry (as a crafted package would carry it) through `migrator`.
fn restore_crafted(
    ctx: &RestoreContext,
    migrator: &dyn Migrator,
    item: &InventoryItem,
    name: &str,
    content: &[u8],
    meta: Option<crate::json::CiMap>,
) -> crate::Result<()> {
    let file_meta =
        FileMeta { attributes: 0x80, created: time(2023), modified: time(2023), length: content.len() as i64 };
    let mut writer = PackageWriter::create(Vec::new(), PackageHeader::default(), None).unwrap();
    writer.write_file(name, &item.id, &mut &content[..], file_meta, meta).unwrap();
    writer.complete(false).unwrap();
    let bytes = writer.into_inner().unwrap();
    let mut reader =
        PackageReader::open(Box::new(Cursor::new(bytes)) as Box<dyn std::io::Read + Send>, |_| None).unwrap();
    let entry = reader.next_entry().unwrap().unwrap();
    let mut stream = EntryStream::new(entry, &mut reader);
    migrator.restore_entry(ctx, item, &mut stream, &CancelToken::new())
}

fn string_value(name: &str, text: &str) -> RegValueData {
    RegValueData { name: name.into(), kind: KIND_STRING, s: Some(text.into()), ..Default::default() }
}

#[test]
fn personalization_registry_stays_in_its_own_key_and_values() {
    use crate::migrators::windows::PersonalizationMigrator;

    let s = Sandboxed::new("OLDPC");
    let ctx = s.context(&NullJournal);
    let mut item = user_item("personalization", &format!("personalization:{OLD_SID}:wallpaper"));
    item.set_prop("group", "wallpaper");
    let elsewhere = format!(r"Software\FerryTest-{}", uuid::Uuid::new_v4().simple());
    let marker = format!("wallpaper-{}", uuid::Uuid::new_v4().simple());
    // Index 0 of the wallpaper group is Control Panel\Desktop with three named values. This export claims a
    // different key, a value the group never captures, and a subkey.
    let export = RegistryExport {
        root: "HKCU".into(),
        path: elsewhere.clone(),
        keys: vec![
            RegKeyData {
                path: String::new(),
                values: vec![string_value("WallPaper", &marker), string_value("SCRNSAVE.EXE", "evil.scr")],
            },
            RegKeyData { path: "Sub".into(), values: vec![string_value("x", "y")] },
        ],
        truncated: false,
        value_count: 3,
    };
    let migrator = PersonalizationMigrator;
    let name = migrator.entry(&[OLD_SID, "wallpaper", "reg", "0.json"]);
    restore_crafted(&ctx, &migrator, &item, &name, &json::to_bytes(&export), None).unwrap();

    let root = s.registry();
    let desktop = root.key().open_opt(r"Control Panel\Desktop").unwrap();
    assert_eq!(desktop.get_string("WallPaper").as_deref(), Some(marker.as_str()));
    assert_ne!(desktop.get_string("SCRNSAVE.EXE").as_deref(), Some("evil.scr"));
    assert!(desktop.open_opt("Sub").is_none());
    assert!(root.key().open_opt(&elsewhere).is_none());

    // An index the group doesn't have is not applied anywhere.
    let name = migrator.entry(&[OLD_SID, "wallpaper", "reg", "9.json"]);
    assert!(restore_crafted(&ctx, &migrator, &item, &name, &json::to_bytes(&export), None).is_err());
    let _ = desktop.delete_value("WallPaper");
}

#[test]
fn mapped_drives_go_under_their_own_network_key() {
    use crate::migrators::windows::MappedDrivesMigrator;

    let s = Sandboxed::new("OLDPC");
    let ctx = s.context(&NullJournal);
    let migrator = MappedDrivesMigrator;
    let elsewhere = format!(r"Software\FerryTest-{}", uuid::Uuid::new_v4().simple());
    let export = RegistryExport {
        root: "HKCU".into(),
        path: elsewhere.clone(),
        keys: vec![RegKeyData { path: String::new(), values: vec![string_value("RemotePath", r"\\nas\share")] }],
        truncated: false,
        value_count: 1,
    };

    let mut item = user_item("drives", &format!("drives:{OLD_SID}:q"));
    item.set_prop("letter", "q");
    item.set_prop("remote", r"\\nas\share");
    let name = migrator.entry(&[OLD_SID, "q.json"]);
    let root = s.registry();
    let _ = root.key().delete_tree(r"Network\q");
    restore_crafted(&ctx, &migrator, &item, &name, &json::to_bytes(&export), None).unwrap();
    let mapped = root.key().open_opt(r"Network\q").unwrap();
    assert_eq!(mapped.get_string("RemotePath").as_deref(), Some(r"\\nas\share"));
    assert!(root.key().open_opt(&elsewhere).is_none());
    let _ = root.key().delete_tree(r"Network\q");

    let mut bad = user_item("drives", &format!("drives:{OLD_SID}:bad"));
    bad.set_prop("letter", r"q\..\Run");
    assert!(restore_crafted(&ctx, &migrator, &bad, &name, &json::to_bytes(&export), None).is_err());
}

#[test]
fn a_wifi_profile_must_be_the_network_it_claims_to_be() {
    use crate::migrators::windows::WifiMigrator;

    let s = Sandboxed::new("OLDPC");
    let ctx = s.context(&NullJournal);
    let migrator = WifiMigrator;
    let item =
        InventoryItem { id: "wifi:Home".into(), migrator_id: "wifi".into(), name: "Home".into(), ..Default::default() };
    let mut meta = crate::json::CiMap::new();
    meta.insert("name", "Home");
    let xml = "<WLANProfile><name>Corp</name></WLANProfile>";
    restore_crafted(&ctx, &migrator, &item, &migrator.entry(&["Home.xml"]), xml.as_bytes(), Some(meta)).unwrap();
    assert_eq!(report_item_for(&ctx, &item).status, ItemStatus::Failed);
}

#[test]
fn the_old_pcs_name_cannot_steer_files_out_of_their_folder() {
    let mut f = Fixture::new(ConflictPolicy::KeepBoth, false);
    f.inventory.machine.computer_name = r"..\..\evil".into();
    let existing = f.existing("report.docx", "mine", time(2026));
    let journal = NullJournal;
    let ctx = f.context(&journal);
    assert_eq!(ctx.source_computer(), ".._.._evil");
    assert_eq!(restore(&ctx, "theirs", time(2023), &existing, &Default::default()), FileOutcome::KeptBoth);
    assert_eq!(fs::read_to_string(paths::join(&f.folder, "report (from .._.._evil).docx")).unwrap(), "theirs");
}

fn report_item_for(ctx: &RestoreContext, item: &InventoryItem) -> crate::model::ItemResult {
    let mut report = crate::model::MigrationReport::default();
    ctx.results.fill_report(&mut report, [item]);
    report.items.remove(0)
}
