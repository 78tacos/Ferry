//! Reads and rewrites .lnk shortcuts, so a desktop shortcut to C:\Users\old\… points at C:\Users\new\… after
//! moving.

use std::path::Path;

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, STGM,
    STGM_READ, STGM_READWRITE,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows::core::{HSTRING, Interface};

use crate::infrastructure::log;
use crate::infrastructure::remap::PathRemapper;

const RAW_PATH: u32 = 0x4;
const MAX_PATH: usize = 32768;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkInfo {
    pub target: String,
    pub arguments: String,
    pub working_directory: String,
    pub icon_path: String,
}

/// Keeps COM initialised on this thread while a shortcut is open.
struct ComScope(bool);

impl ComScope {
    fn enter() -> Self {
        // S_FALSE (already initialised) still needs a matching CoUninitialize; RPC_E_CHANGED_MODE does not, and
        // the thread's existing apartment works for the shell link object (it supports both models).
        ComScope(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn open(path: &Path, mode: STGM) -> windows::core::Result<(IShellLinkW, IPersistFile)> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let persist: IPersistFile = link.cast()?;
        persist.Load(&HSTRING::from(path), mode)?;
        Ok((link, persist))
    }
}

fn text(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}

fn get_path(link: &IShellLinkW) -> String {
    let mut buffer = vec![0u16; MAX_PATH];
    // A shortcut to a non-file item (a Control Panel applet, a shell folder) has no path: that is not an error.
    let _ = unsafe { link.GetPath(&mut buffer, std::ptr::null_mut(), RAW_PATH) };
    text(&buffer)
}

fn get_arguments(link: &IShellLinkW) -> String {
    let mut buffer = vec![0u16; MAX_PATH];
    let _ = unsafe { link.GetArguments(&mut buffer) };
    text(&buffer)
}

fn get_working_directory(link: &IShellLinkW) -> String {
    let mut buffer = vec![0u16; MAX_PATH];
    let _ = unsafe { link.GetWorkingDirectory(&mut buffer) };
    text(&buffer)
}

fn get_icon(link: &IShellLinkW) -> (String, i32) {
    let mut buffer = vec![0u16; MAX_PATH];
    let mut index = 0i32;
    let _ = unsafe { link.GetIconLocation(&mut buffer, &mut index) };
    (text(&buffer), index)
}

pub fn read(path: &Path) -> Option<LinkInfo> {
    let _com = ComScope::enter();
    match open(path, STGM_READ) {
        Ok((link, _persist)) => Some(LinkInfo {
            target: get_path(&link),
            arguments: get_arguments(&link),
            working_directory: get_working_directory(&link),
            icon_path: get_icon(&link).0,
        }),
        Err(e) => {
            log::debug(format!("Could not read shortcut {}: {}", path.display(), e.message()));
            None
        }
    }
}

/// Rewrites old paths in the shortcut's target, arguments, start-in folder and icon. Returns true if it changed.
pub fn retarget(path: &Path, remap: &PathRemapper) -> bool {
    if remap.is_empty() {
        return false;
    }
    let _com = ComScope::enter();
    let result = (|| -> windows::core::Result<bool> {
        let (link, persist) = open(path, STGM_READWRITE)?;
        let mut changed = false;
        unsafe {
            let target = get_path(&link);
            let new_target = remap.remap(&target);
            if new_target != target {
                link.SetPath(&HSTRING::from(new_target))?;
                changed = true;
            }
            let args = get_arguments(&link);
            let new_args = remap.remap(&args);
            if new_args != args {
                link.SetArguments(&HSTRING::from(new_args))?;
                changed = true;
            }
            let dir = get_working_directory(&link);
            let new_dir = remap.remap(&dir);
            if new_dir != dir {
                link.SetWorkingDirectory(&HSTRING::from(new_dir))?;
                changed = true;
            }
            let (icon, index) = get_icon(&link);
            let new_icon = remap.remap(&icon);
            if new_icon != icon {
                link.SetIconLocation(&HSTRING::from(new_icon), index)?;
                changed = true;
            }
            if changed {
                persist.Save(&HSTRING::from(path), true)?;
            }
        }
        Ok(changed)
    })();
    match result {
        Ok(changed) => changed,
        Err(e) => {
            log::debug(format!("Could not update shortcut {}: {}", path.display(), e.message()));
            false
        }
    }
}

/// Creates a shortcut (used by tests and by the sample data mode).
pub fn create(path: &Path, target: &str, arguments: &str, working_directory: &str) -> windows::core::Result<()> {
    let _com = ComScope::enter();
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target))?;
        link.SetArguments(&HSTRING::from(arguments))?;
        link.SetWorkingDirectory(&HSTRING::from(working_directory))?;
        let persist: IPersistFile = link.cast()?;
        persist.Save(&HSTRING::from(path), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retargets_paths_inside_a_shortcut() {
        let dir = crate::packaging::tests::temp_dir("lnk");
        let lnk = dir.join("test.lnk");
        create(&lnk, r"C:\Users\olduser\Documents\app.exe", r"/open C:\Users\olduser\file.txt", r"C:\Users\olduser")
            .unwrap();
        let mut remap = PathRemapper::new();
        remap.add(r"C:\Users\olduser", r"C:\Users\newuser");
        let remap = remap.prepared();
        assert!(retarget(&lnk, &remap));
        let info = read(&lnk).unwrap();
        assert_eq!(info.target, r"C:\Users\newuser\Documents\app.exe");
        assert_eq!(info.arguments, r"/open C:\Users\newuser\file.txt");
        assert_eq!(info.working_directory, r"C:\Users\newuser");
        assert!(!retarget(&lnk, &remap), "a second pass changes nothing");
        let _ = std::fs::remove_dir_all(dir);
    }
}
