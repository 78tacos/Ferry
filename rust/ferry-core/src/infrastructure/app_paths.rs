//! Where Ferry keeps its own data. Machine-wide under ProgramData when elevated, so undo data survives
//! whichever admin account ran the migration; per-user under LocalAppData otherwise.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::infrastructure::{elevation, log};

static DATA_ROOT: OnceLock<PathBuf> = OnceLock::new();

pub fn data_root() -> &'static Path {
    DATA_ROOT.get_or_init(resolve_data_root)
}

pub fn logs() -> PathBuf {
    ensure(data_root().join("Logs"))
}

pub fn undo() -> PathBuf {
    ensure(data_root().join("Undo"))
}

pub fn reports() -> PathBuf {
    ensure(data_root().join("Reports"))
}

pub fn temp() -> PathBuf {
    ensure(data_root().join("Temp"))
}

/// A fresh empty directory under Temp; the caller deletes it.
pub fn new_temp_directory(prefix: &str) -> PathBuf {
    ensure(temp().join(format!("{prefix}-{}", uuid::Uuid::new_v4().simple())))
}

pub fn try_delete_directory(path: &Path) {
    if path.as_os_str().is_empty() || !path.is_dir() {
        return;
    }
    if let Err(e) = fs::remove_dir_all(path) {
        log::warn(format!("Could not delete temporary folder {}: {}", path.display(), crate::error::io_message(&e)));
    }
}

fn resolve_data_root() -> PathBuf {
    // Lets tests (and portable runs from a USB stick) keep Ferry's data somewhere else.
    if let Ok(overridden) = std::env::var("FERRY_DATA_ROOT") {
        if !overridden.is_empty() {
            let _ = fs::create_dir_all(&overridden);
            return PathBuf::from(overridden);
        }
    }
    let program_data = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
    let machine = Path::new(&program_data).join("Ferry");
    if elevation::is_administrator() && can_write(&machine) {
        return machine;
    }
    let local = std::env::var("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
    let user = local.join("Ferry");
    let _ = fs::create_dir_all(&user);
    user
}

fn can_write(dir: &Path) -> bool {
    if fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".probe-{}", uuid::Uuid::new_v4().simple()));
    fs::write(&probe, b"").is_ok() && fs::remove_file(&probe).is_ok()
}

fn ensure(dir: PathBuf) -> PathBuf {
    let _ = fs::create_dir_all(&dir);
    dir
}
