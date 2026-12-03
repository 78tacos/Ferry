//! Shared setup for tests: Ferry's data folder (logs, undo, reports) goes to a temp folder for the whole run.

use std::path::PathBuf;
use std::sync::OnceLock;

static DATA_ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Points FERRY_DATA_ROOT at a per-run temp folder. Call first in any test that touches undo, logs or reports.
pub fn init() -> &'static PathBuf {
    DATA_ROOT.get_or_init(|| {
        let root = std::env::temp_dir().join("ferry-rs-tests").join(uuid::Uuid::new_v4().simple().to_string());
        std::fs::create_dir_all(&root).unwrap();
        // Tests that read the variable all go through here first, before any other thread looks at it.
        unsafe { std::env::set_var("FERRY_DATA_ROOT", &root) };
        root
    })
}

/// A fresh empty folder under the test data root.
pub fn new_folder(name: &str) -> PathBuf {
    let dir = init().join(format!("{name}-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
