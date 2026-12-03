//! Installed programs. By default each is reinstalled fresh on the new PC with winget (reliable, current version).
//! Optionally, and experimentally, its program folder, registry keys, shortcuts and services are copied as-is,
//! which breaks for apps with drivers, licensing or complex installers.

use std::cmp::Ordering;
use std::collections::{HashSet, VecDeque};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::UI::Shell::{FOLDERID_CommonPrograms, FOLDERID_PublicDesktop};

use super::app_record::{self, AppRecord};
use super::app_registry_finder::{self, ServiceRecord};
use super::{format_arguments, path_combine, special_folder, try_combine_under};
use crate::engine::{CaptureContext, EntryStream, Reporter, RestoreContext, RestoreFileOptions, ScanContext};
use crate::error::{CancelToken, Error, Result, io_message};
use crate::infrastructure::exclusions::ExclusionRules;
use crate::infrastructure::fs_util::{self, ATTR_DIRECTORY, ATTR_HIDDEN, ATTR_REPARSE_POINT, ATTR_SYSTEM};
use crate::infrastructure::known_folders::{self, expand_environment};
use crate::infrastructure::registry::{CaptureFilter, RegKey, RegistryExport, UserHive};
use crate::infrastructure::remap::PathRemapper;
use crate::infrastructure::{format, log, paths, process, shell_link, winget};
use crate::json::{CiMap, ci_eq};
use crate::migrators::Migrator;
use crate::model::item_modes::{COPY, SKIP, WINGET};
use crate::model::{ConflictPolicy, DriveSummary, InventoryItem, MigrationCategory, UserProfileInfo};
use crate::packaging::{EntryKind, entry_after, entry_split_first};
use crate::rollback::ChangeJournal;

const LIST_KEY: &str = "list";

/// Installed programs: reinstalled with winget, copied as-is (experimental), or listed in the report.
pub struct ApplicationsMigrator;

impl Migrator for ApplicationsMigrator {
    fn id(&self) -> &'static str {
        "apps"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::Applications
    }

    fn order(&self) -> i32 {
        20
    }

    fn scan(&self, ctx: &ScanContext, cancel: &CancelToken) -> Result<()> {
        ctx.status("Listing installed programs");
        let hives: Vec<(&UserProfileInfo, Option<Arc<UserHive>>)> =
            ctx.users.iter().map(|u| (u, ctx.user_registry(u))).collect();
        let users: Vec<(&UserProfileInfo, Option<&RegKey>)> =
            hives.iter().map(|(u, hive)| (*u, hive.as_ref().map(|h| &h.root))).collect();
        let mut apps = app_record::read_installed(&users);

        if ctx.options.query_winget {
            if winget::is_available() {
                ctx.status("Asking winget which programs it can reinstall");
                let (listed, export_ids) = std::thread::scope(|scope| {
                    let export = scope.spawn(|| winget::export_ids(cancel));
                    let listed = winget::list_installed(cancel);
                    (listed, export.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
                });
                let (listed, export_ids) = (listed?, export_ids?);
                app_record::match_winget(&mut apps, &listed, &export_ids);
                let store = app_record::store_apps(&listed, &apps, &export_ids);
                apps.extend(store);
            } else {
                ctx.warn(
                    "winget (App Installer) isn't available on this PC, so only well-known programs could be matched for \
                     automatic reinstall.",
                );
            }
        }
        app_record::match_known(&mut apps);

        for app in &apps {
            let owner = if app.root == "HKCU" {
                ctx.users.iter().find(|u| Some(u.sid.as_str()) == app.user_sid.as_deref())
            } else {
                None
            };
            ctx.add(self.app_item(app, owner));
        }

        let mut list = self.new_item(LIST_KEY, "Programs list", "List of installed programs", None);
        list.description = Some(format!(
            "Puts all {} programs from this PC in the migration report, so anything not reinstalled can be found later.",
            apps.len()
        ));
        ctx.add(list);
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], cancel: &CancelToken) -> Result<()> {
        for item in items {
            cancel.check()?;
            if item.id == format!("{}:{LIST_KEY}", self.id()) {
                let all: Vec<AppRecord> = ctx
                    .inventory
                    .items
                    .iter()
                    .filter(|i| i.migrator_id == self.id() && i.prop("app").is_some())
                    .map(AppRecord::from_item)
                    .collect();
                ctx.writer.write_json(&self.entry(&[&format!("{LIST_KEY}.json")]), &item.id, &all, None)?;
                continue;
            }

            let app = AppRecord::from_item(item);
            // (CaptureContext::mode_of needs the item to outlive the context, so ask the selection directly.)
            let mode = ctx.selection.mode_for(item).map(str::to_string);
            let meta: CiMap = [("mode", mode.as_deref().unwrap_or(SKIP))].into_iter().collect();
            ctx.writer.write_json(&self.entry(&[&app.key, "app.json"]), &item.id, &app, Some(meta))?;
            if mode.as_deref() == Some(COPY) {
                self.capture_program(ctx, item, &app, cancel)?;
            }
        }
        Ok(())
    }

    fn restore_entry(
        &self,
        ctx: &RestoreContext,
        item: &InventoryItem,
        entry: &mut EntryStream,
        cancel: &CancelToken,
    ) -> Result<()> {
        self.apply_install_events(ctx);
        if entry.name() == self.entry(&[&format!("{LIST_KEY}.json")]) {
            let all: Vec<AppRecord> = entry.read_json()?;
            ctx.with_state::<RestoreState, _>(self.id(), |s| s.all_apps = Some(all));
            return Ok(());
        }

        let app = AppRecord::from_item(item);
        let Some(rest) = entry_after(entry.name(), &self.entry(&[&app.key])).map(str::to_string) else { return Ok(()) };
        let (part, tail) = entry_split_first(&rest);
        match part {
            "app.json" => {
                let mode = effective_mode(entry.header().get_meta("mode"), item, ctx.selection.mode_for(item), &app);
                ctx.with_state::<RestoreState, _>(self.id(), |s| s.set_app(item, &app, &mode));
                if mode == WINGET {
                    self.queue_install(ctx, item, &app, cancel);
                } else if mode == SKIP || item.available_modes.is_empty() {
                    ctx.results.manual_step(format!("Install {}.", described(&app)));
                }
            }
            "files" => {
                let Some(install) = app.install_location.as_deref() else { return Ok(()) };
                let root = target_install_path(&ctx.target.drives, install);
                let Some(logical) = join_under(ctx, item, entry, &root, tail)? else { return Ok(()) };
                ctx.status(Some(item), Some(&logical));
                if entry.header().kind == EntryKind::Directory {
                    ctx.restore_directory(&entry.header().clone(), &logical)?;
                } else {
                    let options = RestoreFileOptions {
                        policy: Some(ConflictPolicy::Overwrite),
                        background: true,
                        ..Default::default()
                    };
                    ctx.restore_file(entry, item, &logical, &options, cancel)?;
                }
            }
            "reg" => {
                let export: RegistryExport = entry.read_json()?;
                let target = if export.root == "HKCU" {
                    // Per-user settings only go to the person this user was mapped to, never to whoever is signed in.
                    let Some(user) = ctx.target_user(item) else {
                        ctx.results.info(
                            item,
                            "Its per-user settings were skipped: no user on this PC was chosen for their owner.",
                        );
                        return Ok(());
                    };
                    ctx.user_registry(item, user)
                } else {
                    Some(ctx.machine_registry()?)
                };
                let Some(target) = target else { return Ok(()) };
                let remap = install_remap(&ctx.target.drives, &app);
                let result = target.apply(&export, ctx.journal, ctx.dry_run(), Some(&remap), None);
                for error in result.errors.iter().take(5) {
                    ctx.results.warn(item, format!("Registry: {error}"));
                }
            }
            "shortcuts" => {
                let (tag, relative) = entry_split_first(tail);
                let root =
                    special_folder(if tag == "desktop" { &FOLDERID_PublicDesktop } else { &FOLDERID_CommonPrograms });
                let Some(logical) = join_under(ctx, item, entry, &root, relative)? else { return Ok(()) };
                let options = RestoreFileOptions {
                    remap: Some(Arc::new(install_remap(&ctx.target.drives, &app))),
                    policy: Some(ConflictPolicy::Overwrite),
                    ..Default::default()
                };
                ctx.restore_file(entry, item, &logical, &options, cancel)?;
            }
            "services.json" => {
                let services: Vec<ServiceRecord> = entry.read_json()?;
                ctx.with_state::<RestoreState, _>(self.id(), |s| s.set_services(&app.key, services));
            }
            _ => {}
        }
        Ok(())
    }

    fn complete_restore(&self, ctx: &RestoreContext, _items: &[InventoryItem], cancel: &CancelToken) -> Result<()> {
        if let Some(worker) = ctx.with_state::<RestoreState, _>(self.id(), |s| s.installs.take()) {
            worker.finish(ctx)?;
        }
        let (apps, services, all_apps) = ctx.with_state::<RestoreState, _>(self.id(), |s| {
            (s.apps.clone(), std::mem::take(&mut s.services), s.all_apps.take())
        });

        for (key, list) in &services {
            let Some(restored) = apps.iter().find(|a| &a.app.key == key) else { continue };
            for service in list {
                create_service(ctx, &restored.item, &restored.app, service, cancel)?;
            }
        }

        for restored in apps.iter().filter(|a| a.mode == COPY) {
            let install = restored.app.install_location.as_deref().unwrap_or("");
            ctx.results.info(
                &restored.item,
                format!("Program files copied to {}.", target_install_path(&ctx.target.drives, install)),
            );
        }

        // Everything else that was on the old PC goes in the report as a to-do.
        if let Some(all) = all_apps {
            let handled: HashSet<&str> = apps.iter().filter(|a| a.mode != SKIP).map(|a| a.app.key.as_str()).collect();
            let mut not_moved: Vec<&AppRecord> =
                all.iter().filter(|a| !handled.contains(a.key.as_str()) && !a.is_system_component).collect();
            not_moved.sort_by(|a, b| display_order(&a.display_name, &b.display_name));
            for app in not_moved {
                ctx.results.program_not_moved(described(app));
            }
        }
        Ok(())
    }
}

impl ApplicationsMigrator {
    /// The inventory item for one program, with its handling choices and warnings.
    fn app_item(&self, app: &AppRecord, owner: Option<&UserProfileInfo>) -> InventoryItem {
        let group = if app.is_store_app {
            "Microsoft Store apps"
        } else if app.is_system_component {
            "Drivers and system components"
        } else {
            "Programs"
        };
        let user_sid = if app.root == "HKCU" { app.user_sid.as_deref() } else { None };
        let mut item = self.new_item(&app.key, group, &app.display_name, user_sid);
        let installed_for = owner.map(|o| format!("installed for {}", o.user_name));
        item.description = Some(
            [Some(app.summary()), installed_for]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · "),
        );
        app.to_properties(&mut item);
        item.set_prop("copySize", app.estimated_size_bytes.to_string());

        let can_copy = !app.is_store_app && app.install_location.is_some();
        if app.winget_id.is_some() {
            item.available_modes = if can_copy { vec![WINGET.into(), COPY.into()] } else { vec![WINGET.into()] };
            item.default_mode = Some(WINGET.into());
            item.selected_by_default = !app.is_system_component;
        } else if can_copy {
            item.available_modes = vec![COPY.into()];
            item.default_mode = Some(COPY.into());
            item.selected_by_default = false;
            item.warnings.push(
                "Not available from winget. Reinstall it yourself on the new PC, or tick it to copy its program files \
                 (experimental)."
                    .into(),
            );
        } else {
            item.selected_by_default = false;
            item.warnings.push("Can't be moved automatically. Reinstall it yourself on the new PC.".into());
        }
        if app.is_system_component {
            item.warnings.push(
                "Drivers and system components usually come from Windows Update or the PC maker on the new PC.".into(),
            );
        }
        item
    }

    // ─────────────────────────── Copy mode (experimental) ───────────────────────────

    fn capture_program(
        &self,
        ctx: &mut CaptureContext,
        item: &InventoryItem,
        app: &AppRecord,
        cancel: &CancelToken,
    ) -> Result<()> {
        let Some(install) = app.install_location.as_deref().filter(|l| Path::new(l).is_dir()) else {
            ctx.results.error(
                item,
                "Its program folder couldn't be found, so it can't be copied. Reinstall it on the new PC.",
            );
            return Ok(());
        };

        ctx.status(Some(item), Some("Copying program files"));
        let rules = ExclusionRules::new::<&str>(&[], true);
        ctx.capture_folder(item, Path::new(install), &self.entry(&[&app.key, "files"]), Some(&rules), cancel)?;

        // Registry: the uninstall entry, vendor keys, App Paths, file associations and COM classes pointing into the
        // folder.
        let mut exports = 0;
        let hklm = RegKey::hklm();
        let user_hive = if app.root == "HKCU" { ctx.user_registry(item) } else { None };
        let user_root = user_hive.as_ref().map(|h| &h.root);
        let base = if app.root == "HKCU" { user_root } else { Some(&hklm) };
        if let (Some(base), Some(path)) = (base, app.uninstall_key_path.as_deref()) {
            let name = self.entry(&[&app.key, "reg", &format!("{exports}.json")]);
            if ctx.capture_registry(item, base, &app.root, path, &name, &CaptureFilter::default())? {
                exports += 1;
            }
        }
        for (root, path) in app_registry_finder::find(app, install, user_root) {
            cancel.check()?;
            let source = if root == "HKCU" { user_root } else { Some(&hklm) };
            let Some(source) = source else { continue };
            let name = self.entry(&[&app.key, "reg", &format!("{exports}.json")]);
            if ctx.capture_registry(item, source, &root, &path, &name, &CaptureFilter::default())? {
                exports += 1;
            }
        }

        // Start menu and desktop shortcuts into the program folder.
        let common_programs = special_folder(&FOLDERID_CommonPrograms);
        let public_desktop = special_folder(&FOLDERID_PublicDesktop);
        for (root, tag) in [(common_programs, "startmenu"), (public_desktop, "desktop")] {
            for link in find_shortcuts_into(&root, install) {
                let relative = paths::relative_to(&link, &root).unwrap_or_else(|| paths::file_name(&link).to_string());
                let meta = match fs_util::file_info(Path::new(&link)) {
                    Ok(info) => info.meta(),
                    Err(e) => {
                        ctx.results.file_failed(item, &link, &io_message(&e));
                        continue;
                    }
                };
                let name = self.entry(&[&app.key, "shortcuts", tag, &relative]);
                ctx.capture_file(item, Path::new(&link), &name, meta, None, cancel)?;
            }
        }

        let (services, drivers) = app_registry_finder::find_services(install);
        if !services.is_empty() {
            ctx.writer.write_json(&self.entry(&[&app.key, "services.json"]), &item.id, &services, None)?;
        }
        if drivers > 0 {
            ctx.results.warn(
                item,
                format!(
                    "It includes {}, which can't be copied. Reinstall it if it doesn't work.",
                    format::count(drivers as i64, "driver")
                ),
            );
        }
        ctx.results.warn(item, "Copied as-is (experimental). If it doesn't start on the new PC, reinstall it.");
        Ok(())
    }

    // ─────────────────────────────────── Restore ───────────────────────────────────

    fn queue_install(&self, ctx: &RestoreContext, item: &InventoryItem, app: &AppRecord, cancel: &CancelToken) {
        ctx.with_state::<RestoreState, _>(self.id(), |s| {
            // Installs run alongside the file copy instead of after it; they are mostly waiting on downloads.
            s.installs.get_or_insert_with(|| InstallWorker::start(ctx, cancel)).queue(item.clone(), app.clone());
        });
    }

    /// Records what the install thread has reported so far.
    fn apply_install_events(&self, ctx: &RestoreContext) {
        let events: Vec<InstallEvent> = ctx
            .with_state::<RestoreState, _>(self.id(), |s| s.installs.as_ref().map(|w| w.events.try_iter().collect()))
            .unwrap_or_default();
        for event in events {
            event.apply(ctx);
        }
    }
}

/// How an app is handled here. The new PC may switch a copied app to a fresh install, but can't copy files that
/// weren't sent.
fn effective_mode(captured: Option<&str>, item: &InventoryItem, chosen: Option<&str>, app: &AppRecord) -> String {
    let captured = captured.or(item.default_mode.as_deref()).unwrap_or(SKIP);
    let chosen = chosen.unwrap_or(captured);
    let mut mode = if chosen == COPY && captured != COPY { captured } else { chosen };
    if mode == WINGET && app.winget_id.is_none() && !item.available_modes.iter().any(|m| m == WINGET) {
        mode = captured;
    }
    mode.to_string()
}

/// "Name (version 1.2, Publisher)", or just the name.
fn described(app: &AppRecord) -> String {
    let summary = app.summary();
    if summary.is_empty() { app.display_name.clone() } else { format!("{} ({summary})", app.display_name) }
}

/// Close to .NET's culture-aware default string order (which 1.0 sorted the report by): case is compared last, and
/// then lower case comes first.
fn display_order(a: &str, b: &str) -> Ordering {
    a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a))
}

/// The same program folder, moved to the system drive if the old drive letter doesn't exist here.
fn target_install_path(drives: &[DriveSummary], install_location: &str) -> String {
    let root = paths::path_root(install_location);
    if let Some(root) = &root {
        if drives.iter().any(|d| ci_eq(&d.name, root)) {
            return install_location.to_string();
        }
    }
    let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let system_root = paths::path_root(&system).unwrap_or_else(|| r"C:\".into());
    let rest = root.as_ref().map_or(install_location, |r| &install_location[r.len()..]);
    path_combine(&system_root, rest)
}

fn install_remap(drives: &[DriveSummary], app: &AppRecord) -> PathRemapper {
    let mut remap = PathRemapper::new();
    if let Some(location) = &app.install_location {
        remap.add(location, &target_install_path(drives, location));
    }
    remap.prepared()
}

// TODO(shared): Migrator::join_under.
/// The destination for one package entry. None when `relative` would leave `root`: the entry is counted as a failed
/// file and its content is discarded, and the rest of the restore continues.
fn join_under(
    ctx: &RestoreContext,
    item: &InventoryItem,
    entry: &mut EntryStream,
    root: &str,
    relative: &str,
) -> Result<Option<String>> {
    if let Some(path) = try_combine_under(root, relative) {
        return Ok(Some(path));
    }
    let shown = if relative.is_empty() { entry.name().to_string() } else { relative.to_string() };
    ctx.results.file_failed(item, &shown, "it points outside the destination folder, so it was not restored.");
    entry.skip()?;
    Ok(None)
}

/// Shortcuts under `root` whose target is in `install_dir`.
fn find_shortcuts_into(root: &str, install_dir: &str) -> Vec<String> {
    if root.is_empty() || !Path::new(root).is_dir() {
        return Vec::new();
    }
    let mut links = find_links(Path::new(root));
    links.retain(|link| {
        shell_link::read(Path::new(link))
            .is_some_and(|info| known_folders::is_under(&expand_environment(&info.target), install_dir))
    });
    links
}

/// Every *.lnk below `root`, the way .NET's recursive file enumeration lists them: folder by folder (breadth
/// first), skipping hidden and system entries, links to other folders and folders that can't be read.
fn find_links(root: &Path) -> Vec<String> {
    let mut links = Vec::new();
    let mut pending: VecDeque<PathBuf> = VecDeque::from([root.to_path_buf()]);
    while let Some(dir) = pending.pop_front() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let attributes = meta.file_attributes();
            if attributes & (ATTR_HIDDEN | ATTR_SYSTEM) != 0 {
                continue;
            }
            if attributes & ATTR_DIRECTORY != 0 {
                if attributes & ATTR_REPARSE_POINT == 0 {
                    pending.push_back(entry.path());
                }
            } else if paths::ends_with_ci(&entry.file_name().to_string_lossy(), ".lnk") {
                links.push(entry.path().to_string_lossy().into_owned());
            }
        }
    }
    links
}

fn create_service(
    ctx: &RestoreContext,
    item: &InventoryItem,
    app: &AppRecord,
    service: &ServiceRecord,
    cancel: &CancelToken,
) -> Result<()> {
    if RegKey::hklm().exists(&format!(r"SYSTEM\CurrentControlSet\Services\{}", service.name)) {
        return Ok(());
    }
    let bin_path = install_remap(&ctx.target.drives, app).remap(&service.image_path);
    let start = match service.start {
        2 => "auto",
        4 => "disabled",
        _ => "demand",
    };
    let kind = if service.service_type == 0x20 { "share" } else { "own" };
    // sc.exe reads discrete argv: "option=" and the value are separate arguments, with the space after '='. The name
    // and display name are passed that way, so a quote in either one stays inside its own argument.
    let file = process::system32("sc.exe").to_string_lossy().into_owned();
    let create =
        format_arguments(&service_create_arguments(&service.name, &service.display_name, &bin_path, start, kind));
    let undo = format_arguments(&service_delete_arguments(&service.name));
    let description = format!("Service {}", service.display_name);
    let result =
        ctx.run(item, &description, &file, &create, Some(&file), Some(&undo), cancel, Some(Duration::from_secs(300)))?;
    if result.succeeded() {
        ctx.results.info(item, format!("Created the Windows service \"{}\".", service.display_name));
    } else {
        ctx.results.warn(
            item,
            format!("Could not create the service \"{}\": {}", service.display_name, result.combined_output().trim()),
        );
    }
    Ok(())
}

/// argv for `sc create`. The service name and display name are each one argument.
fn service_create_arguments<'a>(
    name: &'a str,
    display_name: &'a str,
    bin_path: &'a str,
    start: &'a str,
    kind: &'a str,
) -> [&'a str; 10] {
    ["create", name, "binPath=", bin_path, "start=", start, "type=", kind, "DisplayName=", display_name]
}

/// argv for `sc delete`. Undo stores this list encoded by [`format_arguments`].
fn service_delete_arguments(name: &str) -> [&str; 2] {
    ["delete", name]
}

// ─────────────────────────────────── Restore state ───────────────────────────────────

#[derive(Clone)]
struct RestoredApp {
    item: InventoryItem,
    app: AppRecord,
    mode: String,
}

#[derive(Default)]
struct RestoreState {
    all_apps: Option<Vec<AppRecord>>,
    /// By app key, in the order they arrived.
    apps: Vec<RestoredApp>,
    services: Vec<(String, Vec<ServiceRecord>)>,
    installs: Option<InstallWorker>,
}

impl RestoreState {
    fn set_app(&mut self, item: &InventoryItem, app: &AppRecord, mode: &str) {
        let restored = RestoredApp { item: item.clone(), app: app.clone(), mode: mode.to_string() };
        match self.apps.iter_mut().find(|a| a.app.key == app.key) {
            Some(existing) => *existing = restored,
            None => self.apps.push(restored),
        }
    }

    fn set_services(&mut self, key: &str, services: Vec<ServiceRecord>) {
        match self.services.iter_mut().find(|(k, _)| k == key) {
            Some((_, existing)) => *existing = services,
            None => self.services.push((key.to_string(), services)),
        }
    }
}

/// What the install thread reports. Results are applied on the restore's own thread.
enum InstallEvent {
    Info(InventoryItem, String),
    Failed(InventoryItem, String),
    ManualStep(String),
}

impl InstallEvent {
    fn apply(self, ctx: &RestoreContext) {
        match self {
            InstallEvent::Info(item, text) => ctx.results.info(&item, text),
            InstallEvent::Failed(item, text) => ctx.results.mark_failed(&item, text),
            InstallEvent::ManualStep(text) => ctx.results.manual_step(text),
        }
    }
}

/// The winget install queue and the thread working through it while the rest of the package is restored.
struct InstallWorker {
    queue: Option<Sender<(InventoryItem, AppRecord)>>,
    events: Receiver<InstallEvent>,
    thread: Option<JoinHandle<Result<()>>>,
}

impl InstallWorker {
    fn start(ctx: &RestoreContext, cancel: &CancelToken) -> Self {
        let (queue, jobs) = mpsc::channel();
        let (events_tx, events) = mpsc::channel();
        // SAFETY: the journal is borrowed by the restore context for the context's whole life (the engine creates and
        // drops the context while the journal is alive), and this worker is kept in the context's state, whose drop
        // joins the thread (see `Drop` below). So the thread never touches the journal after the context is gone.
        let journal: &'static dyn ChangeJournal =
            unsafe { std::mem::transmute::<&dyn ChangeJournal, &'static dyn ChangeJournal>(ctx.journal) };
        let installer = Installer {
            jobs,
            events: events_tx,
            journal,
            reporter: ctx.reporter.clone(),
            cancel: cancel.clone(),
            simulate: ctx.simulate_commands(),
        };
        let thread = std::thread::Builder::new()
            .name("ferry-installs".into())
            .spawn(move || installer.run())
            .expect("could not start a thread for program installs");
        Self { queue: Some(queue), events, thread: Some(thread) }
    }

    fn queue(&self, item: InventoryItem, app: AppRecord) {
        if let Some(queue) = &self.queue {
            let _ = queue.send((item, app));
        }
    }

    /// Waits for every queued install, recording results as they come in.
    fn finish(mut self, ctx: &RestoreContext) -> Result<()> {
        self.queue.take();
        for event in self.events.iter() {
            event.apply(ctx);
        }
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(outcome)) => outcome,
            Some(Err(panic)) => std::panic::resume_unwind(panic),
            None => Ok(()),
        }
    }
}

impl Drop for InstallWorker {
    fn drop(&mut self) {
        // Without finish() this is a restore that stopped early (cancelled): the thread stops at its next
        // cancellation check. Wait for it, so it never outlives the journal it writes to.
        self.queue.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Runs on the install thread.
struct Installer {
    jobs: Receiver<(InventoryItem, AppRecord)>,
    events: Sender<InstallEvent>,
    journal: &'static dyn ChangeJournal,
    reporter: Arc<Reporter>,
    cancel: CancelToken,
    simulate: bool,
}

impl Installer {
    fn info(&self, item: &InventoryItem, text: impl Into<String>) {
        let _ = self.events.send(InstallEvent::Info(item.clone(), text.into()));
    }

    fn failed(&self, item: &InventoryItem, text: impl Into<String>) {
        let _ = self.events.send(InstallEvent::Failed(item.clone(), text.into()));
    }

    fn manual_step(&self, text: impl Into<String>) {
        let _ = self.events.send(InstallEvent::ManualStep(text.into()));
    }

    /// The next queued install; None once the restore has queued them all.
    fn next(&self) -> Result<Option<(InventoryItem, AppRecord)>> {
        loop {
            self.cancel.check()?;
            match self.jobs.recv_timeout(Duration::from_millis(250)) {
                Ok(job) => return Ok(Some(job)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
            }
        }
    }

    fn run(self) -> Result<()> {
        if !winget::is_available() && !self.simulate {
            while let Some((item, app)) = self.next()? {
                self.failed(&item, "winget (App Installer) isn't available on this PC.");
                self.manual_step(format!("Install {}.", app.display_name));
            }
            self.manual_step(
                "Install \"App Installer\" from the Microsoft Store to get winget, then run the migration again to \
                 reinstall your programs automatically.",
            );
            return Ok(());
        }

        // Package ids compare without regard to case.
        let mut installed_ids: HashSet<String> = HashSet::new();
        if !self.simulate {
            match winget::list_installed(&self.cancel) {
                Ok(listed) => installed_ids.extend(listed.into_iter().map(|p| p.id.to_lowercase())),
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(e) => log::warn(format!("Could not list programs on this PC: {e}")),
            }
        }

        let mut handled_ids: HashSet<String> = HashSet::new();
        while let Some((item, app)) = self.next()? {
            let id = match &app.winget_id {
                Some(id) => id.clone(),
                None => {
                    // The old PC had no winget; look the name up here.
                    let found =
                        if self.simulate { None } else { winget::find_by_name(&app.display_name, &self.cancel)? };
                    let Some(found) = found else {
                        self.failed(&item, "No matching winget package was found.");
                        self.manual_step(format!("Install {}.", app.display_name));
                        continue;
                    };
                    found.id
                }
            };
            if !handled_ids.insert(id.to_lowercase()) {
                self.info(&item, "Installed together with another program from the list.");
                continue;
            }
            if installed_ids.contains(&id.to_lowercase()) {
                self.info(&item, "Already installed on this PC.");
                continue;
            }

            self.reporter.status(Some(&item.name), Some(&format!("Installing {} with winget", app.display_name)));
            if self.simulate {
                log::info(format!("Would install {id} with winget"));
                self.info(&item, format!("Would be installed with winget ({id})."));
                continue;
            }
            let result = winget::install(&id, app.winget_source.as_deref(), &self.cancel)?;
            if !result.succeeded {
                self.failed(&item, format!("winget couldn't install it: {}", result.message));
                self.manual_step(format!("Install {} (winget id {id}).", app.display_name));
            } else if result.already_installed {
                self.info(&item, "Already installed on this PC.");
            } else {
                self.info(&item, format!("Installed with winget ({id})."));
                if let Some(exe) = winget::executable_path() {
                    self.journal.command_run(
                        &format!("Install {}", app.display_name),
                        &exe.to_string_lossy(),
                        &winget::uninstall_arguments(&id),
                    );
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use super::super::tests::parse_windows_arguments;
    use super::*;
    use crate::engine::RestoreContext;
    use crate::infrastructure::registry::HiveCache;
    use crate::model::{Inventory, MachineInfo, MigrationReport, RestoreOptions, Selection};
    use crate::packaging::{PackageHeader, PackageReader, PackageWriter};
    use crate::rollback::NullJournal;

    #[test]
    fn service_create_keeps_the_space_sc_requires_after_equals() {
        let args =
            service_create_arguments("FerrySvc", "Ferry Service", r"C:\Program Files\Ferry\svc.exe", "auto", "own");
        assert_eq!(
            args,
            [
                "create",
                "FerrySvc",
                "binPath=",
                r"C:\Program Files\Ferry\svc.exe",
                "start=",
                "auto",
                "type=",
                "own",
                "DisplayName=",
                "Ferry Service"
            ]
        );
        assert_eq!(
            format_arguments(&args),
            r#"create FerrySvc binPath= "C:\Program Files\Ferry\svc.exe" start= auto type= own DisplayName= "Ferry Service""#
        );
    }

    #[test]
    fn normal_service_commands_parse_like_the_previous_quoting() {
        for (name, display_name, bin_path, start, kind) in [
            ("FerrySvc", "Ferry", r"C:\App\svc.exe", "demand", "own"),
            ("FerrySvc", "Ferry Service", r"C:\Program Files\Ferry\svc.exe", "auto", "share"),
            ("My-Service", "Widget \"Pro\"", r"C:\App\svc.exe", "auto", "own"),
            ("-dash", "-Monitor", r"C:\App\svc.exe", "demand", "own"),
        ] {
            let formatted = format_arguments(&service_create_arguments(name, display_name, bin_path, start, kind));
            let previous = format!(
                "create \"{name}\" binPath= \"{bin_path}\" start= {start} type= {kind} DisplayName= \"{}\"",
                display_name.replace('"', "\\\"")
            );
            assert_eq!(parse_windows_arguments(&formatted), parse_windows_arguments(&previous));
            assert_eq!(
                parse_windows_arguments(&format_arguments(&service_delete_arguments(name))),
                parse_windows_arguments(&format!("delete \"{name}\""))
            );
        }
    }

    #[test]
    fn quoted_service_name_does_not_become_another_sc_option() {
        let name = "ok\" binPath= C:\\Windows\\System32\\cmd.exe";
        let display_name = "Display\" start= auto";
        let args = service_create_arguments(name, display_name, r"C:\App\svc.exe", "demand", "own");
        assert_eq!(parse_windows_arguments(&format_arguments(&args)), args);

        let delete = service_delete_arguments(name);
        assert_eq!(parse_windows_arguments(&format_arguments(&delete)), delete);
        assert!(parse_windows_arguments(&format!("delete \"{name}\"")).len() > 2);
    }

    #[test]
    fn service_delete_undo_is_the_argument_list_form() {
        for (name, expected) in [
            ("Spooler", "delete Spooler"),
            ("Print Spooler", "delete \"Print Spooler\""),
            ("foo\"bar", "delete \"foo\\\"bar\""),
            ("line\nbreak", "delete \"line\nbreak\""),
            ("-dash", "delete -dash"),
            ("", "delete \"\""),
        ] {
            let argv = service_delete_arguments(name);
            let command = format_arguments(&argv);
            assert_eq!(command, expected);
            assert_eq!(parse_windows_arguments(&command), argv);
        }
    }

    fn app(key: &str, name: &str) -> AppRecord {
        AppRecord { key: key.into(), display_name: name.into(), ..AppRecord::default() }
    }

    #[test]
    fn items_offer_winget_copy_or_nothing() {
        let migrator = ApplicationsMigrator;
        let both = AppRecord {
            winget_id: Some("Vendor.App".into()),
            install_location: Some(r"C:\Program Files\App".into()),
            version: Some("1.2".into()),
            publisher: Some("Vendor".into()),
            estimated_size_bytes: 4096,
            ..app("k1", "App")
        };
        let item = migrator.app_item(&both, None);
        assert_eq!(item.id, "apps:k1");
        assert_eq!(item.group, "Programs");
        assert_eq!(item.description.as_deref(), Some("version 1.2, Vendor"));
        assert_eq!(item.available_modes, [WINGET, COPY]);
        assert_eq!(item.default_mode.as_deref(), Some(WINGET));
        assert!(item.selected_by_default && item.warnings.is_empty());
        assert_eq!(item.prop("copySize"), Some("4096"));
        assert_eq!(AppRecord::from_item(&item), both);

        let copy_only = AppRecord { install_location: Some(r"C:\Tools\X".into()), ..app("k2", "X") };
        let item = migrator.app_item(&copy_only, None);
        assert_eq!(item.available_modes, [COPY]);
        assert_eq!(item.default_mode.as_deref(), Some(COPY));
        assert!(!item.selected_by_default);
        assert!(item.warnings[0].starts_with("Not available from winget."));

        let user = UserProfileInfo { sid: "S-1-5-21-1".into(), user_name: "alex".into(), ..Default::default() };
        let driver = AppRecord {
            is_system_component: true,
            root: "HKCU".into(),
            user_sid: Some(user.sid.clone()),
            ..app("k3", "Realtek Audio Driver")
        };
        let item = migrator.app_item(&driver, Some(&user));
        assert_eq!(item.group, "Drivers and system components");
        assert_eq!(item.user_sid.as_deref(), Some("S-1-5-21-1"));
        assert_eq!(item.description.as_deref(), Some("installed for alex"));
        assert!(item.available_modes.is_empty() && item.default_mode.is_none() && !item.selected_by_default);
        assert_eq!(item.warnings.len(), 2);

        let store = AppRecord {
            is_store_app: true,
            winget_id: Some("9NKSQGP7F2NH".into()),
            install_location: Some(r"C:\X".into()),
            ..app("k4", "WhatsApp")
        };
        let item = migrator.app_item(&store, None);
        assert_eq!(item.group, "Microsoft Store apps");
        assert_eq!(item.available_modes, [WINGET]);
    }

    #[test]
    fn a_copied_app_can_become_an_install_but_not_the_other_way() {
        let with_id = AppRecord { winget_id: Some("Vendor.App".into()), ..app("k", "App") };
        let item = InventoryItem {
            available_modes: vec![WINGET.into(), COPY.into()],
            default_mode: Some(WINGET.into()),
            ..Default::default()
        };
        assert_eq!(effective_mode(Some(COPY), &item, Some(WINGET), &with_id), WINGET);
        assert_eq!(effective_mode(Some(WINGET), &item, Some(COPY), &with_id), WINGET);
        assert_eq!(effective_mode(Some(COPY), &item, None, &with_id), COPY);
        assert_eq!(effective_mode(None, &item, None, &with_id), WINGET);
        assert_eq!(effective_mode(Some(SKIP), &item, Some(SKIP), &with_id), SKIP);

        let copy_only = InventoryItem { available_modes: vec![COPY.into()], ..Default::default() };
        let no_id = app("k", "Tool");
        assert_eq!(effective_mode(Some(COPY), &copy_only, Some(WINGET), &no_id), COPY);
        assert_eq!(effective_mode(None, &InventoryItem::default(), None, &no_id), SKIP);
    }

    #[test]
    fn program_folders_move_to_the_system_drive_when_their_drive_is_missing() {
        let drives = [
            DriveSummary { name: r"C:\".into(), ..Default::default() },
            DriveSummary { name: r"D:\".into(), ..Default::default() },
        ];
        let system = paths::path_root(&std::env::var("SystemRoot").unwrap()).unwrap();
        assert_eq!(target_install_path(&drives, r"D:\Apps\Tool"), r"D:\Apps\Tool");
        assert_eq!(target_install_path(&drives, r"d:\Apps\Tool"), r"d:\Apps\Tool");
        assert_eq!(target_install_path(&drives, r"E:\Apps\Tool"), path_combine(&system, r"Apps\Tool"));
        assert_eq!(
            install_remap(&drives, &AppRecord { install_location: Some(r"E:\Apps\Tool".into()), ..app("k", "T") })
                .remap(r#""E:\Apps\Tool\tool.exe" --service"#),
            format!(r#""{}\tool.exe" --service"#, path_combine(&system, r"Apps\Tool"))
        );
    }

    #[test]
    fn report_order_ignores_case_first() {
        let mut names = vec!["beta", "Alpha", "alpha", "Charlie"];
        names.sort_by(|a, b| display_order(a, b));
        assert_eq!(names, ["alpha", "Alpha", "beta", "Charlie"]);
    }

    /// A sandboxed restore only simulates installs, so this exercises the install thread without running winget.
    #[test]
    fn sandboxed_restore_queues_installs_and_lists_what_did_not_move() {
        let migrator = ApplicationsMigrator;
        let winget_app =
            AppRecord { winget_id: Some("Vendor.App".into()), version: Some("2.0".into()), ..app("aaa", "App") };
        let unknown = app("bbb", "Old Tool");
        let skipped = AppRecord { winget_id: Some("Other.Thing".into()), ..app("ccc", "Thing") };
        let driver = AppRecord { is_system_component: true, ..app("ddd", "Some Driver") };
        let all = vec![winget_app.clone(), unknown.clone(), skipped.clone(), driver.clone()];

        let mut items: Vec<InventoryItem> = all.iter().map(|a| migrator.app_item(a, None)).collect();
        items.push(migrator.new_item(LIST_KEY, "Programs list", "List of installed programs", None));
        let inventory = Inventory { items: items.clone(), ..Default::default() };
        let mut selection = Selection::all(&inventory);
        selection.modes.insert("apps:ccc".into(), SKIP.into());

        let header = PackageHeader { source_computer: "OLDPC".into(), ..PackageHeader::default() };
        let mut writer = PackageWriter::create(Vec::new(), header, None).unwrap();
        writer.write_json("apps/list.json", "apps:list", &all, None).unwrap();
        for (record, mode) in [(&winget_app, WINGET), (&unknown, SKIP), (&skipped, WINGET)] {
            let meta: CiMap = [("mode", mode)].into_iter().collect();
            writer
                .write_json(
                    &format!("apps/{}/app.json", record.key),
                    &format!("apps:{}", record.key),
                    record,
                    Some(meta),
                )
                .unwrap();
        }
        writer.complete(false).unwrap();
        let package = writer.into_inner().unwrap();

        let sandbox = crate::packaging::tests::temp_dir("apps-restore");
        let options = RestoreOptions {
            sandbox_root: Some(sandbox.to_string_lossy().into_owned()),
            create_restore_point: false,
            ..Default::default()
        };
        let journal = NullJournal;
        let ctx = RestoreContext::new(
            &inventory,
            &selection,
            &options,
            MachineInfo::default(),
            Vec::new(),
            HiveCache::new(false),
            &journal,
            None,
        );
        let cancel = CancelToken::default();
        let input: Box<dyn Read + Send> = Box::new(Cursor::new(package));
        let mut reader = PackageReader::open(input, |_| None).unwrap();
        while let Some(entry) = reader.next_entry().unwrap() {
            let item = items.iter().find(|i| i.id == entry.item_id()).unwrap().clone();
            let mut stream = EntryStream::new(entry, &mut reader);
            migrator.restore_entry(&ctx, &item, &mut stream, &cancel).unwrap();
        }
        migrator.complete_restore(&ctx, &items, &cancel).unwrap();

        let mut report = MigrationReport::default();
        ctx.results.fill_report(&mut report, items.iter());
        let messages = |id: &str| -> Vec<String> {
            report
                .items
                .iter()
                .find(|r| r.item_id == id)
                .map(|r| r.messages.iter().map(|m| m.text.clone()).collect())
                .unwrap_or_default()
        };
        assert_eq!(messages("apps:aaa"), ["Would be installed with winget (Vendor.App)."]);
        assert_eq!(report.manual_steps, ["Install Old Tool.", "Install Thing."]);
        assert_eq!(report.programs_not_moved, ["Old Tool", "Thing"]);
        drop(ctx);
        let _ = std::fs::remove_dir_all(sandbox);
    }
}
