//! The wizard's state on the UI thread: the page shown, the pages Back returns to, and what this run through the
//! wizard has collected (the flow). Worker threads hand results back with [`post_if`], which drops them when the
//! user has moved on in the meantime.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ferry_core::CancelToken;
use ferry_core::infrastructure::{elevation, log, system_info};
use ferry_core::model::{CaptureOptions, Inventory, RestoreOptions, ScanOptions, Selection, UserProfileInfo};
use ferry_core::transport::{ReceiverSession, SenderSession};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::pages::Page;
use crate::{AppWindow, Step, TreeRow, Wizard};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlowKind {
    None,
    SendNetwork,
    SendFile,
    ReceiveNetwork,
    ReceiveFile,
    Undo,
}

fn steps_for(kind: FlowKind) -> &'static [&'static str] {
    match kind {
        FlowKind::SendNetwork => &["Start", "Connect", "Scan", "Choose on new PC", "Move", "Done"],
        FlowKind::SendFile => &["Start", "Scan", "Choose", "Save", "Move", "Done"],
        FlowKind::ReceiveNetwork => &["Start", "Connect", "Choose", "Options", "Review", "Move", "Done"],
        FlowKind::ReceiveFile => &["Start", "Open file", "Choose", "Options", "Review", "Move", "Done"],
        FlowKind::Undo => &["Start", "Choose", "Undo", "Done"],
        FlowKind::None => &["Start"],
    }
}

/// Everything one run through the wizard collects, from the first choice to the report.
pub struct Flow {
    pub kind: FlowKind,
    pub inventory: Option<Arc<Inventory>>,
    pub selection: Selection,
    pub scan_options: ScanOptions,
    pub capture_options: CaptureOptions,
    pub restore_options: RestoreOptions,
    pub target_users: Vec<UserProfileInfo>,
    pub package_path: Option<PathBuf>,
    pub password: Option<String>,
    /// The paired old PC, from connecting until the restore starts (which takes it).
    pub receiver_session: Option<ReceiverSession>,
    pub sender_session: Option<SenderSession>,
    tokens: Vec<CancelToken>,
}

impl Flow {
    fn new() -> Self {
        Flow {
            kind: FlowKind::None,
            inventory: None,
            selection: Selection::default(),
            scan_options: ScanOptions::default(),
            capture_options: CaptureOptions::default(),
            restore_options: RestoreOptions::default(),
            target_users: Vec::new(),
            package_path: None,
            password: None,
            receiver_session: None,
            sender_session: None,
            tokens: Vec::new(),
        }
    }

    /// A token cancelled when this flow ends (Home, or closing Ferry).
    pub fn token(&mut self) -> CancelToken {
        let token = CancelToken::new();
        self.tokens.push(token.clone());
        token
    }

    fn cancel(&self) {
        for token in &self.tokens {
            token.cancel();
        }
    }

    pub fn inventory(&self) -> Arc<Inventory> {
        self.inventory.clone().unwrap_or_default()
    }

    pub fn source_name(&self) -> String {
        self.inventory.as_ref().map_or_else(|| "your old PC".into(), |i| i.machine.computer_name.clone())
    }
}

impl Drop for Flow {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// What the window frame shows for a page.
pub struct Chrome {
    pub title: String,
    pub subtitle: String,
    pub step: &'static str,
    pub next_text: String,
    pub show_next: bool,
    pub show_back: bool,
    pub show_stop: bool,
    pub can_next: bool,
    pub can_stop: bool,
}

impl Chrome {
    pub fn new(title: impl Into<String>, subtitle: impl Into<String>, step: &'static str) -> Self {
        Chrome {
            title: title.into(),
            subtitle: subtitle.into(),
            step,
            next_text: "Next".into(),
            show_next: true,
            show_back: true,
            show_stop: false,
            can_next: true,
            can_stop: true,
        }
    }

    /// A page with no Next button (choices are made by clicking cards, or the page moves on by itself).
    pub fn without_next(mut self) -> Self {
        self.show_next = false;
        self
    }
}

pub struct State {
    pub flow: Flow,
    pub page: Page,
    history: Vec<Page>,
    /// Changes on every page change; results for an older generation are dropped.
    pub generation: u64,
    pub error: String,
    pub busy: bool,
    pub tree: Rc<VecModel<TreeRow>>,
}

impl State {
    pub fn navigate(&mut self, page: Page, remember: bool) {
        let mut old = std::mem::replace(&mut self.page, page);
        old.leave();
        if remember {
            self.history.push(old);
        }
        self.entered();
    }

    pub fn go_back(&mut self) {
        if let Some(previous) = self.history.pop() {
            let mut old = std::mem::replace(&mut self.page, previous);
            old.leave();
            self.entered();
        }
    }

    /// Back to the start with a fresh flow. The old one is closed on a worker thread (network sessions).
    pub fn go_home(&mut self) {
        self.page.leave();
        self.history.clear();
        let old = std::mem::replace(&mut self.flow, Flow::new());
        old.cancel();
        let _ = std::thread::Builder::new().name("ferry-close-flow".into()).spawn(move || drop(old));
        self.page = Page::Home;
        self.entered();
    }

    pub fn start_flow(&mut self, kind: FlowKind) {
        self.flow.kind = kind;
    }

    fn entered(&mut self) {
        self.generation += 1;
        self.error.clear();
        self.busy = false;
        let generation = self.generation;
        self.page.enter(&mut self.flow, generation);
        self.refresh();
    }

    pub fn is_working(&self) -> bool {
        self.page.is_working()
    }

    /// Pushes the current page and the window frame to the UI.
    pub fn refresh(&mut self) {
        let Some(window) = window() else { return };
        let w = window.global::<Wizard>();
        let chrome = self.page.chrome(&self.flow, self.busy);
        w.set_page(self.page.kind());
        w.set_title(chrome.title.into());
        w.set_subtitle(chrome.subtitle.into());
        w.set_error(self.error.as_str().into());
        w.set_busy(self.busy);
        w.set_show_back(chrome.show_back);
        w.set_show_next(chrome.show_next);
        w.set_show_stop(chrome.show_stop);
        w.set_next_enabled(chrome.can_next);
        w.set_stop_enabled(chrome.can_stop);
        w.set_next_text(chrome.next_text.into());

        let names = steps_for(self.flow.kind);
        let current = names.iter().position(|n| *n == chrome.step);
        let steps: Vec<Step> = names
            .iter()
            .enumerate()
            .map(|(i, name)| Step {
                name: (*name).into(),
                state: match current {
                    Some(c) if i < c => 0,
                    Some(c) if i == c => 1,
                    _ => 2,
                },
            })
            .collect();
        sync(w.get_steps(), steps, |m| w.set_steps(m));

        self.page.render(&w, &self.tree);
    }
}

pub fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

pub fn strings<S: AsRef<str>>(items: impl IntoIterator<Item = S>) -> ModelRc<SharedString> {
    model(items.into_iter().map(|s| SharedString::from(s.as_ref())).collect())
}

/// Replaces the rows of a model, touching only the rows that changed when the count is the same (keeps the
/// scroll position and the open drop-downs of a list).
pub fn update_rows<T: Clone + PartialEq + 'static>(target: &VecModel<T>, rows: Vec<T>) {
    if target.row_count() != rows.len() {
        target.set_vec(rows);
        return;
    }
    for (i, row) in rows.into_iter().enumerate() {
        if target.row_data(i).as_ref() != Some(&row) {
            target.set_row_data(i, row);
        }
    }
}

/// Gives a list property new rows: in place when it already holds a model made here, so lists showing it
/// keep their scroll position and only redraw rows that changed.
pub fn sync<T: Clone + PartialEq + 'static>(current: ModelRc<T>, rows: Vec<T>, set: impl FnOnce(ModelRc<T>)) {
    match current.as_any().downcast_ref::<VecModel<T>>() {
        Some(existing) => update_rows(existing, rows),
        None => set(model(rows)),
    }
}

// ───────────────────────────── The UI thread's globals ─────────────────────────────

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    static WINDOW: RefCell<Option<AppWindow>> = const { RefCell::new(None) };
}

pub fn window() -> Option<AppWindow> {
    WINDOW.with(|w| w.borrow().as_ref().map(|w| w.clone_strong()))
}

/// Runs `f` on the state. None if the state is gone (shutting down) or already in use further up the stack.
pub fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|cell| match cell.try_borrow_mut() {
        Ok(mut state) => state.as_mut().map(f),
        Err(_) => {
            log::debug("Ignored a UI event that arrived while another was being handled");
            None
        }
    })
}

/// Runs `f` on the UI thread.
pub fn post(f: impl FnOnce(&mut State) + Send + 'static) {
    let _ = slint::invoke_from_event_loop(move || {
        with(f);
    });
}

/// Runs `f` on the UI thread if the page that asked for it is still showing.
pub fn post_if(generation: u64, f: impl FnOnce(&mut State) + Send + 'static) {
    post(move |state| {
        if state.generation == generation {
            f(state);
        }
    });
}

/// Calls `f` at most every `interval` (for progress from busy worker threads).
pub fn throttled<T: ?Sized>(interval: Duration, f: impl Fn(&T) + Send + Sync + 'static) -> impl Fn(&T) + Send + Sync {
    let last: Mutex<Option<Instant>> = Mutex::new(None);
    move |value: &T| {
        let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_none_or(|t| t.elapsed() >= interval) {
            *last = Some(Instant::now());
            drop(last);
            f(value);
        }
    }
}

/// Threads that must finish before Ferry exits (they close the firewall opening).
static CRITICAL: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

pub fn spawn_critical(name: &str, f: impl FnOnce() + Send + 'static) {
    match std::thread::Builder::new().name(name.into()).spawn(f) {
        Ok(handle) => {
            let mut list = CRITICAL.lock().unwrap_or_else(|e| e.into_inner());
            list.retain(|h| !h.is_finished());
            list.push(handle);
        }
        Err(e) => log::error(format!("Could not start a worker thread: {e}")),
    }
}

pub fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = std::thread::Builder::new().name(name.into()).spawn(f) {
        log::error(format!("Could not start a worker thread: {e}"));
    }
}

pub fn install(window: &AppWindow) {
    let w = window.global::<Wizard>();
    let machine = system_info::collect();
    w.set_machine_text(format!("{} · {} · {}", machine.computer_name, machine.os_summary(), machine.join_type).into());
    w.set_is_admin(elevation::is_administrator());
    w.set_version_text(format!("Version {}", system_info::app_version()).into());
    let tree = Rc::new(VecModel::default());
    w.set_tree(ModelRc::from(tree.clone()));

    WINDOW.with(|cell| *cell.borrow_mut() = Some(window.clone_strong()));
    let mut state = State {
        flow: Flow::new(),
        page: Page::Home,
        history: Vec::new(),
        generation: 0,
        error: String::new(),
        busy: false,
        tree,
    };
    state.entered();
    STATE.with(|cell| *cell.borrow_mut() = Some(state));
}

/// Ends the flow (closing connections and the firewall opening) and waits briefly for workers that clean up.
pub fn shutdown() {
    let state = STATE.with(|cell| cell.borrow_mut().take());
    if let Some(mut state) = state {
        state.page.leave();
        state.flow.cancel();
        drop(state);
    }
    let handles = std::mem::take(&mut *CRITICAL.lock().unwrap_or_else(|e| e.into_inner()));
    let deadline = Instant::now() + Duration::from_secs(8);
    for handle in handles {
        while !handle.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if handle.is_finished() {
            let _ = handle.join();
        }
    }
    WINDOW.with(|cell| cell.borrow_mut().take());
}
