//! Volume Shadow Copy snapshots on demand, so files locked by running programs (an open Outlook data file, a
//! browser database, NTUSER.DAT) can still be read consistently. One snapshot per volume, created the first time a
//! locked file on it is hit, deleted when the manager is dropped. Needs admin rights.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::{CancelToken, Error, Result};
use crate::infrastructure::elevation;
use crate::infrastructure::log;
use crate::infrastructure::process::powershell;

#[derive(Clone, Debug)]
struct Snapshot {
    id: String,
    device: String,
}

/// None inside the slot = not tried yet; Some(None) = tried and failed (don't retry for every file).
type Slot = Arc<Mutex<Option<Option<Snapshot>>>>;

#[derive(Default)]
pub struct ShadowCopyManager {
    snapshots: Mutex<HashMap<String, Slot>>,
}

impl ShadowCopyManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_available(&self) -> bool {
        elevation::is_administrator()
    }

    /// The path of `path` inside a snapshot of its volume, or None if no snapshot can be made.
    pub fn translate(&self, path: &str, cancel: &CancelToken) -> Result<Option<String>> {
        if !self.is_available() {
            return Ok(None);
        }
        let bytes = path.as_bytes();
        if bytes.len() < 3 || bytes[1] != b':' || bytes[2] != b'\\' || !bytes[0].is_ascii_alphabetic() {
            return Ok(None);
        }
        let root = path[..3].to_ascii_uppercase();
        let slot = self.snapshots.lock().unwrap().entry(root.clone()).or_default().clone();
        // Other threads hitting the same volume wait here for the one snapshot rather than making their own.
        let mut state = slot.lock().unwrap();
        if state.is_none() {
            *state = Some(create(&root, cancel)?);
        }
        Ok(state.as_ref().unwrap().as_ref().map(|s| format!("{}{}", s.device, &path[2..])))
    }
}

fn create(root: &str, cancel: &CancelToken) -> Result<Option<Snapshot>> {
    log::info(format!("Creating a shadow copy of {root} to read files that are in use"));
    let script = format!(
        "$r=Invoke-CimMethod -ClassName Win32_ShadowCopy -MethodName Create -Arguments @{{Volume={};Context='ClientAccessible'}};\
         if($r.ReturnValue -ne 0){{throw \"Win32_ShadowCopy.Create returned $($r.ReturnValue)\"}};\
         $s=Get-CimInstance Win32_ShadowCopy -Filter \"ID='$($r.ShadowID)'\";\
         [pscustomobject]@{{Id=$r.ShadowID;Device=$s.DeviceObject}}",
        powershell::quote(root)
    );
    match powershell::query(&script, cancel, Some(Duration::from_secs(180))) {
        Ok(rows) => {
            let Some(row) = rows.first() else { return Ok(None) };
            let id = powershell::get_str(row, "Id").unwrap_or_default();
            let device = powershell::get_str(row, "Device").unwrap_or_default();
            if device.is_empty() {
                return Ok(None);
            }
            log::info(format!("Shadow copy {id} of {root} is {device}"));
            Ok(Some(Snapshot { id, device }))
        }
        Err(Error::Cancelled) => Err(Error::Cancelled),
        Err(e) => {
            log::warn(format!("Could not create a shadow copy of {root}: {e}. Files in use on it will be skipped."));
            Ok(None)
        }
    }
}

impl Drop for ShadowCopyManager {
    fn drop(&mut self) {
        let slots: Vec<Slot> =
            self.snapshots.lock().map(|mut m| m.drain().map(|(_, s)| s).collect()).unwrap_or_default();
        for slot in slots {
            let Some(Some(snapshot)) = slot.lock().ok().and_then(|s| s.clone()) else { continue };
            let script =
                format!("Get-CimInstance Win32_ShadowCopy -Filter \"ID='{}'\" | Remove-CimInstance", snapshot.id);
            match powershell::run(&script, &CancelToken::new(), Some(Duration::from_secs(120))) {
                Ok(r) if r.succeeded() => log::info(format!("Deleted shadow copy {}", snapshot.id)),
                Ok(r) => log::warn(format!("Could not delete shadow copy {}: {}", snapshot.id, r.stderr.trim())),
                Err(e) => log::warn(format!("Could not delete shadow copy {}: {e}", snapshot.id)),
            }
        }
    }
}
