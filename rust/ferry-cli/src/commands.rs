//! The commands: scan, capture, restore, send, receive, undo, info and plan.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use ferry_core::engine::{
    MigrationEngine, MigrationPlan, PreflightIssue, ProgressSink, effective_size, for_capture, for_restore,
};
use ferry_core::infrastructure::{elevation, format, system_info, system_time, user_profiles};
use ferry_core::model::{
    ConflictPolicy, Inventory, InventoryItem, ItemStatus, MessageLevel, MigrationProgress, MigrationReport,
    OperationKind, RestoreOptions, ScanOptions, Selection, UserProfileInfo, item_modes,
};
use ferry_core::packaging::{FILE_EXTENSION, PackageHeader, PackageReader, PackageWriter, split};
use ferry_core::transport::{
    NetworkReceiver, ReceiverOptions, SenderSession, SenderStage, TRANSFER_PORT, pairing_code,
};
use ferry_core::{CancelToken, Error, json, migrators, reporting, rollback};

use crate::args::CliArgs;
use crate::console::{self, ui};
use crate::{CommandResult, EXIT_CANCELLED, EXIT_ITEMS_FAILED, EXIT_OK, EXIT_STOPPED, Failure, usage};

fn engine() -> MigrationEngine {
    MigrationEngine::new(migrators::create_all())
}

fn progress() -> ProgressSink {
    Arc::new(|p: &MigrationProgress| ui().report(p))
}

fn absolute(path: &str) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path))
}

fn stopped(text: impl Into<String>) -> Failure {
    Failure::Core(Error::msg(text.into()))
}

// ─────────────────────────────── scan ───────────────────────────────

pub fn scan(args: &CliArgs, cancel: &CancelToken) -> CommandResult {
    let plan = load_plan(args)?;
    let mut options = plan.to_scan_options();
    options.query_winget = !args.has("no-winget");
    let inventory = engine().scan(&options, Some(progress()), cancel)?;
    ui().end_status();
    let selection = plan.build_selection(&inventory, false)?;
    print_inventory(&inventory, &selection, args.has("all") || args.has("details"), args.has("details"));
    if let Some(path) = args.value("json") {
        json::write_file(Path::new(path), &inventory)?;
        ui().line(format!("Inventory written to {path}"));
    }
    Ok(EXIT_OK)
}

// ────────────────────────────── capture ─────────────────────────────

pub fn capture(args: &CliArgs, cancel: &CancelToken) -> CommandResult {
    let mut output = absolute(args.require("out", "file.ferry")?);
    if !output.to_string_lossy().to_lowercase().ends_with(FILE_EXTENSION) {
        output.as_mut_os_string().push(FILE_EXTENSION);
    }
    let password = resolve_password(args, true)?;
    let plan = load_plan(args)?;
    warn_if_not_admin();

    let engine = engine();
    let mut scan = plan.to_scan_options();
    scan.query_winget = !args.has("no-winget");
    let inventory = engine.scan(&scan, Some(progress()), cancel)?;
    ui().end_status();
    let selection = plan.build_selection(&inventory, false)?;
    let mut options = plan.to_capture_options();
    if args.has("no-shadow") {
        options.use_shadow_copy = false;
    }

    print_selection_summary(&inventory, &selection);
    let output_text = output.to_string_lossy().into_owned();
    for issue in for_capture(&inventory, &selection, Some(&output_text), password.is_some()) {
        if issue.blocking {
            return Err(stopped(issue.text));
        }
        ui().warn(issue.text);
    }

    let part_size = match args.get("split") {
        None | Some("auto") => split::auto_part_size(&output),
        Some(none) if none.eq_ignore_ascii_case("none") || none.eq_ignore_ascii_case("off") => None,
        Some(size) => {
            Some(format::parse_size(size).ok_or_else(|| usage("--split takes auto, none or a size such as 4GB."))?)
        }
    };
    if let Some(folder) = output.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut report = {
        let stream = split::open_write(&output, part_size)?;
        let header = PackageHeader {
            source_computer: inventory.machine.computer_name.clone(),
            app_version: system_info::app_version().into(),
            split_part_size: part_size,
            ..PackageHeader::default()
        };
        let mut writer = PackageWriter::create(stream, header, password.as_deref())?;
        engine.capture(&inventory, &selection, &options, &mut writer, Some(progress()), cancel)?
    };
    report.package_path = Some(output_text);
    if report.cancelled || report.fatal_error.is_some() {
        for part in split::existing_parts(&output) {
            let _ = std::fs::remove_file(part);
        }
        ui().warn("The incomplete migration file was deleted.");
    }
    Ok(finish(&report, output.parent(), None))
}

// ────────────────────────────── restore ─────────────────────────────

pub fn restore(args: &CliArgs, cancel: &CancelToken) -> CommandResult {
    let input = absolute(args.require("in", "file.ferry")?);
    if !input.is_file() {
        return Err(usage(format!("{} does not exist.", input.display())));
    }
    let mut password = resolve_password(args, false)?;
    let plan = load_plan(args)?;
    warn_if_not_admin();

    let (header, inventory) = read_manifest(&input, &mut password)?;
    ui().line(format!(
        "Migration file from {}, saved {}{}",
        header.source_computer,
        system_time::format_local(header.created_utc),
        if header.encryption.is_some() { " (encrypted)" } else { "" }
    ));

    let target_users = user_profiles::enumerate();
    let selection = plan.build_selection(&inventory, true)?;
    let options = build_restore_options(args, &plan, &inventory, &target_users)?;
    print_selection_summary(&inventory, &selection);
    print_user_map(&inventory, &options, &target_users);
    if !check_preflight(for_restore(&inventory, &selection, &options, &target_users)) {
        return Ok(EXIT_STOPPED);
    }

    let mut reader = PackageReader::open_file(&input, password.as_deref())?;
    reader.read_manifest()?;
    let mut report = engine().restore(&mut reader, &inventory, &selection, &options, Some(progress()), cancel)?;
    report.package_path = Some(input.to_string_lossy().into_owned());
    Ok(finish(&report, None, None))
}

/// The package's header and inventory, asking for the password when the file has one and none was given.
fn read_manifest(input: &Path, password: &mut Option<String>) -> Result<(PackageHeader, Inventory), Failure> {
    match PackageReader::read_manifest_file(input, password.as_deref()) {
        Ok((header, inventory, _)) => Ok((header, inventory)),
        Err(Error::PasswordRequired) if password.is_none() && std::io::IsTerminal::is_terminal(&std::io::stdin()) => {
            *password = Some(console::read_password("Password for the migration file: "));
            let (header, inventory, _) = PackageReader::read_manifest_file(input, password.as_deref())?;
            Ok((header, inventory))
        }
        Err(e) => Err(e.into()),
    }
}

// ─────────────────────────────── send ───────────────────────────────

pub fn send(args: &CliArgs, cancel: &CancelToken) -> CommandResult {
    let mut target = args.require("to", "new PC name or address")?.to_string();
    let mut port = TRANSFER_PORT;
    if let Some(colon) = target.rfind(':').filter(|&c| c > 0)
        && let Ok(p) = target[colon + 1..].parse::<u16>()
    {
        port = p;
        target.truncate(colon);
    }
    let code = match args.value("code").filter(|c| !c.is_empty()) {
        Some(code) => code.to_string(),
        None => console::read_password("Pairing code shown on the new PC: "),
    };
    let plan = load_plan(args)?;
    warn_if_not_admin();

    ui().line(format!("Connecting to {target}…"));
    let session = SenderSession::connect(&target, port, &code, cancel)?;
    let machine = session.target_machine();
    ui().good(format!("Connected to {} ({}).", machine.computer_name, machine.os_summary()));
    session.on_stage_changed(|stage| {
        let text = match stage {
            SenderStage::Scanning => "Scanning this PC…",
            SenderStage::WaitingForChoices => "Waiting for choices on the new PC…",
            SenderStage::Sending => "Sending…",
            SenderStage::WaitingForNewPc => {
                "Sent. Waiting for the new PC to finish (installing programs can take a while)…"
            }
            SenderStage::Done => return,
        };
        ui().line(text);
    });
    let mut scan = plan.to_scan_options();
    scan.query_winget = !args.has("no-winget");
    let (capture, restore) = session.run(&engine(), &scan, Some(progress()), cancel)?;
    if let Some(restore) = restore {
        match reporting::save(&restore, None) {
            Ok(path) => ui().line(format!("The new PC's report: {}", path.display())),
            Err(e) => ui().warn(format!("Could not save the new PC's report: {e}")),
        }
        return Ok(finish(&capture, None, Some(&restore)));
    }
    Ok(finish(&capture, None, None))
}

// ────────────────────────────── receive ─────────────────────────────

pub fn receive(args: &CliArgs, cancel: &CancelToken) -> CommandResult {
    let plan = load_plan(args)?;
    warn_if_not_admin();
    let fixed_code = args.value("code").filter(|c| !c.is_empty()).map(str::to_string);
    if let Some(code) = &fixed_code
        && !pairing_code::looks_valid(code)
    {
        return Err(usage(format!(
            "--code needs at least {} letters or digits (or leave it out to get a random one-time code).",
            pairing_code::LENGTH
        )));
    }
    let waiting = with_timeout(cancel, args.value("timeout").and_then(|m| m.parse::<f64>().ok()));
    let bind_address = match args.value("listen") {
        Some(text) => {
            text.parse::<IpAddr>().map_err(|_| usage(format!("--listen takes an IP address, not {text}.")))?
        }
        None => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    };
    let port = args.value("port").and_then(|p| p.parse::<u16>().ok()).unwrap_or(TRANSFER_PORT);

    let receiver = NetworkReceiver::start(&ReceiverOptions {
        fixed_code,
        port,
        user_label: user_profiles::interactive_account_name(),
        bind_address,
    })?;
    let name = system_time::computer_name();
    ui().line("Waiting for the old PC. On the old PC run:");
    ui().line(format!("    ferry-cli send --to {name} --code {}", receiver.code()));
    ui().line(format!(
        "(or use the Ferry app). This PC: {name} · {} · port {}",
        receiver.addresses().join(", "),
        receiver.port()
    ));
    receiver.on_code_changed(|code| ui().warn(format!("Someone tried a wrong code. The new pairing code is {code}")));

    let session = receiver.wait_for_sender(&waiting)?;
    ui().good(format!("Connected to {}. Waiting for it to scan…", session.source_machine().computer_name));
    let on_status = |status: &str| {
        ui().report(&MigrationProgress {
            phase: "Old PC".into(),
            current_detail: Some(status.to_string()),
            ..Default::default()
        })
    };
    let inventory = session.receive_inventory(Some(&on_status), cancel)?;
    ui().end_status();

    let target_users = user_profiles::enumerate();
    let selection = plan.build_selection(&inventory, false)?;
    let options = build_restore_options(args, &plan, &inventory, &target_users)?;
    print_selection_summary(&inventory, &selection);
    print_user_map(&inventory, &options, &target_users);
    if !check_preflight(for_restore(&inventory, &selection, &options, &target_users)) {
        session.cancel();
        return Ok(EXIT_STOPPED);
    }
    let capture = plan.to_capture_options();
    let report = session.restore(&engine(), &selection, &capture, &options, Some(progress()), cancel)?;
    Ok(finish(&report, None, None))
}

/// A token cancelled with `cancel`, or after `minutes`.
fn with_timeout(cancel: &CancelToken, minutes: Option<f64>) -> CancelToken {
    let Some(minutes) = minutes.filter(|m| m.is_finite() && *m >= 0.0) else { return cancel.clone() };
    let limited = CancelToken::new();
    let deadline = Instant::now() + Duration::from_secs_f64((minutes * 60.0).min(1e9));
    let (outer, inner) = (cancel.clone(), limited.clone());
    thread::spawn(move || {
        while !outer.is_cancelled() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
        }
        inner.cancel();
    });
    limited
}

// ─────────────────────────────── undo ───────────────────────────────

pub fn undo(args: &CliArgs, cancel: &CancelToken) -> CommandResult {
    if args.has("list") || (args.positionals.is_empty() && !args.has("discard")) {
        let all = rollback::list();
        if all.is_empty() {
            ui().line("There are no migrations to undo on this PC.");
            return Ok(EXIT_OK);
        }
        ui().line(format!("{:<22} {:<18} {:<16} {:>8}  Status", "Id", "When", "From", "Changes"));
        for info in all {
            ui().line(format!(
                "{:<22} {:<18} {:<16} {:>8}  {}",
                info.id,
                system_time::format_local(info.created_utc),
                info.source_computer,
                format::thousands(info.change_count as i64),
                info.status.as_str()
            ));
        }
        return Ok(EXIT_OK);
    }
    if args.has("discard") {
        let id =
            args.value("discard").ok_or_else(|| usage("--discard takes an undo id. Run \"ferry-cli undo --list\"."))?;
        rollback::discard(id)?;
        ui().good(format!("Discarded the undo data for {id}."));
        return Ok(EXIT_OK);
    }

    let id = &args.positionals[0];
    let found = rollback::find(id)
        .ok_or_else(|| usage(format!("No undo data with id {id}. Run \"ferry-cli undo --list\".")))?;
    if !args.has("yes") {
        ui().line(format!(
            "This reverses {} changes made by the migration from {} on {}.",
            format::thousands(found.change_count as i64),
            found.source_computer,
            system_time::format_local(found.created_utc)
        ));
        ui().line("Files it added are deleted (including any edits made to them since). Replaced files and settings are put back.");
        print!("Type YES to continue: ");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        if console::read_line().trim() != "YES" {
            return Ok(EXIT_CANCELLED);
        }
    }
    let on_progress = |p: MigrationProgress| ui().report(&p);
    let report = rollback::undo(id, Some(&on_progress), cancel)?;
    Ok(finish(&report, None, None))
}

// ─────────────────────────────── info ───────────────────────────────

pub fn info(args: &CliArgs) -> CommandResult {
    let input = match args.positionals.first() {
        Some(first) => first.as_str(),
        None => args.require("in", "file.ferry")?,
    };
    let input = absolute(input);
    let mut password = resolve_password(args, false)?;
    let (header, inventory) = read_manifest(&input, &mut password)?;
    let machine = &inventory.machine;
    ui().line(format!(
        "File:      {} ({}, {})",
        input.display(),
        format::bytes(split::total_size(&input) as i64),
        format::count(split::existing_parts(&input).len() as i64, "part")
    ));
    ui().line(format!("From:      {} · {} · {}", machine.computer_name, machine.os_summary(), machine.join_type));
    ui().line(format!(
        "Saved:     {} with Ferry {}",
        system_time::format_local(header.created_utc),
        header.app_version
    ));
    ui().line(format!("Protected: {}", if header.encryption.is_some() { "password (AES-256)" } else { "no password" }));
    let users: Vec<&str> = inventory.users.iter().map(|u| u.account_name.as_str()).collect();
    ui().line(format!("Users:     {}", users.join(", ")));
    ui().blank();
    print_inventory(&inventory, &Selection::all(&inventory), true, args.has("details"));
    Ok(EXIT_OK)
}

// ─────────────────────────────── plan ───────────────────────────────

pub fn plan(args: &CliArgs, cancel: &CancelToken) -> CommandResult {
    let output = args.require("out", "plan.json")?;
    let plan = if args.has("from-scan") {
        let options = ScanOptions { query_winget: !args.has("no-winget"), ..ScanOptions::default() };
        let inventory = engine().scan(&options, Some(progress()), cancel)?;
        ui().end_status();
        MigrationPlan::from_selection(&inventory, &Selection::defaults(&inventory), None)
    } else {
        let mut plan = MigrationPlan {
            exclude: vec!["*.iso".into(), "*.vhdx".into()],
            skip: vec!["migrator:folders".into(), "category:AppSettings".into()],
            apps: item_modes::WINGET.into(),
            ..MigrationPlan::default()
        };
        plan.user_map.insert(r"OLDPC\someone", r"AzureAD\SomeoneElse");
        plan
    };
    plan.save(Path::new(output))?;
    ui().good(format!(
        "Plan written to {output}. Edit it, then pass it with --plan to capture, restore, send or receive."
    ));
    Ok(EXIT_OK)
}

// ────────────────────────────── helpers ─────────────────────────────

fn load_plan(args: &CliArgs) -> Result<MigrationPlan, Failure> {
    let mut plan = match args.value("plan") {
        Some(path) => MigrationPlan::load(Path::new(path))?,
        None => MigrationPlan::default(),
    };
    plan.users.extend(args.all("user").iter().cloned());
    plan.extra_folders.extend(args.all("folder").iter().cloned());
    plan.exclude.extend(args.all("exclude").iter().cloned());
    plan.include.extend(args.all("include").iter().cloned());
    plan.skip.extend(args.all("skip").iter().cloned());
    if let Some(apps) = args.value("apps") {
        plan.apps = apps.to_lowercase();
    }
    if let Some(conflicts) = args.value("conflicts") {
        plan.conflicts = match conflicts.to_lowercase().as_str() {
            "keepboth" | "keep-both" | "both" => ConflictPolicy::KeepBoth,
            "newer" | "overwrite-if-newer" | "overwriteifnewer" => ConflictPolicy::OverwriteIfNewer,
            "overwrite" | "replace" => ConflictPolicy::Overwrite,
            "skip" => ConflictPolicy::Skip,
            _ => return Err(usage("--conflicts must be keepboth, newer, overwrite or skip.")),
        };
    }
    if args.has("close-apps") {
        plan.close_apps = true;
    }
    if args.has("no-restore-point") {
        plan.create_restore_point = false;
    }
    for map in args.all("map") {
        let (old, new) = split_mapping(map)
            .ok_or_else(|| usage(r#"--map takes OLDUSER=NEWUSER, e.g. --map "OLDPC\joe=AzureAD\JoeSmith"."#))?;
        plan.user_map.insert(old, new);
    }
    for map in args.all("map-folder") {
        let (old, new) = split_mapping(map)
            .ok_or_else(|| usage(r#"--map-folder takes OLD=NEW, e.g. --map-folder "D:\Data=C:\Data"."#))?;
        plan.folder_map.insert(old, new);
    }
    Ok(plan)
}

fn split_mapping(text: &str) -> Option<(&str, &str)> {
    text.find('=').filter(|&eq| eq > 0).map(|eq| (&text[..eq], &text[eq + 1..]))
}

fn build_restore_options(
    args: &CliArgs,
    plan: &MigrationPlan,
    inventory: &Inventory,
    target_users: &[UserProfileInfo],
) -> Result<RestoreOptions, Failure> {
    let mut options = plan.to_restore_options(inventory, target_users)?;
    options.dry_run = args.has("dry-run");
    if let Some(sandbox) = args.value("sandbox") {
        let root = absolute(sandbox);
        std::fs::create_dir_all(&root)?;
        options.sandbox_root = Some(root.to_string_lossy().into_owned());
        options.create_restore_point = false;
        ui().warn(format!(
            r"Sandbox: files go under {}, registry changes under HKCU\Software\FerrySandbox, and installs and system changes are only logged.",
            root.display()
        ));
    }
    if options.dry_run {
        ui().warn("Dry run: nothing will be changed.");
    }
    Ok(options)
}

fn resolve_password(args: &CliArgs, confirm: bool) -> Result<Option<String>, Failure> {
    if let Some(variable) = args.value("password-env") {
        return std::env::var(variable)
            .map(Some)
            .map_err(|_| usage(format!("The environment variable {variable} is not set.")));
    }
    if let Some(file) = args.value("password-file") {
        let text = std::fs::read_to_string(file)?;
        return Ok(Some(text.trim_end_matches(['\r', '\n']).to_string()));
    }
    match args.get("password") {
        None => Ok(None),
        Some(_) if args.value("password").is_some() => Ok(args.value("password").map(str::to_string)),
        // --password with no value: ask.
        Some(_) => {
            let first = console::read_password("Password: ");
            if confirm && console::read_password("Again: ") != first {
                return Err(usage("The passwords don't match."));
            }
            Ok(Some(first))
        }
    }
}

fn warn_if_not_admin() {
    if !elevation::is_administrator() {
        ui().warn(
            "Not running as administrator: only your own account is included and machine settings will be skipped. Use an elevated prompt for a full migration.",
        );
    }
}

fn check_preflight(issues: Vec<PreflightIssue>) -> bool {
    let mut ok = true;
    for issue in issues {
        if issue.blocking {
            ui().error(&issue.text);
            ok = false;
        } else {
            ui().warn(&issue.text);
        }
    }
    ok
}

fn selected<'a>(inventory: &'a Inventory, selection: &Selection) -> Vec<&'a InventoryItem> {
    inventory.items.iter().filter(|i| selection.contains(&i.id)).collect()
}

fn size_of(items: &[&InventoryItem], selection: &Selection) -> i64 {
    items.iter().map(|i| effective_size(i, selection)).sum()
}

fn print_selection_summary(inventory: &Inventory, selection: &Selection) {
    let chosen = selected(inventory, selection);
    ui().line(format!(
        "{} selected, about {}:",
        format::count(chosen.len() as i64, "item"),
        format::bytes(size_of(&chosen, selection))
    ));
    let mut by_category: BTreeMap<_, Vec<&InventoryItem>> = BTreeMap::new();
    for item in &chosen {
        by_category.entry(item.category).or_default().push(item);
    }
    for (category, items) in by_category {
        ui().line(format!(
            "  {:<28} {:>10}  {:>10}",
            category.display_name(),
            format::count(items.len() as i64, "item"),
            format::bytes(size_of(&items, selection))
        ));
    }
    for warning in &inventory.warnings {
        ui().warn(warning);
    }
}

fn print_user_map(inventory: &Inventory, options: &RestoreOptions, target_users: &[UserProfileInfo]) {
    for user in &inventory.users {
        let target = options
            .user_map
            .get(&user.sid)
            .and_then(|sid| target_users.iter().find(|t| t.sid.eq_ignore_ascii_case(sid)))
            .map(|t| t.account_name.as_str());
        ui().line(format!("  {} → {}", user.account_name, target.unwrap_or("(not moved; use --map to choose a user)")));
    }
}

fn print_inventory(inventory: &Inventory, selection: &Selection, show_all: bool, details: bool) {
    let machine = &inventory.machine;
    ui().line(format!("{} · {} · {}", machine.computer_name, machine.os_summary(), machine.join_type));
    for warning in &inventory.warnings {
        ui().warn(warning);
    }
    let mut by_category: BTreeMap<_, Vec<&InventoryItem>> = BTreeMap::new();
    for item in &inventory.items {
        by_category.entry(item.category).or_default().push(item);
    }
    for (category, items) in by_category {
        ui().blank();
        ui().line(category.display_name().to_uppercase());
        // Groups in the order they were found.
        let mut groups: Vec<&str> = Vec::new();
        for item in &items {
            if !groups.contains(&item.group.as_str()) {
                groups.push(&item.group);
            }
        }
        for group in groups {
            let shown: Vec<&&InventoryItem> =
                items.iter().filter(|i| i.group == group && (show_all || selection.contains(&i.id))).collect();
            if shown.is_empty() {
                continue;
            }
            ui().line(format!("  {group}"));
            for item in shown {
                let mark = if selection.contains(&item.id) { "[x]" } else { "[ ]" };
                let mode = match selection.mode_for(item) {
                    Some(m) if !item.available_modes.is_empty() => format!("  ({})", item_modes::display_name(m)),
                    _ => String::new(),
                };
                let size = if item.size_bytes > 0 { format::bytes(item.size_bytes) } else { String::new() };
                ui().line(format!("    {mark} {:<60} {size:>10}{mode}", truncate(&item.name, 60)));
                if details {
                    ui().line(format!("        id: {}", item.id));
                    for warning in &item.warnings {
                        ui().line(format!("        ! {warning}"));
                    }
                }
            }
        }
    }
    let chosen = selected(inventory, selection);
    ui().blank();
    ui().line(format!(
        "{} selected of {}, about {}.",
        format::count(chosen.len() as i64, "item"),
        inventory.items.len(),
        format::bytes(size_of(&chosen, selection))
    ));
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max { text.to_string() } else { text.chars().take(max - 1).collect::<String>() + "…" }
}

/// Prints the outcome, saves the report and picks the exit code (from `exit_from` when given: the new PC's
/// result decides a send).
fn finish(report: &MigrationReport, copy_report_to: Option<&Path>, exit_from: Option<&MigrationReport>) -> u8 {
    ui().end_status();
    let path = match reporting::save(report, copy_report_to) {
        Ok(path) => Some(path),
        Err(e) => {
            ui().warn(format!("Could not save the report: {e}"));
            None
        }
    };
    let failed: Vec<_> = report.items.iter().filter(|i| i.status == ItemStatus::Failed).collect();
    for item in failed.iter().take(15) {
        let message = item.messages.iter().rev().find(|m| m.level == MessageLevel::Error).map(|m| m.text.as_str());
        ui().error(format!("{}: {}", item.name, message.unwrap_or("failed")));
    }
    if failed.len() > 15 {
        ui().error(format!("…and {} more (see the report).", failed.len() - 15));
    }

    if !report.manual_steps.is_empty() {
        ui().blank();
        ui().line("Still to do:");
        for step in report.manual_steps.iter().take(25) {
            ui().line(format!("  • {step}"));
        }
        if report.manual_steps.len() > 25 {
            ui().line(format!("  …and {} more in the report.", report.manual_steps.len() - 25));
        }
    }
    if !report.programs_not_moved.is_empty() {
        ui().line(format!(
            "{} from the old PC weren't reinstalled; they're listed in the report.",
            format::count(report.programs_not_moved.len() as i64, "program")
        ));
    }
    for note in &report.notes {
        ui().line(format!("Note: {note}"));
    }

    ui().blank();
    let elapsed = format::duration(report.finished_utc.seconds_since(report.started_utc));
    let outcome = reporting::outcome(report);
    let summary = if report.kind == OperationKind::Undo {
        format!("{outcome}: {} reversed in {elapsed}.", format::count(report.total_files() as i64, "change"))
    } else {
        format!(
            "{outcome}: {}, {} in {elapsed}.",
            format::count(report.total_files() as i64, "file"),
            format::bytes(report.total_bytes())
        )
    };
    if report.cancelled || report.fatal_error.is_some() || !failed.is_empty() {
        ui().warn(summary);
    } else {
        ui().good(summary);
    }
    if let Some(fatal) = &report.fatal_error {
        ui().error(fatal);
    }
    if let Some(undo_id) = &report.undo_id
        && report.kind == OperationKind::Restore
    {
        ui().line(format!("To undo: ferry-cli undo {undo_id}"));
    }
    if let Some(path) = path {
        ui().line(format!("Report: {}", path.display()));
    }

    let source = exit_from.unwrap_or(report);
    if source.cancelled {
        EXIT_CANCELLED
    } else if source.fatal_error.is_some() {
        EXIT_STOPPED
    } else if source.items.iter().any(|i| i.status == ItemStatus::Failed) {
        EXIT_ITEMS_FAILED
    } else {
        EXIT_OK
    }
}

pub fn print_help(command: Option<&str>) {
    let help = match command {
        Some("capture" | "save") => {
            r#"ferry-cli capture --out <file.ferry> [options]
  Scans this (old) PC and saves what's selected to a migration file.
  --password [<pw>]     Encrypt the file (asks if no value). Also --password-env VAR, --password-file F.
  --split auto|none|4GB Split into parts (auto splits on FAT32 drives).
  --no-shadow           Don't use Volume Shadow Copy for files that are in use."#
        }
        Some("restore" | "apply") => {
            r#"ferry-cli restore --in <file.ferry> [options]
  Applies a migration file to this (new) PC.
  --map OLD=NEW         Map an old-PC user to a user here (repeatable). Others map by name, else to you.
  --map-folder OLD=NEW  Restore a folder from outside the user profiles somewhere else.
  --conflicts keepboth|newer|overwrite|skip   When a file already exists (default keepboth).
  --apps winget         Reinstall copied programs with winget instead.
  --close-apps          Close browsers and Office when their data is replaced.
  --dry-run             Show what would happen; change nothing.
  --sandbox <dir>       Test restore: files under <dir>, registry under HKCU\Software\FerrySandbox.
  --no-restore-point    Skip the System Restore point."#
        }
        Some("send") => {
            r#"ferry-cli send --to <new-pc>[:port] --code <pairing code> [selection options]
  Connects to a new PC waiting with "ferry-cli receive" (or the app) and sends this PC's data."#
        }
        Some("receive") => {
            r#"ferry-cli receive [--code <code>] [--timeout <minutes>] [selection and restore options]
  Waits for an old PC on the network. Without --code a one-time code is shown and changes after a wrong try."#
        }
        Some("undo") => {
            r#"ferry-cli undo --list | <id> [--yes] | --discard <id>
  Reverses a restore on this PC, or deletes its undo data to free space."#
        }
        _ => {
            r#"Ferry — move files, settings and programs from one Windows PC to another.

  ferry-cli scan        List what can be moved from this PC (--all, --details, --json <file>)
  ferry-cli capture     Save this PC's data to a migration file
  ferry-cli restore     Apply a migration file to this PC
  ferry-cli send        Send this PC's data to a new PC over the network
  ferry-cli receive     Receive from an old PC over the network
  ferry-cli undo        Undo a migration on this PC
  ferry-cli info <file> Show what's in a migration file
  ferry-cli plan --out <plan.json> [--from-scan]   Write a plan file for silent runs

Selection options (scan, capture, send, receive, restore):
  --plan <plan.json>    Choices saved from the app or written by "ferry-cli plan".
  --include <rule>      Add items: all, defaults, category:Files, migrator:wifi, name:*Chrome*, group:*joe*, item:<id>
  --skip <rule>         Remove items (same rules).
  --user <name>         Only include these users (repeatable).
  --folder <path>       Also offer a folder outside user profiles (repeatable).
  --exclude <pattern>   Never copy matching files, e.g. *.iso or Downloads\*.exe (repeatable).
  --apps winget|copy    How to move programs (default: reinstall with winget).
  --verbose, --quiet

Exit codes: 0 done, 2 some items failed, 3 stopped, 4 cancelled, 5 password problem, 64 bad arguments.
Run "ferry-cli help <command>" for more."#
        }
    };
    println!("{help}");
}
