//! Minimal thread-safe file logger. Listeners (the app and the CLI) can echo lines as they are written.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::infrastructure::{app_paths, elevation, system_time};
use crate::model::MessageLevel;

type Listener = Box<dyn Fn(MessageLevel, &str) + Send + Sync>;

struct State {
    file: Option<File>,
    path: Option<PathBuf>,
}

static STATE: Mutex<State> = Mutex::new(State { file: None, path: None });
static LISTENERS: OnceLock<Mutex<Vec<Listener>>> = OnceLock::new();
static VERBOSE: AtomicBool = AtomicBool::new(false);

fn listeners() -> &'static Mutex<Vec<Listener>> {
    LISTENERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Opens Logs\ferry-<component>-<time>.log. Logging must never stop a migration, so failures are ignored.
pub fn initialize(component: &str) {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.file.is_some() {
        return;
    }
    let now = system_time::local_now();
    let path = app_paths::logs().join(format!(
        "ferry-{component}-{:04}{:02}{:02}-{:02}{:02}{:02}.log",
        now.year, now.month, now.day, now.hour, now.minute, now.second
    ));
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(
            file,
            "Ferry {} ({component}) on {}, user {}, admin={}",
            crate::APP_VERSION,
            system_time::computer_name(),
            std::env::var("USERNAME").unwrap_or_default(),
            if elevation::is_administrator() { "True" } else { "False" }
        );
        state.file = Some(file);
        state.path = Some(path);
    }
}

pub fn file_path() -> Option<PathBuf> {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).path.clone()
}

/// Echo debug lines to listeners too (they are always written to the file).
pub fn set_verbose(verbose: bool) {
    VERBOSE.store(verbose, Ordering::Relaxed);
}

pub fn add_listener(listener: impl Fn(MessageLevel, &str) + Send + Sync + 'static) {
    listeners().lock().unwrap_or_else(|e| e.into_inner()).push(Box::new(listener));
}

pub fn clear_listeners() {
    listeners().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

pub fn debug(text: impl AsRef<str>) {
    write("DBG", text.as_ref(), MessageLevel::Info, VERBOSE.load(Ordering::Relaxed));
}

pub fn info(text: impl AsRef<str>) {
    write("INF", text.as_ref(), MessageLevel::Info, true);
}

pub fn warn(text: impl AsRef<str>) {
    write("WRN", text.as_ref(), MessageLevel::Warning, true);
}

pub fn error(text: impl AsRef<str>) {
    write("ERR", text.as_ref(), MessageLevel::Error, true);
}

/// Logs an error with its details in the file; listeners get "text: error".
pub fn error_with(text: impl AsRef<str>, err: &dyn std::fmt::Display) {
    let text = text.as_ref();
    let full = format!("{text}: {err}");
    {
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = state.file.as_mut() {
            let _ = writeln!(file, "{} ERR {full}", stamp());
        }
    }
    notify(MessageLevel::Error, &full);
}

fn stamp() -> String {
    let t = system_time::local_now();
    format!("{:02}:{:02}:{:02}.{:03}", t.hour, t.minute, t.second, t.fraction / 10_000)
}

fn write(tag: &str, text: &str, level: MessageLevel, echo: bool) {
    {
        let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = state.file.as_mut() {
            let _ = writeln!(file, "{} {tag} {text}", stamp());
        }
    }
    if echo {
        notify(level, text);
    }
}

fn notify(level: MessageLevel, text: &str) {
    for listener in listeners().lock().unwrap_or_else(|e| e.into_inner()).iter() {
        listener(level, text);
    }
}
