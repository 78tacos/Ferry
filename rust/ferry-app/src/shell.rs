//! Talking to Windows: message boxes, file dialogs, opening files and folders, restarting elevated.
//!
//! Dialogs run their own message loop, so callers must not hold the app state while one is open.

use std::path::{Path, PathBuf};

use ferry_core::infrastructure::log;
use rfd::{FileDialog, MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Documents, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, PCWSTR};

use slint::ComponentHandle;

use crate::app;

fn message(level: MessageLevel, title: &str, text: &str, buttons: MessageButtons) -> MessageDialogResult {
    let mut dialog = MessageDialog::new().set_level(level).set_title(title).set_description(text).set_buttons(buttons);
    if let Some(window) = app::window() {
        dialog = dialog.set_parent(&window.window().window_handle());
    }
    dialog.show()
}

/// Asks a yes/no question; No is the safe answer.
pub fn confirm(text: &str, title: &str) -> bool {
    message(MessageLevel::Info, title, text, MessageButtons::YesNo) == MessageDialogResult::Yes
}

pub fn error(text: &str) {
    message(MessageLevel::Warning, "Ferry", text, MessageButtons::Ok);
}

pub fn info(text: &str) {
    message(MessageLevel::Info, "Ferry", text, MessageButtons::Ok);
}

fn file_dialog(title: &str, directory: Option<&Path>) -> FileDialog {
    let mut dialog = FileDialog::new().set_title(title);
    if let Some(dir) = directory.filter(|d| d.is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    if let Some(window) = app::window() {
        dialog = dialog.set_parent(&window.window().window_handle());
    }
    dialog
}

pub fn save_file(title: &str, filter: (&str, &str), file_name: &str, directory: Option<&Path>) -> Option<PathBuf> {
    file_dialog(title, directory).add_filter(filter.0, &[filter.1]).set_file_name(file_name).save_file()
}

pub fn open_file(title: &str, filter: (&str, &str), directory: Option<&Path>) -> Option<PathBuf> {
    file_dialog(title, directory).add_filter(filter.0, &[filter.1]).pick_file()
}

pub fn pick_folders(title: &str) -> Option<Vec<PathBuf>> {
    file_dialog(title, None).pick_folders()
}

fn shell_execute(verb: &str, file: &Path) -> bool {
    let verb = HSTRING::from(verb);
    let file = HSTRING::from(file.as_os_str());
    let result = unsafe { ShellExecuteW(None, &verb, &file, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    // Anything above 32 means it started.
    result.0 as isize > 32
}

/// Opens a file or folder with whatever Windows uses for it.
pub fn open(path: &Path) {
    if !shell_execute("open", path) {
        error(&format!("Could not open {}.", path.display()));
    }
}

/// Opens Explorer with the file selected.
pub fn show_in_explorer(path: &Path) {
    let mut select = std::ffi::OsString::from("/select,\"");
    select.push(path.as_os_str());
    select.push("\"");
    let mut command = std::process::Command::new("explorer.exe");
    std::os::windows::process::CommandExt::raw_arg(&mut command, select);
    if let Err(e) = command.spawn() {
        error(&format!("Could not open the folder: {e}"));
    }
}

/// Starts Ferry again elevated. False if the UAC prompt was declined.
pub fn restart_as_admin() -> bool {
    match std::env::current_exe() {
        Ok(exe) => shell_execute("runas", &exe),
        Err(e) => {
            log::warn(format!("Could not find Ferry's own path: {e}"));
            false
        }
    }
}

/// This user's Documents folder (wherever it was redirected to).
pub fn documents_folder() -> PathBuf {
    unsafe {
        if let Ok(path) = SHGetKnownFolderPath(&FOLDERID_Documents, KF_FLAG_DEFAULT, None) {
            let text = path.to_string().unwrap_or_default();
            CoTaskMemFree(Some(path.0 as *const _));
            if !text.is_empty() {
                return PathBuf::from(text);
            }
        }
    }
    std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Documents")).unwrap_or_default()
}

/// The icon font: Segoe Fluent Icons on Windows 11, Segoe MDL2 Assets (same glyphs) on Windows 10.
pub fn icon_font() -> &'static str {
    let windows = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    if windows.join("Fonts").join("SegoeIcons.ttf").is_file() { "Segoe Fluent Icons" } else { "Segoe MDL2 Assets" }
}
