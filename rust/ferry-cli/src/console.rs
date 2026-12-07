//! Console output: a single updating progress line on a terminal, periodic lines when redirected; colours,
//! password prompts without echo, and Ctrl+C.

use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use ferry_core::CancelToken;
use ferry_core::infrastructure::format;
use ferry_core::model::MigrationProgress;
use windows::Win32::System::Console::{
    CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, CTRL_BREAK_EVENT, CTRL_C_EVENT, ENABLE_ECHO_INPUT,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle, STD_ERROR_HANDLE,
    STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetConsoleMode,
};
use windows::core::BOOL;

pub struct ConsoleUi {
    quiet: bool,
    interactive: bool,
    color_out: bool,
    color_err: bool,
    state: Mutex<Status>,
}

struct Status {
    last_report: Instant,
    rate_started: Instant,
    rate_bytes: i64,
    bytes_per_second: f64,
    last_length: usize,
}

static UI: OnceLock<ConsoleUi> = OnceLock::new();
static CANCEL: OnceLock<CancelToken> = OnceLock::new();

/// The console, once [`init`] has run (a default one before that, for early errors).
pub fn ui() -> &'static ConsoleUi {
    UI.get_or_init(|| ConsoleUi::new(false))
}

/// Sets up output (quiet or not) and Ctrl+C, which cancels `cancel` once and is otherwise ignored.
pub fn init(quiet: bool, cancel: CancelToken) {
    let _ = UI.set(ConsoleUi::new(quiet));
    let _ = CANCEL.set(cancel);
    // SAFETY: registers a handler with the right signature for the life of the process.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(on_ctrl), true);
    }
}

unsafe extern "system" fn on_ctrl(kind: u32) -> BOOL {
    if kind != CTRL_C_EVENT && kind != CTRL_BREAK_EVENT {
        return false.into();
    }
    if let Some(cancel) = CANCEL.get()
        && !cancel.is_cancelled()
    {
        ui().warn("Cancelling… (changes made so far can be undone with \"ferry-cli undo\")");
        cancel.cancel();
    }
    true.into()
}

/// Turns on ANSI colours for a console handle; false when it isn't a console.
fn enable_colors(which: STD_HANDLE) -> bool {
    // SAFETY: standard handles and a local mode value.
    unsafe {
        let Ok(handle) = GetStdHandle(which) else { return false };
        let mut mode = CONSOLE_MODE::default();
        GetConsoleMode(handle, &mut mode).is_ok()
            && SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING).is_ok()
    }
}

fn console_width() -> usize {
    // SAFETY: a standard handle and a local buffer-info value.
    unsafe {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        match GetStdHandle(STD_OUTPUT_HANDLE) {
            Ok(handle) if GetConsoleScreenBufferInfo(handle, &mut info).is_ok() => {
                (info.srWindow.Right - info.srWindow.Left + 1).max(0) as usize
            }
            _ => 120,
        }
    }
}

const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const RESET: &str = "\x1b[0m";

impl ConsoleUi {
    fn new(quiet: bool) -> Self {
        let interactive = io::stdout().is_terminal();
        Self {
            quiet,
            interactive,
            color_out: interactive && enable_colors(STD_OUTPUT_HANDLE),
            color_err: io::stderr().is_terminal() && enable_colors(STD_ERROR_HANDLE),
            state: Mutex::new(Status {
                last_report: Instant::now(),
                rate_started: Instant::now(),
                rate_bytes: 0,
                bytes_per_second: 0.0,
                last_length: 0,
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Status> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Shows progress: at most every 200 ms on a terminal, every 5 s when redirected.
    pub fn report(&self, value: &MigrationProgress) {
        let mut s = self.state();
        let every = Duration::from_millis(if self.interactive { 200 } else { 5000 });
        if self.quiet || s.last_report.elapsed() < every {
            return;
        }
        s.last_report = Instant::now();
        let since = s.rate_started.elapsed().as_secs_f64();
        if since > 1.0 {
            let instant = (value.bytes_done - s.rate_bytes) as f64 / since;
            s.bytes_per_second =
                if s.bytes_per_second == 0.0 { instant } else { s.bytes_per_second * 0.7 + instant * 0.3 };
            s.rate_bytes = value.bytes_done;
            s.rate_started = Instant::now();
        }

        let mut text = String::new();
        if let Some(f) = value.fraction() {
            const WIDTH: usize = 24;
            let filled = ((f * WIDTH as f64) as usize).min(WIDTH);
            text.push('[');
            text.extend(std::iter::repeat_n('█', filled));
            text.extend(std::iter::repeat_n('░', WIDTH - filled));
            text.push_str("] ");
            text.push_str(&format!(
                "{:>3.0}%  {} of {}",
                f * 100.0,
                format::bytes(value.bytes_done),
                format::bytes(value.bytes_total)
            ));
            if s.bytes_per_second > 0.0 {
                text.push_str(&format!("  {}/s", format::bytes(s.bytes_per_second as i64)));
                let remaining = (value.bytes_total - value.bytes_done) as f64 / s.bytes_per_second;
                if remaining > 0.0 && remaining < 360_000.0 {
                    text.push_str(&format!("  ~{} left", format::duration(remaining)));
                }
            }
            text.push_str("  ");
        } else {
            text.push_str(&value.phase);
            text.push_str(": ");
        }
        text.push_str(value.current_item.as_deref().unwrap_or(""));
        if value.fraction().is_none()
            && let Some(detail) = value.current_detail.as_deref()
        {
            text.push_str(detail);
        }
        self.write_status(&mut s, text);
    }

    fn write_status(&self, s: &mut Status, text: String) {
        let mut out = io::stdout().lock();
        if !self.interactive {
            let _ = writeln!(out, "{text}");
            return;
        }
        let width = console_width().saturating_sub(1).max(20);
        let mut text = text;
        let length = text.chars().count();
        if length > width {
            text = text.chars().take(width - 1).collect::<String>() + "…";
        }
        let length = text.chars().count();
        let pad = s.last_length.saturating_sub(length);
        let _ = write!(out, "\r{text}{}", " ".repeat(pad));
        let _ = out.flush();
        s.last_length = length;
    }

    /// Ends the progress line so normal output starts on a fresh line.
    pub fn end_status(&self) {
        let mut s = self.state();
        if self.interactive && s.last_length > 0 {
            let mut out = io::stdout().lock();
            let _ = write!(out, "\r{}\r", " ".repeat(s.last_length));
            let _ = out.flush();
            s.last_length = 0;
        }
    }

    pub fn line(&self, text: impl AsRef<str>) {
        self.end_status();
        println!("{}", text.as_ref());
    }

    pub fn blank(&self) {
        self.line("");
    }

    pub fn warn(&self, text: impl AsRef<str>) {
        self.end_status();
        self.colored(&format!("! {}", text.as_ref()), YELLOW, false);
    }

    pub fn error(&self, text: impl AsRef<str>) {
        self.end_status();
        self.colored(&format!("✖ {}", text.as_ref()), RED, true);
    }

    pub fn good(&self, text: impl AsRef<str>) {
        self.end_status();
        self.colored(&format!("✔ {}", text.as_ref()), GREEN, false);
    }

    fn colored(&self, text: &str, color: &str, error: bool) {
        let paint = if error { self.color_err } else { self.color_out };
        let line = if paint { format!("{color}{text}{RESET}") } else { text.to_string() };
        if error {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }
}

/// Reads a line without echoing it. Falls back to a plain line when input is redirected.
pub fn read_password(prompt: &str) -> String {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        return read_line();
    }
    // SAFETY: the standard input handle and a local mode value; the old mode is put back below.
    let restore = unsafe {
        GetStdHandle(STD_INPUT_HANDLE).ok().and_then(|handle| {
            let mut mode = CONSOLE_MODE::default();
            GetConsoleMode(handle, &mut mode).ok()?;
            SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT).ok()?;
            Some((handle, mode))
        })
    };
    let text = read_line();
    if let Some((handle, mode)) = restore {
        // SAFETY: as above.
        unsafe {
            let _ = SetConsoleMode(handle, mode);
        }
    }
    println!();
    text
}

/// One line from standard input, without its line break.
pub fn read_line() -> String {
    let mut line = String::new();
    let _ = io::stdin().lock().read_line(&mut line);
    line.trim_end_matches(['\r', '\n']).to_string()
}
