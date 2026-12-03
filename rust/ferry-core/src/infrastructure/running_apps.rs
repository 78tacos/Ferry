//! Programs whose files Ferry needs closed: browsers, Outlook and Office, Sticky Notes.

use std::time::Duration;

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

use crate::error::{CancelToken, Result};
use crate::infrastructure::{log, process};

pub const KNOWN: &[(&str, &str)] = &[
    ("chrome", "Google Chrome"),
    ("msedge", "Microsoft Edge"),
    ("brave", "Brave"),
    ("vivaldi", "Vivaldi"),
    ("opera", "Opera"),
    ("firefox", "Firefox"),
    ("thunderbird", "Thunderbird"),
    ("outlook", "Outlook"),
    ("olk", "Outlook (new)"),
    ("winword", "Word"),
    ("excel", "Excel"),
    ("powerpnt", "PowerPoint"),
    ("onenote", "OneNote"),
    ("Microsoft.Notes", "Sticky Notes"),
];

pub fn friendly_name(process_name: &str) -> String {
    KNOWN
        .iter()
        .find(|(p, _)| p.eq_ignore_ascii_case(process_name))
        .map(|(_, n)| n.to_string())
        .unwrap_or_else(|| process_name.to_string())
}

/// Names (without ".exe") of every running process.
pub fn process_names() -> Vec<String> {
    let mut names = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return names };
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let exe = String::from_utf16_lossy(&entry.szExeFile[..end]);
                names.push(exe.strip_suffix(".exe").or_else(|| exe.strip_suffix(".EXE")).unwrap_or(&exe).to_string());
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    names
}

pub fn is_running(process_name: &str) -> bool {
    process_names().iter().any(|n| n.eq_ignore_ascii_case(process_name))
}

/// Friendly names of the given (or all known) programs that are running now.
pub fn running(process_names_to_check: Option<&[&str]>) -> Vec<String> {
    let all = process_names();
    let wanted: Vec<&str> =
        process_names_to_check.map(|p| p.to_vec()).unwrap_or_else(|| KNOWN.iter().map(|(p, _)| *p).collect());
    let mut out: Vec<String> = Vec::new();
    for p in wanted {
        if all.iter().any(|n| n.eq_ignore_ascii_case(p)) {
            let name = friendly_name(p);
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out
}

/// Asks the program to close, then ends it if it hasn't after a few seconds.
pub fn close(process_name: &str, cancel: &CancelToken) -> Result<()> {
    let image = format!("{process_name}.exe");
    // Without /F, taskkill asks each window to close, like closing it by hand.
    let _ = process::run(process::system32("taskkill.exe"), &["/IM", &image], cancel, Some(Duration::from_secs(30)))?;
    for _ in 0..20 {
        if !is_running(process_name) {
            break;
        }
        cancel.check()?;
        std::thread::sleep(Duration::from_millis(250));
    }
    if is_running(process_name) {
        let r = process::run(
            process::system32("taskkill.exe"),
            &["/F", "/T", "/IM", &image],
            cancel,
            Some(Duration::from_secs(30)),
        )?;
        if !r.succeeded() {
            log::debug(format!("Could not end {process_name}: {}", r.combined_output().trim()));
        }
    }
    log::info(format!("Closed {}", friendly_name(process_name)));
    Ok(())
}

/// Makes sure a program is closed before its files are replaced: closes it when allowed, else returns a message
/// for the user. Returns None when it's fine to go ahead.
pub fn ensure_closed(process_name: &str, allow_close: bool, cancel: &CancelToken) -> Result<Option<String>> {
    if !is_running(process_name) {
        return Ok(None);
    }
    let name = friendly_name(process_name);
    if !allow_close {
        return Ok(Some(format!(
            "{name} is open on this PC. Close it (including from the system tray) and run the migration again."
        )));
    }
    close(process_name, cancel)?;
    Ok(is_running(process_name).then(|| format!("{name} could not be closed.")))
}
