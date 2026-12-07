//! The wizard's pages: what each shows, what its buttons do, and the work it starts on worker threads.
//! Wording and behaviour follow Ferry 1.0's WPF view models.

use std::net::{IpAddr, Ipv4Addr};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ferry_core::engine::{
    MigrationEngine, MigrationPlan, PreflightIssue, ProgressSink, blocking_processes, effective_size, for_capture,
    for_restore,
};
use ferry_core::infrastructure::{
    app_paths, elevation, format, log, running_apps, system_info, system_time, user_profiles,
};
use ferry_core::migrators::{self, folders};
use ferry_core::model::{
    ConflictPolicy, Inventory, InventoryItem, ItemStatus, MessageLevel, MigrationCategory, MigrationProgress,
    MigrationReport, OperationKind, RestoreOptions, ScanOptions, Selection, item_modes,
};
use ferry_core::packaging::{FILE_EXTENSION, PackageHeader, PackageReader, PackageWriter, split};
use ferry_core::rollback::{self, UndoInfo, UndoStatus};
use ferry_core::time::Timestamp;
use ferry_core::transport::{
    DiscoveredPeer, DiscoveryClient, NetworkReceiver, ReceiverOptions, SenderSession, SenderStage, TRANSFER_PORT,
    pairing_code,
};
use ferry_core::{CancelToken, Error, reporting};
use slint::{ModelRc, SharedString, VecModel};

use crate::app::{self, Chrome, Flow, FlowKind, State, post_if, spawn, strings, sync};
use crate::tree::{self, SelectionTree};
use crate::{Choice, FolderRow, Issue, Peer, Problem, SummaryLine, TreeRow, UndoRow, UserRow, Wizard, shell};

pub const CLOSE_QUESTION: &str =
    "A migration is in progress. Stop it and close Ferry?\n\nChanges made so far can be undone later.";

/// Only a handful exist at once (the page shown and the ones Back returns to), so their size doesn't matter.
#[allow(clippy::large_enum_variant)]
pub enum Page {
    Home,
    SendMethod,
    ReceiveMethod,
    Connect(Connect),
    Scan(Scan),
    Select(Select),
    SaveFile(SaveFile),
    Wait(Wait),
    OpenFile(OpenFile),
    Options(Options),
    Summary(Summary),
    Progress(Progress),
    Done(Done),
    Undo(Undo),
}

impl Page {
    pub fn kind(&self) -> crate::Page {
        match self {
            Page::Home => crate::Page::Home,
            Page::SendMethod => crate::Page::SendMethod,
            Page::ReceiveMethod => crate::Page::ReceiveMethod,
            Page::Connect(_) => crate::Page::Connect,
            Page::Scan(_) => crate::Page::Scan,
            Page::Select(_) => crate::Page::Select,
            Page::SaveFile(_) => crate::Page::SaveFile,
            Page::Wait(_) => crate::Page::Wait,
            Page::OpenFile(_) => crate::Page::OpenFile,
            Page::Options(_) => crate::Page::RestoreOptions,
            Page::Summary(_) => crate::Page::Summary,
            Page::Progress(_) => crate::Page::Progress,
            Page::Done(_) => crate::Page::Done,
            Page::Undo(_) => crate::Page::Undo,
        }
    }

    /// Starts the page's work (network, scans, the migration itself). Also runs when Back returns to it.
    pub fn enter(&mut self, flow: &mut Flow, generation: u64) {
        match self {
            Page::Connect(p) => p.enter(generation),
            Page::Scan(p) => p.enter(flow, generation),
            Page::Select(p) => p.tree_dirty = true,
            Page::Wait(p) => p.enter(flow, generation),
            Page::Progress(p) => p.enter(flow, generation),
            _ => {}
        }
    }

    pub fn leave(&mut self) {
        match self {
            Page::Connect(p) => p.leave(),
            Page::Scan(p) => cancel(&p.token),
            Page::Wait(p) => cancel(&p.token),
            Page::Progress(p) => p.leave(),
            _ => {}
        }
    }

    /// True while a migration is running (closing the window needs confirming).
    pub fn is_working(&self) -> bool {
        matches!(self, Page::Progress(p) if p.running)
    }

    pub fn chrome(&self, flow: &Flow, busy: bool) -> Chrome {
        match self {
            Page::Home => Chrome {
                show_back: false,
                ..Chrome::new(
                    "Move to a new PC",
                    "Ferry moves your files, settings and programs from your old PC to your new one. Run it on both PCs.",
                    "Start",
                )
                .without_next()
            },
            Page::SendMethod => Chrome::new(
                "How do you want to move your stuff?",
                "This is your old PC. Everything stays here; Ferry only copies.",
                "Start",
            )
            .without_next(),
            Page::ReceiveMethod => Chrome::new(
                "How is your stuff coming over?",
                "This is your new PC. Sign in as the person who'll use it before you start.",
                "Start",
            )
            .without_next(),
            Page::Connect(p) => Chrome {
                next_text: if busy { "Connecting…" } else { "Connect" }.into(),
                can_next: !p.address.trim().is_empty() && pairing_code::looks_valid(&p.code),
                ..Chrome::new(
                    "Connect to your new PC",
                    "On the new PC, open Ferry and choose \"This is my new PC\", then \"Over the network\". It shows a pairing code.",
                    "Connect",
                )
            },
            Page::Scan(_) => Chrome::new(
                "Looking at this PC",
                "Finding your files, settings and programs. This can take a few minutes on a full PC.",
                "Scan",
            )
            .without_next(),
            Page::Select(p) => p.chrome(),
            Page::SaveFile(p) => Chrome {
                next_text: "Save".into(),
                can_next: p.can_next(),
                ..Chrome::new(
                    "Where should the migration file go?",
                    "Pick a USB drive, external disk or network share you can take to the new PC.",
                    "Save",
                )
            },
            Page::Wait(p) => p.chrome(),
            Page::OpenFile(p) => Chrome {
                next_text: "Open".into(),
                can_next: p.can_next(),
                ..Chrome::new(
                    "Open the migration file",
                    "Plug in the drive with the file from your old PC (keep all its parts together if it was split).",
                    "Open file",
                )
            },
            Page::Options(_) => Chrome::new(
                "How should things be set up here?",
                "Choose who gets each person's files and settings, and what happens when a file is already on this PC.",
                "Options",
            ),
            Page::Summary(p) => p.chrome(flow),
            Page::Progress(p) => p.chrome(),
            Page::Done(p) => p.chrome(),
            Page::Undo(p) => p.chrome(),
        }
    }

    pub fn render(&mut self, w: &Wizard, tree: &VecModel<TreeRow>) {
        match self {
            Page::Connect(p) => p.render(w),
            Page::Scan(p) => w.set_status(p.status.as_str().into()),
            Page::Select(p) => p.render(w, tree),
            Page::SaveFile(p) => p.render(w),
            Page::Wait(p) => p.render(w),
            Page::OpenFile(p) => p.render(w),
            Page::Options(p) => p.render(w),
            Page::Summary(p) => p.render(w),
            Page::Progress(p) => p.render(w),
            Page::Done(p) => p.render(w),
            Page::Undo(p) => p.render(w),
            Page::Home | Page::SendMethod | Page::ReceiveMethod => {}
        }
    }
}

/// "From OLD-PC on …" → "from OLD-PC on …", for a title used mid-sentence (the PC name keeps its case).
fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|c| c.to_lowercase().chain(chars).collect()).unwrap_or_default()
}

fn cancel(token: &Option<CancelToken>) {
    if let Some(token) = token {
        token.cancel();
    }
}

/// Sets a two-way text property only when it differs, so the caret of a box being typed in stays put.
fn set_text_if_changed(current: SharedString, wanted: &str, set: impl FnOnce(SharedString)) {
    if current.as_str() != wanted {
        set(wanted.into());
    }
}

fn issues_model(w: &Wizard, issues: &[PreflightIssue]) {
    let rows = issues.iter().map(|i| Issue { text: i.text.as_str().into(), blocking: i.blocking }).collect();
    sync(w.get_issues(), rows, |m| w.set_issues(m));
}

fn engine() -> MigrationEngine {
    MigrationEngine::new(migrators::create_all())
}

// ───────────────────────────── Callbacks ─────────────────────────────

pub fn choose(name: &str) {
    match name {
        "reports" => {
            let folder = app_paths::reports();
            let _ = std::fs::create_dir_all(&folder);
            shell::open(&folder);
        }
        "report" | "remote-report" | "show-file" => {
            let target = app::with(|s| match &s.page {
                Page::Done(d) => d.path_for(name),
                _ => None,
            })
            .flatten();
            match target {
                Some(path) if name == "show-file" => shell::show_in_explorer(&path),
                Some(path) => shell::open(&path),
                None => {}
            }
        }
        _ => {
            app::with(|s| s.choose(name));
        }
    }
}

pub fn back() {
    let disconnects =
        app::with(|s| matches!(&s.page, Page::Select(p) if p.mode == SelectMode::Receive)).unwrap_or(false);
    if disconnects && !shell::confirm("Going back disconnects from the old PC. Continue?", "Ferry") {
        return;
    }
    app::with(|s| s.back());
}

pub fn next() {
    let question = app::with(|s| s.next_question()).flatten();
    if let Some((text, title)) = question
        && !shell::confirm(&text, &title)
    {
        return;
    }
    app::with(|s| {
        if !s.busy && s.page.chrome(&s.flow, s.busy).can_next {
            s.next();
        }
    });
}

pub fn stop() {
    let running = app::with(|s| matches!(&s.page, Page::Progress(p) if p.running && !p.stopping)).unwrap_or(false);
    if running
        && shell::confirm(
            "Stop now? Whatever was already moved stays, and on the new PC it can be undone later.",
            "Stop the migration?",
        )
    {
        app::with(|s| {
            if let Page::Progress(p) = &mut s.page {
                p.stop();
            }
            s.refresh();
        });
    }
}

pub fn restart_as_admin() {
    let working = app::with(|s| s.is_working()).unwrap_or(false);
    if working && !shell::confirm(CLOSE_QUESTION, "Stop the migration?") {
        return;
    }
    if shell::restart_as_admin() {
        let _ = slint::quit_event_loop();
    }
}

pub fn browse() {
    enum Request {
        Save(PathBuf),
        Open(PathBuf),
    }
    let request = app::with(|s| match &s.page {
        Page::SaveFile(p) => Some(Request::Save(PathBuf::from(p.path.trim()))),
        Page::OpenFile(p) => Some(Request::Open(PathBuf::from(p.path.trim()))),
        _ => None,
    })
    .flatten();
    match request {
        Some(Request::Save(current)) => {
            let name = current.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let chosen =
                shell::save_file("Save the migration file", ("Ferry migration file", "ferry"), &name, current.parent());
            if let Some(path) = chosen {
                app::with(|s| s.set_text("save-path", &path.to_string_lossy()));
            }
        }
        Some(Request::Open(current)) => {
            let chosen = shell::open_file("Open a migration file", ("Ferry migration file", "ferry"), current.parent());
            if let Some(path) = chosen {
                app::with(|s| s.set_text("open-path", &path.to_string_lossy()));
            }
        }
        None => {}
    }
}

pub fn add_folders() {
    if let Some(folders) = shell::pick_folders("Add a folder to move") {
        app::with(|s| s.add_folders(folders));
    }
}

pub fn save_plan() {
    let Some(path) =
        shell::save_file("Save these choices for silent migrations", ("Ferry plan", "json"), "ferry-plan.json", None)
    else {
        return;
    };
    match app::with(|s| s.save_plan(&path)).unwrap_or(Ok(())) {
        Ok(()) => {
            let p = path.display();
            shell::info(&format!(
                "Saved. Use it on other PCs with:\n\nferry-cli capture --plan \"{p}\" --out <file.ferry>\nferry-cli receive --plan \"{p}\""
            ));
        }
        Err(e) => shell::error(&format!("Could not save the plan: {e}")),
    }
}

pub fn close_running_apps() {
    let names = app::with(|s| match &s.page {
        Page::Summary(p) if !p.running.is_empty() => {
            Some(p.running.iter().map(|p| running_apps::friendly_name(p)).collect::<Vec<_>>().join(", "))
        }
        _ => None,
    })
    .flatten();
    if let Some(names) = names
        && shell::confirm(&format!("Close {names} now? Save anything you're working on in them first."), "Ferry")
    {
        app::with(|s| s.close_running_apps());
    }
}

pub fn discard() {
    let chosen = app::with(|s| match &s.page {
        Page::Undo(p) => p.selected_info().map(|i| (i.id.clone(), i.title())),
        _ => None,
    })
    .flatten();
    let Some((id, title)) = chosen else { return };
    if !shell::confirm(
        &format!(
            "Delete the undo data for the migration {}? It frees up space, but that migration can no longer be undone.",
            lower_first(&title)
        ),
        "Ferry",
    ) {
        return;
    }
    if let Err(e) = rollback::discard(&id) {
        shell::error(&format!("Could not delete the undo data: {e}"));
    }
    app::with(|s| {
        if let Page::Undo(p) = &mut s.page {
            *p = Undo::load(None);
        }
        s.refresh();
    });
}

impl State {
    fn choose(&mut self, name: &str) {
        match name {
            "old-pc" => {
                self.start_flow(FlowKind::None);
                self.navigate(Page::SendMethod, true);
            }
            "new-pc" => {
                self.start_flow(FlowKind::None);
                self.navigate(Page::ReceiveMethod, true);
            }
            "undo" => {
                self.start_flow(FlowKind::Undo);
                self.navigate(Page::Undo(Undo::load(None)), true);
            }
            "send-network" => {
                self.start_flow(FlowKind::SendNetwork);
                self.navigate(Page::Connect(Connect::default()), true);
            }
            "send-file" => {
                self.start_flow(FlowKind::SendFile);
                self.navigate(Page::Scan(Scan::default()), true);
            }
            "receive-network" => {
                self.start_flow(FlowKind::ReceiveNetwork);
                self.navigate(Page::Wait(Wait::default()), true);
            }
            "receive-file" => {
                self.start_flow(FlowKind::ReceiveFile);
                self.navigate(Page::OpenFile(OpenFile::new()), true);
            }
            "undo-this" => {
                let id = match &self.page {
                    Page::Done(d) if d.can_undo() => d.report.undo_id.clone(),
                    _ => None,
                };
                if let Some(id) = id {
                    self.start_flow(FlowKind::Undo);
                    self.navigate(Page::Undo(Undo::load(Some(&id))), true);
                }
            }
            "finish" => self.go_home(),
            _ => log::debug(format!("Unknown choice {name}")),
        }
    }

    fn back(&mut self) {
        if self.busy {
            return;
        }
        match &self.page {
            Page::Wait(_) => self.go_home(),
            Page::Select(p) if p.mode == SelectMode::Receive => self.go_home(),
            _ => self.go_back(),
        }
    }

    fn next_question(&self) -> Option<(String, String)> {
        match &self.page {
            Page::Undo(p) => p.selected_info().map(|info| {
                (
                    format!(
                        "Undo the migration {}?\n\nFiles it added are deleted, including any changes you've made to them since. Programs it installed are uninstalled.",
                        lower_first(&info.title())
                    ),
                    "Undo the migration?".to_string(),
                )
            }),
            _ => None,
        }
    }

    fn next(&mut self) {
        match self.page.kind() {
            crate::Page::Connect => self.connect(),
            crate::Page::Select => self.select_next(),
            crate::Page::SaveFile => self.save_next(),
            crate::Page::OpenFile => self.open_next(),
            crate::Page::RestoreOptions => self.options_next(),
            crate::Page::Summary => self.summary_next(),
            crate::Page::Undo => self.undo_next(),
            _ => {}
        }
    }

    pub fn set_flag(&mut self, name: &str, value: bool) {
        let flow = &self.flow;
        match (&mut self.page, name) {
            (Page::SaveFile(p), "use-password") => {
                p.use_password = value;
                p.update_issues(flow);
            }
            (Page::SaveFile(p), "use-shadow") => p.use_shadow = value,
            (Page::Options(p), "restore-point") => p.restore_point = value,
            (Page::Options(p), "close-apps") => p.close_apps = value,
            (Page::Options(p), "dry-run") => p.dry_run = value,
            _ => {}
        }
        self.refresh();
    }

    pub fn set_text(&mut self, name: &str, value: &str) {
        let flow = &self.flow;
        match (&mut self.page, name) {
            (Page::Connect(p), "address") => p.address = value.into(),
            (Page::Connect(p), "code") => p.code = value.into(),
            (Page::Select(p), "filter") => {
                p.filter = value.into();
                p.tree.apply_filter(value);
                p.tree_dirty = true;
            }
            (Page::SaveFile(p), "save-path") => {
                p.path = value.into();
                p.update_issues(flow);
            }
            (Page::SaveFile(p), "password") => p.password = value.into(),
            (Page::SaveFile(p), "confirm") => p.confirm = value.into(),
            (Page::OpenFile(p), "open-path") if p.path != value => {
                p.path = value.into();
                p.needs_password = false;
                p.info.clear();
                p.peek();
            }
            (Page::OpenFile(p), "open-password") => p.password = value.into(),
            _ => {}
        }
        self.refresh();
    }

    pub fn pick_peer(&mut self, index: i32) {
        if let Page::Connect(p) = &mut self.page
            && let Some(peer) = usize::try_from(index).ok().and_then(|i| p.peers.get(i))
        {
            p.address = peer.address.clone();
            p.selected = Some(index as usize);
        }
        self.refresh();
    }

    pub fn tree_check(&mut self, node: i32) {
        if let Page::Select(p) = &mut self.page {
            p.tree.toggle(node as usize);
            p.changed();
        }
        self.refresh();
    }

    pub fn tree_expand(&mut self, node: i32) {
        if let Page::Select(p) = &mut self.page {
            p.tree.toggle_expanded(node as usize);
            p.tree_dirty = true;
        }
        self.refresh();
    }

    pub fn tree_mode(&mut self, node: i32, mode: i32) {
        if let Page::Select(p) = &mut self.page
            && mode >= 0
        {
            p.tree.set_mode(node as usize, mode as usize);
            p.changed();
        }
        self.refresh();
    }

    pub fn preset(&mut self, name: &str) {
        if let Page::Select(p) = &mut self.page {
            let inventory = p.inventory.clone();
            match name {
                "defaults" => p.tree.apply(&inventory, |i| i.selected_by_default),
                "all" => p.tree.apply(&inventory, |_| true),
                _ => p.tree.apply(&inventory, |_| false),
            }
            p.changed();
        }
        self.refresh();
    }

    pub fn user_picked(&mut self, row: i32, option: i32) {
        if let Page::Options(p) = &mut self.page
            && let Some(user) = usize::try_from(row).ok().and_then(|r| p.users.get_mut(r))
        {
            user.selected = option.max(0) as usize;
        }
        self.refresh();
    }

    pub fn conflict_picked(&mut self, index: i32) {
        if let Page::Options(p) = &mut self.page {
            p.conflict = (index.max(0) as usize).min(POLICIES.len() - 1);
        }
        self.refresh();
    }

    pub fn folder_edited(&mut self, row: i32, text: &str) {
        if let Page::Options(p) = &mut self.page
            && let Some(folder) = usize::try_from(row).ok().and_then(|r| p.folders.get_mut(r))
        {
            folder.1 = text.to_string();
        }
        self.refresh();
    }

    pub fn undo_picked(&mut self, index: i32) {
        if let Page::Undo(p) = &mut self.page {
            p.selected = usize::try_from(index).ok().filter(|&i| i < p.infos.len());
        }
        self.refresh();
    }

    fn progress_tick(&mut self) {
        if let Page::Progress(p) = &mut self.page {
            p.tick();
            if let Some(window) = app::window() {
                p.render(&slint::ComponentHandle::global::<Wizard>(&window));
            }
        }
    }
}

// ───────────────────────────── Old PC, network ─────────────────────────────

#[derive(Default)]
pub struct Connect {
    discovery: Option<DiscoveryClient>,
    peers: Vec<DiscoveredPeer>,
    selected: Option<usize>,
    address: String,
    code: String,
}

impl Connect {
    fn enter(&mut self, generation: u64) {
        match DiscoveryClient::start() {
            Ok(client) => {
                client.on_peers_changed(move |peers| post_if(generation, move |s| s.peers_changed(peers)));
                self.discovery = Some(client);
            }
            Err(e) => log::warn(format!("Network discovery unavailable: {e}")),
        }
    }

    fn leave(&mut self) {
        // Stopping joins its threads; keep that off the UI thread.
        if let Some(discovery) = self.discovery.take() {
            spawn("ferry-stop-discovery", move || drop(discovery));
        }
    }

    fn render(&self, w: &Wizard) {
        let peers = self
            .peers
            .iter()
            .map(|p| Peer { name: p.name.as_str().into(), details: format!("{} · {}", p.os, p.address).into() })
            .collect();
        sync(w.get_peers(), peers, |m| w.set_peers(m));
        w.set_peer_index(self.selected.map_or(-1, |i| i as i32));
        set_text_if_changed(w.get_address(), &self.address, |t| w.set_address(t));
        set_text_if_changed(w.get_code(), &self.code, |t| w.set_code(t));
    }
}

impl State {
    fn peers_changed(&mut self, peers: Vec<DiscoveredPeer>) {
        if let Page::Connect(p) = &mut self.page {
            let current = p.selected.and_then(|i| p.peers.get(i)).map(|peer| peer.address.clone());
            p.peers = peers;
            p.selected = None;
            // One waiting PC is the common case: pick it.
            if p.peers.len() == 1 && p.address.is_empty() {
                p.selected = Some(0);
                p.address = p.peers[0].address.clone();
            } else if let Some(current) = current {
                p.selected = p.peers.iter().position(|peer| peer.address == current);
            }
        }
        self.refresh();
    }

    fn connect(&mut self) {
        let Page::Connect(p) = &self.page else { return };
        let (host, mut port) = parse_address(p.address.trim());
        if let Some(peer) = p.selected.and_then(|i| p.peers.get(i))
            && peer.address == host
        {
            port = peer.port;
        }
        let code = p.code.clone();
        let token = self.flow.token();
        let generation = self.generation;
        self.busy = true;
        spawn("ferry-connect", move || {
            let result = SenderSession::connect(&host, port, &code, &token);
            post_if(generation, move |s| match result {
                Ok(session) => {
                    s.flow.sender_session = Some(session);
                    s.start_sending();
                }
                Err(Error::Cancelled) => {
                    s.busy = false;
                    s.refresh();
                }
                Err(e) => {
                    log::warn(format!("Could not connect to {host}: {e}"));
                    s.busy = false;
                    s.error = e.to_string();
                    s.refresh();
                }
            });
        });
        self.refresh();
    }

    fn start_sending(&mut self) {
        let Some(session) = self.flow.sender_session.take() else { return };
        let target = session.target_machine().computer_name.clone();
        let scan = self.flow.scan_options.clone();
        let job: Job = Box::new(move |ctx: &JobContext| {
            let generation = ctx.generation;
            session.on_stage_changed(move |stage| post_if(generation, move |s| s.sender_stage(stage)));
            session.run(&engine(), &scan, Some(ctx.progress.clone()), &ctx.cancel)
        });
        self.navigate(Page::Progress(Progress::sender(target, job)), false);
    }

    fn sender_stage(&mut self, stage: SenderStage) {
        if let Page::Progress(p) = &mut self.page {
            p.set_stage(stage);
        }
        self.refresh();
    }
}

/// "newpc", "newpc:47421" or "192.168.1.20:47421". IPv6 addresses are taken as they are.
fn parse_address(text: &str) -> (String, u16) {
    if let Some(colon) = text.rfind(':')
        && colon > 0
        && !text.contains("::")
        && let Ok(port) = text[colon + 1..].parse::<u16>()
    {
        return (text[..colon].to_string(), port);
    }
    (text.to_string(), TRANSFER_PORT)
}

// ───────────────────────────── Old PC, file ─────────────────────────────

#[derive(Default)]
pub struct Scan {
    token: Option<CancelToken>,
    status: String,
}

impl Scan {
    fn enter(&mut self, flow: &mut Flow, generation: u64) {
        if self.token.is_some() {
            return;
        }
        let token = flow.token();
        self.token = Some(token.clone());
        self.status = "Starting…".into();
        let options = flow.scan_options.clone();
        spawn("ferry-scan", move || {
            let status = app::throttled(Duration::from_millis(100), move |p: &MigrationProgress| {
                let text = p.current_detail.clone().unwrap_or_else(|| p.phase.clone());
                post_if(generation, move |s| {
                    if let Page::Scan(page) = &mut s.page {
                        page.status = text;
                        s.refresh();
                    }
                });
            });
            let sink: ProgressSink = Arc::new(status);
            let result = engine().scan(&options, Some(sink), &token);
            post_if(generation, move |s| match result {
                Ok(inventory) => {
                    let inventory = Arc::new(inventory);
                    s.flow.inventory = Some(inventory.clone());
                    let selection = Selection::defaults(&inventory);
                    s.navigate(Page::Select(Select::new(SelectMode::Capture, inventory, &selection)), false);
                }
                Err(Error::Cancelled) => {}
                Err(e) => {
                    log::error_with("Scan failed", &e);
                    s.error = format!("The scan failed: {e}");
                    s.refresh();
                }
            });
        });
    }
}

pub struct SaveFile {
    path: String,
    use_password: bool,
    password: String,
    confirm: String,
    use_shadow: bool,
    issues: Vec<PreflightIssue>,
    size_text: String,
}

impl SaveFile {
    fn new(flow: &Flow) -> Self {
        let inventory = flow.inventory();
        let size: i64 = inventory
            .items
            .iter()
            .filter(|i| flow.selection.contains(&i.id))
            .map(|i| effective_size(i, &flow.selection))
            .sum();
        let mut page = SaveFile {
            path: default_save_path(&inventory.machine.computer_name).to_string_lossy().into_owned(),
            use_password: true,
            password: String::new(),
            confirm: String::new(),
            use_shadow: elevation::is_administrator(),
            issues: Vec::new(),
            size_text: format!("About {} before compression.", format::bytes(size)),
        };
        page.update_issues(flow);
        page
    }

    fn update_issues(&mut self, flow: &Flow) {
        self.issues = match full_path(&self.path) {
            None => vec![PreflightIssue { blocking: true, text: "That isn't a valid file path.".into() }],
            Some(full) => {
                for_capture(&flow.inventory(), &flow.selection, Some(&full.to_string_lossy()), self.use_password)
            }
        };
    }

    fn password_hint(&self) -> &'static str {
        let length = self.password.chars().count();
        if !self.use_password {
            ""
        } else if (1..6).contains(&length) {
            "Use at least 6 characters."
        } else if !self.confirm.is_empty() && self.confirm != self.password {
            "The passwords don't match."
        } else {
            ""
        }
    }

    fn can_next(&self) -> bool {
        self.path.trim().chars().count() > 3
            && (!self.use_password || (self.password.chars().count() >= 6 && self.password == self.confirm))
            && !self.issues.iter().any(|i| i.blocking)
    }

    fn render(&self, w: &Wizard) {
        set_text_if_changed(w.get_save_path(), &self.path, |t| w.set_save_path(t));
        set_text_if_changed(w.get_password(), &self.password, |t| w.set_password(t));
        set_text_if_changed(w.get_confirm(), &self.confirm, |t| w.set_confirm(t));
        w.set_use_password(self.use_password);
        w.set_use_shadow(self.use_shadow);
        w.set_can_shadow(elevation::is_administrator());
        w.set_size_text(self.size_text.as_str().into());
        w.set_password_hint(self.password_hint().into());
        issues_model(w, &self.issues);
    }
}

/// The full path for what was typed, or None if Windows wouldn't accept it as a file name.
fn full_path(text: &str) -> Option<PathBuf> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let body = text.strip_prefix(r"\\?\").unwrap_or(text);
    let invalid = body
        .char_indices()
        .any(|(i, c)| matches!(c, '<' | '>' | '"' | '|' | '?' | '*') || c.is_control() || (c == ':' && i != 1));
    if invalid {
        return None;
    }
    std::path::absolute(text).ok()
}

/// A removable drive if one is plugged in, otherwise Documents.
fn default_save_path(computer: &str) -> PathBuf {
    let today = system_time::local_now();
    let name = format!("{computer} {:04}-{:02}-{:02}{FILE_EXTENSION}", today.year, today.month, today.day);
    let removable = system_info::drives().into_iter().find(|d| d.is_removable && d.free_bytes > 1 << 30);
    let folder = match removable {
        Some(drive) => PathBuf::from(drive.name).join("Ferry"),
        None => shell::documents_folder().join("Ferry"),
    };
    folder.join(name)
}

impl State {
    fn save_next(&mut self) {
        let Page::SaveFile(p) = &self.page else { return };
        let Some(mut full) = full_path(&p.path) else {
            self.error = "That isn't a valid file path.".into();
            self.refresh();
            return;
        };
        if !full.to_string_lossy().to_lowercase().ends_with(FILE_EXTENSION) {
            full.as_mut_os_string().push(FILE_EXTENSION);
        }
        if let Some(parent) = full.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            self.error = format!("Could not create {}: {e}", parent.display());
            self.refresh();
            return;
        }
        let password = p.use_password.then(|| p.password.clone());
        self.flow.package_path = Some(full.clone());
        self.flow.password = password.clone();
        self.flow.capture_options.use_shadow_copy = p.use_shadow;

        let part_size = split::auto_part_size(&full);
        let inventory = self.flow.inventory();
        let selection = self.flow.selection.clone();
        let options = self.flow.capture_options.clone();
        let folder = full.parent().map(Path::to_path_buf);
        let job: Job = Box::new(move |ctx: &JobContext| {
            let result = (|| {
                let stream = split::open_write(&full, part_size)?;
                let header = PackageHeader {
                    source_computer: inventory.machine.computer_name.clone(),
                    app_version: system_info::app_version().into(),
                    split_part_size: part_size,
                    ..PackageHeader::default()
                };
                let mut writer = PackageWriter::create(stream, header, password.as_deref())?;
                engine().capture(&inventory, &selection, &options, &mut writer, Some(ctx.progress.clone()), &ctx.cancel)
            })();
            let delete_file = || {
                for part in split::existing_parts(&full) {
                    let _ = std::fs::remove_file(part);
                }
            };
            match result {
                Ok(mut report) => {
                    report.package_path = Some(full.to_string_lossy().into_owned());
                    if report.cancelled || report.fatal_error.is_some() {
                        delete_file();
                    }
                    Ok((report, None))
                }
                Err(e) => {
                    delete_file();
                    Err(e)
                }
            }
        });
        let progress = Progress::new(
            "Saving your stuff",
            "Copying from this PC into the migration file.",
            "Move",
            OperationKind::Capture,
            job,
        );
        self.navigate(Page::Progress(Progress { copy_report_to: folder, ..progress }), false);
    }
}

// ───────────────────────────── Choosing ─────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SelectMode {
    /// The old PC choosing what goes into a migration file.
    Capture,
    /// The new PC choosing from the old PC's live inventory.
    Receive,
    /// The new PC choosing from what's in a migration file.
    Restore,
}

pub struct Select {
    pub mode: SelectMode,
    inventory: Arc<Inventory>,
    tree: SelectionTree,
    filter: String,
    summary: String,
    tree_dirty: bool,
}

impl Select {
    fn new(mode: SelectMode, inventory: Arc<Inventory>, initial: &Selection) -> Self {
        let tree = SelectionTree::new(&inventory, initial);
        let mut page =
            Select { mode, inventory, tree, filter: String::new(), summary: String::new(), tree_dirty: true };
        page.changed();
        page
    }

    fn changed(&mut self) {
        self.tree_dirty = true;
        self.summary = tree::summary(&self.inventory, &self.tree.to_selection(&self.inventory));
    }

    fn chrome(&self) -> Chrome {
        let computer = &self.inventory.machine.computer_name;
        let (title, subtitle) = match self.mode {
            SelectMode::Capture => (
                "Choose what to move".to_string(),
                "Ferry has ticked the usual things. Untick anything you don't need on the new PC.",
            ),
            SelectMode::Receive => (
                format!("Choose what to bring over from {computer}"),
                "Untick anything you don't want on this PC. Programs are reinstalled fresh unless you choose otherwise.",
            ),
            SelectMode::Restore => (
                format!("Choose what to restore from {computer}"),
                "Untick anything you don't want on this PC. Programs are reinstalled fresh unless you choose otherwise.",
            ),
        };
        Chrome { can_next: self.tree.selected_count() > 0, ..Chrome::new(title, subtitle, "Choose") }
    }

    fn render(&mut self, w: &Wizard, tree: &VecModel<TreeRow>) {
        sync(w.get_warnings(), self.inventory.warnings.iter().map(|s| SharedString::from(s.as_str())).collect(), |m| {
            w.set_warnings(m)
        });
        if self.tree_dirty {
            app::update_rows(tree, self.tree.rows(&self.inventory));
            self.tree_dirty = false;
        }
        w.set_select_summary(self.summary.as_str().into());
        w.set_can_add_folders(self.mode == SelectMode::Capture);
        set_text_if_changed(w.get_filter(), &self.filter, |t| w.set_filter(t));
    }
}

impl State {
    fn select_next(&mut self) {
        let Page::Select(p) = &self.page else { return };
        let mode = p.mode;
        self.flow.selection = p.tree.to_selection(&p.inventory);
        self.flow.inventory = Some(p.inventory.clone());
        let page = if mode == SelectMode::Capture {
            Page::SaveFile(SaveFile::new(&self.flow))
        } else {
            Page::Options(Options::new(&mut self.flow))
        };
        self.navigate(page, true);
    }

    fn add_folders(&mut self, folders: Vec<PathBuf>) {
        if !matches!(&self.page, Page::Select(_)) || folders.is_empty() {
            return;
        }
        let paths: Vec<String> = folders.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        self.flow.scan_options.extra_folders.extend(paths.iter().cloned());
        let token = self.flow.token();
        let generation = self.generation;
        self.busy = true;
        spawn("ferry-add-folder", move || {
            // Rescan just the folders migrator for the new paths and merge the results in.
            let engine = MigrationEngine::new(vec![Box::new(folders::FoldersMigrator { include_drive_roots: false })]);
            let options = ScanOptions { extra_folders: paths, query_winget: false, ..ScanOptions::default() };
            let result = engine.scan(&options, None, &token);
            post_if(generation, move |s| s.folders_added(result));
        });
        self.refresh();
    }

    fn folders_added(&mut self, result: ferry_core::Result<Inventory>) {
        self.busy = false;
        let Page::Select(p) = &self.page else { return };
        match result {
            Ok(scan) => {
                let mut inventory = (*p.inventory).clone();
                let mut current = p.tree.to_selection(&p.inventory);
                for item in scan.items {
                    // A folder found at a drive root earlier is the same item; just tick it.
                    current.item_ids.insert(item.id.clone());
                    if inventory.find(&item.id).is_none() {
                        inventory.items.push(item);
                    }
                }
                let mode = p.mode;
                let inventory = Arc::new(inventory);
                self.flow.inventory = Some(inventory.clone());
                self.navigate(Page::Select(Select::new(mode, inventory, &current)), false);
            }
            Err(Error::Cancelled) => self.refresh(),
            Err(e) => {
                self.error = e.to_string();
                self.refresh();
            }
        }
    }

    fn save_plan(&mut self, path: &Path) -> ferry_core::Result<()> {
        let Page::Select(p) = &self.page else { return Ok(()) };
        let selection = p.tree.to_selection(&p.inventory);
        MigrationPlan::from_selection(&p.inventory, &selection, Some(&self.flow.restore_options)).save(path)
    }
}

// ───────────────────────────── New PC, network ─────────────────────────────

pub struct Wait {
    token: Option<CancelToken>,
    code: String,
    status: String,
    connected: bool,
    source: String,
    address_text: String,
}

impl Default for Wait {
    fn default() -> Self {
        Wait {
            token: None,
            code: String::new(),
            status: "Waiting for your old PC to connect…".into(),
            connected: false,
            source: String::new(),
            address_text: String::new(),
        }
    }
}

impl Wait {
    fn chrome(&self) -> Chrome {
        if self.connected {
            Chrome::new(
                format!("Connected to {}", self.source),
                "The old PC is looking for your files, settings and programs. This can take a few minutes.",
                "Connect",
            )
            .without_next()
        } else {
            Chrome::new("Waiting for your old PC", "Leave this screen open and go to your old PC.", "Connect")
                .without_next()
        }
    }

    fn render(&self, w: &Wizard) {
        w.set_pairing_code(self.code.as_str().into());
        w.set_status(self.status.as_str().into());
        w.set_connected(self.connected);
        w.set_computer_name(system_time::computer_name().into());
        w.set_address_text(self.address_text.as_str().into());
    }

    fn enter(&mut self, flow: &mut Flow, generation: u64) {
        if self.token.is_some() {
            return;
        }
        let token = flow.token();
        self.token = Some(token.clone());
        // Starting blocks in netsh while the firewall opens, and closing it again must finish even when Ferry is
        // closing, so the whole conversation runs on one thread that owns the receiver.
        app::spawn_critical("ferry-receive", move || receive(token, generation));
    }
}

fn update_wait(generation: u64, f: impl FnOnce(&mut Wait) + Send + 'static) {
    post_if(generation, move |s| {
        if let Page::Wait(p) = &mut s.page {
            f(p);
            s.refresh();
        }
    });
}

fn receive(token: CancelToken, generation: u64) {
    let failed = move |e: Error| {
        if !matches!(e, Error::Cancelled) {
            log::error_with("Waiting for the old PC failed", &e);
            post_if(generation, move |s| {
                s.error = e.to_string();
                s.refresh();
            });
        }
    };
    let options = ReceiverOptions {
        user_label: user_profiles::interactive_account_name(),
        bind_address: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        ..ReceiverOptions::default()
    };
    let receiver = match NetworkReceiver::start(&options) {
        Ok(receiver) => receiver,
        Err(e) => return failed(e),
    };
    let code = receiver.code();
    let addresses = receiver.addresses().into_iter().take(2).collect::<Vec<_>>().join(" or ");
    update_wait(generation, move |p| {
        p.code = code;
        p.address_text = addresses;
    });
    receiver.on_code_changed(move |code| {
        let code = code.to_string();
        update_wait(generation, move |p| {
            p.code = code;
            p.status = "Someone typed a wrong code, so it has changed. Use the new code below.".into();
        });
    });

    let session = match receiver.wait_for_sender(&token) {
        Ok(session) => session,
        Err(e) => return failed(e),
    };
    let source = session.source_machine().computer_name.clone();
    update_wait(generation, move |p| {
        p.connected = true;
        p.source = source;
        p.status = "Waiting for the old PC to finish scanning…".into();
    });
    let status = app::throttled(Duration::from_millis(100), move |text: &str| {
        let text = text.to_string();
        update_wait(generation, move |p| p.status = text);
    });
    let inventory = match session.receive_inventory(Some(&status), &token) {
        Ok(inventory) => inventory,
        Err(e) => return failed(e),
    };
    // No more connections needed: stop listening and close the firewall opening.
    drop(receiver);
    post_if(generation, move |s| {
        let inventory = Arc::new(inventory);
        s.flow.receiver_session = Some(session);
        s.flow.inventory = Some(inventory.clone());
        let selection = Selection::defaults(&inventory);
        s.navigate(Page::Select(Select::new(SelectMode::Receive, inventory, &selection)), false);
    });
}

// ───────────────────────────── New PC, file ─────────────────────────────

pub struct OpenFile {
    path: String,
    password: String,
    needs_password: bool,
    info: String,
}

impl OpenFile {
    fn new() -> Self {
        let path = find_likely_file().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let mut page = OpenFile { path, password: String::new(), needs_password: false, info: String::new() };
        page.peek();
        page
    }

    /// Reads the plaintext header to say whose file it is and whether it needs a password.
    fn peek(&mut self) {
        let path = PathBuf::from(self.path.trim());
        if !path.is_file() {
            return;
        }
        let mut seen: Option<PackageHeader> = None;
        let opened = split::open_read(&path).map_err(Error::from).and_then(|input| {
            PackageReader::open(input, |header| {
                seen = Some(header.clone());
                None
            })
        });
        match opened {
            Ok(reader) => self.info = header_info(reader.header(), &path),
            Err(Error::PasswordRequired) => {
                self.needs_password = true;
                if let Some(header) = &seen {
                    self.info = header_info(header, &path);
                }
            }
            Err(e) => self.info = e.to_string(),
        }
    }

    fn can_next(&self) -> bool {
        Path::new(self.path.trim()).is_file() && (!self.needs_password || !self.password.is_empty())
    }

    fn render(&self, w: &Wizard) {
        set_text_if_changed(w.get_open_path(), &self.path, |t| w.set_open_path(t));
        set_text_if_changed(w.get_password(), &self.password, |t| w.set_password(t));
        w.set_needs_password(self.needs_password);
        w.set_file_info(self.info.as_str().into());
    }
}

fn header_info(header: &PackageHeader, path: &Path) -> String {
    format!(
        "From {}, saved {} · {}{}",
        header.source_computer,
        reporting::long_local_time(header.created_utc),
        format::bytes(split::total_size(path) as i64),
        if header.encryption.is_none() { " · not password protected" } else { " · password protected" }
    )
}

/// The newest .ferry file in a "Ferry" folder (or the root) of any drive, or in Documents\Ferry.
fn find_likely_file() -> Option<PathBuf> {
    let mut folders: Vec<PathBuf> = Vec::new();
    for drive in system_info::drives() {
        let root = PathBuf::from(&drive.name);
        folders.push(root.join("Ferry"));
        folders.push(root);
    }
    folders.push(shell::documents_folder().join("Ferry"));
    let mut newest: Option<(SystemTime, PathBuf)> = None;
    for folder in folders {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.extension().is_some_and(|e| e.eq_ignore_ascii_case(&FILE_EXTENSION[1..])) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if meta.is_file() && newest.as_ref().is_none_or(|(t, _)| modified > *t) {
                newest = Some((modified, path));
            }
        }
    }
    newest.map(|(_, path)| path)
}

impl State {
    fn open_next(&mut self) {
        let Page::OpenFile(p) = &self.page else { return };
        let path = PathBuf::from(p.path.trim());
        let password = p.needs_password.then(|| p.password.clone());
        let generation = self.generation;
        self.busy = true;
        spawn("ferry-open", move || {
            let result =
                PackageReader::read_manifest_file(&path, password.as_deref()).map(|(_, inventory, _)| inventory);
            post_if(generation, move |s| s.file_opened(path, password, result));
        });
        self.refresh();
    }

    fn file_opened(&mut self, path: PathBuf, password: Option<String>, result: ferry_core::Result<Inventory>) {
        self.busy = false;
        match result {
            Ok(inventory) => {
                let inventory = Arc::new(inventory);
                self.flow.inventory = Some(inventory.clone());
                self.flow.package_path = Some(path);
                self.flow.password = password;
                let all = Selection::all(&inventory);
                self.navigate(Page::Select(Select::new(SelectMode::Restore, inventory, &all)), true);
            }
            Err(Error::PasswordRequired) => {
                if let Page::OpenFile(p) = &mut self.page {
                    p.needs_password = true;
                }
                self.error = "This file is password protected. Enter the password it was saved with.".into();
                self.refresh();
            }
            Err(e) => {
                self.error = e.to_string();
                self.refresh();
            }
        }
    }
}

// ───────────────────────────── New PC, options and review ─────────────────────────────

const POLICIES: [ConflictPolicy; 4] =
    [ConflictPolicy::KeepBoth, ConflictPolicy::OverwriteIfNewer, ConflictPolicy::Overwrite, ConflictPolicy::Skip];

struct UserChoice {
    sid: String,
    text: String,
    count: String,
    /// 0: don't move; n: the target user n-1.
    selected: usize,
}

pub struct Options {
    users: Vec<UserChoice>,
    user_options: ModelRc<SharedString>,
    conflict: usize,
    conflicts: Vec<Choice>,
    folders: Vec<(String, String)>,
    restore_point: bool,
    close_apps: bool,
    dry_run: bool,
}

impl Options {
    fn new(flow: &mut Flow) -> Self {
        let inventory = flow.inventory();
        flow.target_users = user_profiles::enumerate();
        let targets = &flow.target_users;
        let selection = &flow.selection;

        let mut options = vec!["Don't move this person's things".to_string()];
        options.extend(targets.iter().map(|u| {
            if u.is_interactive_user { format!("{} (signed in now)", u.account_name) } else { u.account_name.clone() }
        }));
        let users = inventory
            .users
            .iter()
            .filter_map(|user| {
                let count = inventory
                    .items
                    .iter()
                    .filter(|i| i.user_sid.as_deref() == Some(user.sid.as_str()) && selection.contains(&i.id))
                    .count();
                if count == 0 {
                    return None;
                }
                let suggested = user_profiles::suggest_mapping(user, targets);
                let selected = suggested.and_then(|s| targets.iter().position(|t| t.sid == s.sid)).map_or(0, |i| i + 1);
                Some(UserChoice {
                    sid: user.sid.clone(),
                    text: format!("{} on the old PC", user.account_name),
                    count: format::count(count as i64, "item"),
                    selected,
                })
            })
            .collect();

        let source = &inventory.machine.computer_name;
        let choice = |title: &str, description: String| Choice { title: title.into(), description: description.into() };
        let conflicts = vec![
            choice(
                "Keep both",
                format!(
                    "Keep the file on this PC and save the incoming one next to it as \"name (from {source})\". Nothing is lost."
                ),
            ),
            choice(
                "Keep the newer one",
                "Replace a file here only if the old PC's copy was changed more recently.".into(),
            ),
            choice("Replace with the old PC's", "Always use the old PC's file. The one here is kept for undo.".into()),
            choice("Keep this PC's", "Leave files that already exist here alone.".into()),
        ];

        let drives = system_info::drives();
        let folders = inventory
            .items
            .iter()
            .filter(|i| i.migrator_id == "folders" && selection.contains(&i.id))
            .filter_map(|i| i.prop("path"))
            .map(|source| {
                (source.to_string(), folders::default_target(source, &drives, &inventory.machine.computer_name))
            })
            .collect();

        Options {
            users,
            user_options: strings(options),
            conflict: 0,
            conflicts,
            folders,
            restore_point: elevation::is_administrator(),
            close_apps: false,
            dry_run: false,
        }
    }

    fn render(&self, w: &Wizard) {
        let users = self
            .users
            .iter()
            .map(|u| UserRow {
                source_text: u.text.as_str().into(),
                count_text: u.count.as_str().into(),
                options: self.user_options.clone(),
                selected: u.selected as i32,
            })
            .collect();
        sync(w.get_users(), users, |m| w.set_users(m));
        sync(w.get_conflicts(), self.conflicts.clone(), |m| w.set_conflicts(m));
        w.set_conflict_index(self.conflict as i32);
        let folders = self
            .folders
            .iter()
            .map(|(source, target)| FolderRow { source: source.as_str().into(), target: target.as_str().into() })
            .collect();
        sync(w.get_folders(), folders, |m| w.set_folders(m));
        w.set_restore_point(self.restore_point);
        w.set_close_apps(self.close_apps);
        w.set_dry_run(self.dry_run);
    }
}

impl State {
    fn options_next(&mut self) {
        let Page::Options(p) = &self.page else { return };
        let mut options = RestoreOptions {
            conflicts: POLICIES[p.conflict],
            create_restore_point: p.restore_point && elevation::is_administrator(),
            close_running_apps: p.close_apps,
            dry_run: p.dry_run,
            ..RestoreOptions::default()
        };
        for user in &p.users {
            if let Some(target) = user.selected.checked_sub(1).and_then(|i| self.flow.target_users.get(i)) {
                options.user_map.insert(user.sid.clone(), target.sid.clone());
            }
        }
        for (source, target) in &p.folders {
            if !source.eq_ignore_ascii_case(target) {
                options.folder_map.insert(source.clone(), target.trim());
            }
        }
        self.flow.restore_options = options;
        let summary = Summary::new(&self.flow);
        self.navigate(Page::Summary(summary), true);
    }
}

pub struct Summary {
    lines: Vec<SummaryLine>,
    total: String,
    mappings: Vec<String>,
    apps: usize,
    issues: Vec<PreflightIssue>,
    running: Vec<String>,
}

impl Summary {
    fn new(flow: &Flow) -> Self {
        let inventory = flow.inventory();
        let selection = &flow.selection;
        let selected: Vec<&InventoryItem> = inventory.items.iter().filter(|i| selection.contains(&i.id)).collect();
        let size = |items: &[&InventoryItem]| -> i64 { items.iter().map(|i| effective_size(i, selection)).sum() };

        let mut categories: Vec<MigrationCategory> = selected.iter().map(|i| i.category).collect();
        categories.sort();
        categories.dedup();
        let lines = categories
            .into_iter()
            .map(|category| {
                let items: Vec<&InventoryItem> = selected.iter().copied().filter(|i| i.category == category).collect();
                SummaryLine {
                    name: category.display_name().into(),
                    count: format::count(items.len() as i64, "item").into(),
                    size: format::bytes(size(&items)).into(),
                }
            })
            .collect();
        let total = format!("{} · {}", format::count(selected.len() as i64, "item"), format::bytes(size(&selected)));
        let map = &flow.restore_options.user_map;
        let mappings = inventory
            .users
            .iter()
            .filter_map(|u| {
                let target = map.get(&u.sid)?;
                let name = flow
                    .target_users
                    .iter()
                    .find(|t| t.sid.eq_ignore_ascii_case(target))
                    .map_or("", |t| &t.account_name);
                Some(format!("{} → {name}", u.account_name))
            })
            .collect();
        let apps = selected
            .iter()
            .filter(|i| i.migrator_id == "apps" && selection.mode_for(i) == Some(item_modes::WINGET))
            .count();
        let mut summary = Summary { lines, total, mappings, apps, issues: Vec::new(), running: Vec::new() };
        summary.check(flow);
        summary
    }

    /// Anything that would get in the way: space, rights, open programs.
    fn check(&mut self, flow: &Flow) {
        let inventory = flow.inventory();
        self.issues = for_restore(&inventory, &flow.selection, &flow.restore_options, &flow.target_users);
        let selected: Vec<&InventoryItem> = inventory.items.iter().filter(|i| flow.selection.contains(&i.id)).collect();
        self.running = blocking_processes(&selected);
    }

    fn chrome(&self, flow: &Flow) -> Chrome {
        let dry_run = flow.restore_options.dry_run;
        Chrome {
            next_text: if dry_run { "Start dry run" } else { "Start moving" }.into(),
            can_next: !self.issues.iter().any(|i| i.blocking),
            ..if dry_run {
                Chrome::new(
                    "Ready for a dry run",
                    "Nothing will be changed: Ferry goes through everything and reports what it would do.",
                    "Review",
                )
            } else {
                Chrome::new(
                    "Ready to move",
                    format!("From {} to this PC. Every change is recorded so it can be undone.", flow.source_name()),
                    "Review",
                )
            }
        }
    }

    fn render(&self, w: &Wizard) {
        sync(w.get_summary_lines(), self.lines.clone(), |m| w.set_summary_lines(m));
        w.set_summary_total(self.total.as_str().into());
        sync(w.get_mappings(), self.mappings.iter().map(|s| SharedString::from(s.as_str())).collect(), |m| {
            w.set_mappings(m)
        });
        let apps = if self.apps > 0 {
            format!(
                "{} will be downloaded and installed with winget while your files copy.",
                format::count(self.apps as i64, "program")
            )
        } else {
            String::new()
        };
        w.set_apps_text(apps.into());
        issues_model(w, &self.issues);
        w.set_has_running_apps(!self.running.is_empty());
    }
}

impl State {
    fn close_running_apps(&mut self) {
        let Page::Summary(p) = &self.page else { return };
        let processes = p.running.clone();
        let token = self.flow.token();
        let generation = self.generation;
        self.busy = true;
        spawn("ferry-close-apps", move || {
            for process in &processes {
                if let Err(e) = running_apps::close(process, &token) {
                    log::warn(format!("Could not close {process}: {e}"));
                }
            }
            post_if(generation, |s| {
                s.busy = false;
                let flow = &s.flow;
                if let Page::Summary(p) = &mut s.page {
                    p.check(flow);
                }
                s.refresh();
            });
        });
        self.refresh();
    }

    fn summary_next(&mut self) {
        let options = self.flow.restore_options.clone();
        let (title, subtitle) = if options.dry_run {
            ("Checking what would move", "Nothing is being changed.")
        } else {
            ("Moving your stuff", "Keep this PC on. You can use it meanwhile, but leave the apps being moved closed.")
        };
        let inventory = self.flow.inventory();
        let selection = self.flow.selection.clone();
        let job: Job = if let Some(session) = self.flow.receiver_session.take() {
            let capture = self.flow.capture_options.clone();
            Box::new(move |ctx: &JobContext| {
                session
                    .restore(&engine(), &selection, &capture, &options, Some(ctx.progress.clone()), &ctx.cancel)
                    .map(|report| (report, None))
            })
        } else {
            let Some(path) = self.flow.package_path.clone() else { return };
            let password = self.flow.password.clone();
            Box::new(move |ctx: &JobContext| {
                let mut reader = PackageReader::open_file(&path, password.as_deref())?;
                reader.read_manifest()?;
                let mut report = engine().restore(
                    &mut reader,
                    &inventory,
                    &selection,
                    &options,
                    Some(ctx.progress.clone()),
                    &ctx.cancel,
                )?;
                report.package_path = Some(path.to_string_lossy().into_owned());
                Ok((report, None))
            })
        };
        self.navigate(Page::Progress(Progress::new(title, subtitle, "Move", OperationKind::Restore, job)), false);
    }
}

// ───────────────────────────── Progress ─────────────────────────────

/// The work a progress page runs on its own thread: the main report, and the other PC's when there is one.
pub type Job = Box<dyn FnOnce(&JobContext) -> ferry_core::Result<(MigrationReport, Option<MigrationReport>)> + Send>;

pub struct JobContext {
    pub progress: ProgressSink,
    pub cancel: CancelToken,
    /// The progress page's generation, for posting updates (the sender's stages) back to it.
    pub generation: u64,
}

pub struct Progress {
    title: String,
    subtitle: String,
    step: &'static str,
    kind: OperationKind,
    /// Sending over the network: where it is, and to which PC.
    stage: Option<SenderStage>,
    target: String,
    job: Option<Job>,
    copy_report_to: Option<PathBuf>,
    latest: Arc<Mutex<Option<MigrationProgress>>>,
    last: Option<MigrationProgress>,
    started: Instant,
    running: bool,
    stopping: bool,
    token: Option<CancelToken>,
    rate_bytes: i64,
    rate_time: Duration,
    bytes_per_second: f64,
    timer: Option<slint::Timer>,
}

impl Progress {
    fn new(title: &str, subtitle: &str, step: &'static str, kind: OperationKind, job: Job) -> Self {
        Progress {
            title: title.into(),
            subtitle: subtitle.into(),
            step,
            kind,
            stage: None,
            target: String::new(),
            job: Some(job),
            copy_report_to: None,
            latest: Arc::default(),
            last: None,
            started: Instant::now(),
            running: false,
            stopping: false,
            token: None,
            rate_bytes: 0,
            rate_time: Duration::ZERO,
            bytes_per_second: 0.0,
            timer: None,
        }
    }

    fn sender(target: String, job: Job) -> Self {
        Progress {
            stage: Some(SenderStage::Scanning),
            target,
            ..Progress::new("", "", "Scan", OperationKind::Capture, job)
        }
    }

    fn enter(&mut self, flow: &mut Flow, generation: u64) {
        let Some(job) = self.job.take() else { return };
        let token = flow.token();
        self.token = Some(token.clone());
        self.running = true;
        self.started = Instant::now();
        let latest = self.latest.clone();
        let progress: ProgressSink = Arc::new(move |p: &MigrationProgress| {
            *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(p.clone());
        });
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(250), || {
            app::with(|s| s.progress_tick());
        });
        self.timer = Some(timer);

        let kind = self.kind;
        let copy_report_to = self.copy_report_to.clone();
        // A restore being stopped still records how far it got for undo, so let it finish when Ferry closes.
        app::spawn_critical("ferry-migrate", move || {
            let context = JobContext { progress, cancel: token, generation };
            let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| job(&context)));
            let (report, remote) = match outcome {
                Ok(Ok(reports)) => reports,
                Ok(Err(Error::Cancelled)) => (stopped_report(kind, true, None), None),
                Ok(Err(e)) => {
                    log::error_with("Migration step failed", &e);
                    (stopped_report(kind, false, Some(e.to_string())), None)
                }
                Err(panic) => {
                    let text = panic
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "unknown error".into());
                    log::error(format!("Migration step crashed: {text}"));
                    (stopped_report(kind, false, Some(format!("Something went wrong: {text}"))), None)
                }
            };
            let path = save_report(&report, copy_report_to.as_deref());
            let remote_path = remote.as_ref().and_then(|r| save_report(r, None));
            post_if(generation, move |s| {
                s.navigate(Page::Done(Done { report, report_path: path, remote, remote_path }), false);
            });
        });
    }

    fn leave(&mut self) {
        self.timer = None;
        cancel(&self.token);
    }

    fn stop(&mut self) {
        self.stopping = true;
        cancel(&self.token);
    }

    fn set_stage(&mut self, stage: SenderStage) {
        self.stage = Some(stage);
        if stage != SenderStage::Sending {
            self.last = None;
            self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
            self.bytes_per_second = 0.0;
            self.rate_bytes = 0;
            self.rate_time = Duration::ZERO;
        }
    }

    fn chrome(&self) -> Chrome {
        let (title, subtitle, step) = match self.stage {
            None => (self.title.clone(), self.subtitle.clone(), self.step),
            Some(SenderStage::Scanning) => (
                "Looking at this PC".into(),
                "Finding your files, settings and programs. This can take a few minutes.".into(),
                "Scan",
            ),
            Some(SenderStage::WaitingForChoices) => (
                format!("Choose what to move on {}", self.target),
                "Your stuff is listed on the new PC. Pick what to bring over there; this PC waits.".into(),
                "Choose on new PC",
            ),
            Some(SenderStage::Sending) => (
                format!("Moving your stuff to {}", self.target),
                "Keep both PCs on and connected. You can keep using this one.".into(),
                "Move",
            ),
            Some(SenderStage::WaitingForNewPc) => (
                "Finishing up on the new PC".into(),
                "Everything has been sent. The new PC is reinstalling programs and finishing settings.".into(),
                "Move",
            ),
            Some(SenderStage::Done) => ("Done".into(), String::new(), "Done"),
        };
        Chrome {
            show_back: false,
            show_stop: true,
            can_stop: self.running && !self.stopping,
            ..Chrome::new(title, subtitle, step).without_next()
        }
    }

    /// Takes the newest progress from the worker and updates the transfer rate.
    fn tick(&mut self) {
        let latest = self.latest.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(p) = latest else { return };
        let now = self.started.elapsed();
        if now.saturating_sub(self.rate_time) > Duration::from_secs(1) {
            let instant = (p.bytes_done - self.rate_bytes) as f64 / (now - self.rate_time).as_secs_f64();
            if self.rate_time > Duration::ZERO && instant >= 0.0 {
                self.bytes_per_second =
                    if self.bytes_per_second == 0.0 { instant } else { self.bytes_per_second * 0.75 + instant * 0.25 };
            }
            self.rate_bytes = p.bytes_done;
            self.rate_time = now;
        }
        self.last = Some(p);
    }

    fn render(&self, w: &Wizard) {
        let p = self.last.as_ref();
        w.set_phase(p.map_or("Getting ready", |p| p.phase.as_str()).into());
        let fraction = p.and_then(|p| p.fraction());
        w.set_indeterminate(fraction.is_none() || self.stage.is_some_and(|s| s != SenderStage::Sending));
        w.set_progress(fraction.unwrap_or(0.0) as f32);
        let bytes = match p {
            Some(p) if p.bytes_total > 0 => {
                format!("{} of {}", format::bytes(p.bytes_done), format::bytes(p.bytes_total))
            }
            _ => String::new(),
        };
        w.set_bytes_text(bytes.into());
        let speed = if self.bytes_per_second > 1024.0 {
            format!("{}/s", format::bytes(self.bytes_per_second as i64))
        } else {
            String::new()
        };
        let eta = match p {
            Some(p)
                if p.bytes_total > 0 && self.bytes_per_second >= 1024.0 && self.started.elapsed().as_secs() >= 5 =>
            {
                let seconds = (p.bytes_total - p.bytes_done) as f64 / self.bytes_per_second;
                if seconds > 0.0 && seconds < 360_000.0 {
                    format!("About {} left", format::duration(seconds))
                } else {
                    String::new()
                }
            }
            _ => String::new(),
        };
        w.set_speed_text(format!("{speed}   {eta}").trim().into());
        w.set_current_item(p.and_then(|p| p.current_item.as_deref()).unwrap_or_default().into());
        w.set_current_detail(p.and_then(|p| p.current_detail.as_deref()).unwrap_or_default().into());
        w.set_elapsed_text(format!("{} so far", format::duration(self.started.elapsed().as_secs_f64())).into());
    }
}

fn stopped_report(kind: OperationKind, cancelled: bool, error: Option<String>) -> MigrationReport {
    let mut report = MigrationReport::new(kind);
    report.cancelled = cancelled;
    report.fatal_error = error;
    report.finished_utc = Timestamp::now();
    report.log_path = log::file_path().map(|p| p.to_string_lossy().into_owned());
    report
}

fn save_report(report: &MigrationReport, copy_to: Option<&Path>) -> Option<PathBuf> {
    match reporting::save(report, copy_to) {
        Ok(path) => Some(path),
        Err(e) => {
            log::warn(format!("Could not save the report: {e}"));
            None
        }
    }
}

// ───────────────────────────── Done ─────────────────────────────

pub struct Done {
    report: MigrationReport,
    report_path: Option<PathBuf>,
    remote: Option<MigrationReport>,
    remote_path: Option<PathBuf>,
}

impl Done {
    /// The report the user cares about: the new PC's when sending over the network.
    fn shown(&self) -> &MigrationReport {
        self.remote.as_ref().unwrap_or(&self.report)
    }

    fn can_undo(&self) -> bool {
        self.report.undo_id.is_some() && self.report.kind == OperationKind::Restore
    }

    fn package(&self) -> Option<PathBuf> {
        self.report.package_path.as_ref().map(PathBuf::from).filter(|p| p.is_file())
    }

    fn path_for(&self, name: &str) -> Option<PathBuf> {
        match name {
            "report" => self.report_path.clone(),
            "remote-report" => self.remote_path.clone(),
            "show-file" => self.package(),
            _ => None,
        }
    }

    fn chrome(&self) -> Chrome {
        let report = &self.report;
        let title = if report.cancelled {
            "Stopped"
        } else if report.fatal_error.is_some() {
            "The migration stopped"
        } else if self.shown().has_failures() {
            "Done, but some things couldn't be moved"
        } else if report.kind == OperationKind::Undo {
            "Undone"
        } else if self.shown().dry_run {
            "Dry run finished"
        } else {
            "All done"
        };
        Chrome { show_back: false, ..Chrome::new(title, self.subtitle(), "Done").without_next() }
    }

    fn subtitle(&self) -> String {
        let report = &self.report;
        if report.cancelled {
            return if report.kind == OperationKind::Restore {
                "What was moved so far stays, and can be undone.".into()
            } else {
                "Nothing more was copied.".into()
            };
        }
        if let Some(error) = &report.fatal_error {
            return error.clone();
        }
        let shown = self.shown();
        if report.kind == OperationKind::Restore && shown.total_files() == 0 && shown.total_skipped() > 0 {
            let files = format::count(shown.total_skipped() as i64, "file");
            return if report.dry_run {
                format!("Nothing was changed. Everything selected ({files}) is already on this PC.")
            } else {
                format!("Everything selected ({files}) was already on this PC, so nothing needed copying.")
            };
        }
        let what = if report.kind == OperationKind::Undo {
            format!("{} reversed", format::count(shown.total_files() as i64, "change"))
        } else {
            format!(
                "{} and settings, {}",
                format::count(shown.total_files() as i64, "file"),
                format::bytes(shown.total_bytes())
            )
        };
        let machine = |m: &Option<ferry_core::model::MachineInfo>| {
            m.as_ref().map(|m| m.computer_name.clone()).unwrap_or_default()
        };
        match report.kind {
            OperationKind::Capture if self.remote.is_none() && report.package_path.is_some() => {
                let file = report
                    .package_path
                    .as_deref()
                    .map(Path::new)
                    .and_then(Path::file_name)
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                format!(
                    "{what} saved to {file}. Take it to the new PC, open Ferry there and choose \"This is my new PC\" → \"From a migration file\"."
                )
            }
            // Sent over the network, and the new PC only did a dry run.
            OperationKind::Capture if shown.dry_run => {
                format!("Nothing was changed on {}. {what} would be moved.", machine(&report.target))
            }
            OperationKind::Capture => format!("{what} moved to {}.", machine(&report.target)),
            OperationKind::Restore if report.dry_run => format!("Nothing was changed. {what} would be moved."),
            OperationKind::Restore => {
                format!("{what} moved from {}. Sign out and back in to see everything.", machine(&report.source))
            }
            _ => what,
        }
    }

    fn render(&self, w: &Wizard) {
        let shown = self.shown();
        sync(w.get_manual_steps(), shown.manual_steps.iter().map(|s| SharedString::from(s.as_str())).collect(), |m| {
            w.set_manual_steps(m)
        });
        sync(
            w.get_programs_not_moved(),
            shown.programs_not_moved.iter().map(|s| SharedString::from(s.as_str())).collect(),
            |m| w.set_programs_not_moved(m),
        );
        w.set_programs_title(format!("Programs that weren't reinstalled ({})", shown.programs_not_moved.len()).into());
        let problems = shown
            .items
            .iter()
            .filter(|i| i.status == ItemStatus::Failed)
            .map(|i| Problem {
                name: i.name.as_str().into(),
                group: i.group.as_str().into(),
                message: i
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.level == MessageLevel::Error)
                    .map_or("Failed", |m| m.text.as_str())
                    .into(),
            })
            .collect();
        sync(w.get_problems(), problems, |m| w.set_problems(m));
        let notes = self
            .report
            .notes
            .iter()
            .chain(self.remote.iter().flat_map(|r| r.notes.iter()))
            .map(|s| SharedString::from(s.as_str()))
            .collect();
        sync(w.get_notes(), notes, |m| w.set_notes(m));
        w.set_has_report(self.report_path.is_some());
        w.set_has_remote_report(self.remote_path.is_some());
        w.set_has_file(self.package().is_some());
        w.set_can_undo(self.can_undo());
    }
}

// ───────────────────────────── Undo ─────────────────────────────

pub struct Undo {
    infos: Vec<UndoInfo>,
    selected: Option<usize>,
}

impl Undo {
    fn load(preselect: Option<&str>) -> Self {
        let infos = rollback::list();
        let selected = preselect
            .and_then(|id| infos.iter().position(|i| i.id.eq_ignore_ascii_case(id)))
            .or_else(|| infos.iter().position(|i| i.status != UndoStatus::Undone));
        Undo { infos, selected }
    }

    fn selected_info(&self) -> Option<&UndoInfo> {
        self.selected.and_then(|i| self.infos.get(i))
    }

    fn chrome(&self) -> Chrome {
        Chrome {
            next_text: "Undo".into(),
            can_next: self.selected_info().is_some_and(|i| i.status != UndoStatus::Undone),
            ..Chrome::new(
                "Undo a migration",
                "Puts this PC back the way it was before: files Ferry added are removed, and replaced files and settings come back.",
                "Choose",
            )
        }
    }

    fn render(&self, w: &Wizard) {
        let rows = self
            .infos
            .iter()
            .map(|info| {
                let status = match info.status {
                    UndoStatus::Completed => "finished".to_string(),
                    UndoStatus::Cancelled => "stopped part-way".into(),
                    UndoStatus::Failed => "stopped by an error".into(),
                    UndoStatus::InProgress => "didn't finish".into(),
                    UndoStatus::Undone => {
                        format!("undone {}", info.undone_utc.map(system_time::format_local).unwrap_or_default())
                    }
                    UndoStatus::PartiallyUndone => "partly undone".into(),
                };
                UndoRow {
                    title: info.title().into(),
                    details: format!(
                        "{} · for {} · {status}",
                        format::count(info.change_count as i64, "change"),
                        info.target_users.join(", ")
                    )
                    .into(),
                    can_undo: info.status != UndoStatus::Undone,
                }
            })
            .collect();
        sync(w.get_undo_rows(), rows, |m| w.set_undo_rows(m));
        w.set_undo_index(self.selected.map_or(-1, |i| i as i32));
    }
}

impl State {
    fn undo_next(&mut self) {
        let Page::Undo(p) = &self.page else { return };
        let Some(info) = p.selected_info() else { return };
        let id = info.id.clone();
        let job: Job = Box::new(move |ctx: &JobContext| {
            let sink = ctx.progress.clone();
            let progress = move |p: MigrationProgress| sink(&p);
            rollback::undo(&id, Some(&progress), &ctx.cancel).map(|report| (report, None))
        });
        self.navigate(
            Page::Progress(Progress::new(
                "Undoing the migration",
                "Reversing each change, newest first.",
                "Undo",
                OperationKind::Undo,
                job,
            )),
            false,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_with_and_without_ports() {
        assert_eq!(parse_address("newpc"), ("newpc".to_string(), TRANSFER_PORT));
        assert_eq!(parse_address("10.0.0.5:5000"), ("10.0.0.5".to_string(), 5000));
        assert_eq!(parse_address("fe80::1"), ("fe80::1".to_string(), TRANSFER_PORT));
    }

    #[test]
    fn file_paths_windows_would_refuse() {
        assert!(full_path("").is_none());
        assert!(full_path(r"C:\a|b.ferry").is_none());
        assert!(full_path(r"C:\a\b:c.ferry").is_none());
        assert!(full_path(r"E:\Ferry\PC 2026-12-07.ferry").is_some());
        assert!(full_path(r"\\?\C:\long\path.ferry").is_some());
    }

    #[test]
    fn titles_mid_sentence_keep_the_pc_name() {
        assert_eq!(lower_first("From OLD-PC on 2026-12-07 10:17"), "from OLD-PC on 2026-12-07 10:17");
        assert_eq!(lower_first(""), "");
    }

    #[test]
    fn old_pc_says_when_the_new_pc_only_did_a_dry_run() {
        let mut sent = MigrationReport::new(OperationKind::Capture);
        sent.target = Some(ferry_core::model::MachineInfo { computer_name: "NEWPC".into(), ..Default::default() });
        let mut restored = MigrationReport::new(OperationKind::Restore);
        restored.dry_run = true;
        let done = Done { report: sent.clone(), report_path: None, remote: Some(restored), remote_path: None };
        let chrome = done.chrome();
        assert_eq!(chrome.title, "Dry run finished");
        assert!(chrome.subtitle.starts_with("Nothing was changed on NEWPC."), "{}", chrome.subtitle);

        let done = Done {
            report: sent,
            report_path: None,
            remote: Some(MigrationReport::new(OperationKind::Restore)),
            remote_path: None,
        };
        assert_eq!(done.chrome().title, "All done");
        assert!(done.chrome().subtitle.ends_with("moved to NEWPC."));
    }
}
