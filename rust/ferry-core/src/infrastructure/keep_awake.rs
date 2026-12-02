//! Stops Windows from going to sleep (including Modern Standby) while a migration runs, and from suspending
//! Ferry when the screen turns off. Uses a power request (shown in "powercfg /requests" with the reason), which,
//! unlike SetThreadExecutionState, isn't tied to one thread. Closing the lid or pressing the power button still
//! sleeps the PC; nothing should override that.

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Power::{
    PowerClearRequest, PowerCreateRequest, PowerRequestExecutionRequired, PowerRequestSystemRequired, PowerSetRequest,
};
use windows::Win32::System::Threading::{POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0};
use windows::core::PWSTR;

use crate::infrastructure::log;

pub struct KeepAwake {
    handle: Option<HANDLE>,
    // The reason string must stay alive while the request exists.
    _reason: Vec<u16>,
}

// The power request handle may be released from any thread.
unsafe impl Send for KeepAwake {}
unsafe impl Sync for KeepAwake {}

pub fn start(why: &str) -> KeepAwake {
    let mut reason: Vec<u16> = why.encode_utf16().chain(std::iter::once(0)).collect();
    let context = REASON_CONTEXT {
        Version: 0,
        Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
        Reason: REASON_CONTEXT_0 { SimpleReasonString: PWSTR(reason.as_mut_ptr()) },
    };
    match unsafe { PowerCreateRequest(&context) } {
        Ok(handle) if !handle.is_invalid() => unsafe {
            let _ = PowerSetRequest(handle, PowerRequestSystemRequired);
            let _ = PowerSetRequest(handle, PowerRequestExecutionRequired);
            KeepAwake { handle: Some(handle), _reason: reason }
        },
        other => {
            let error = other.err().map(|e| e.code().0).unwrap_or(0);
            log::warn(format!(
                "Could not stop the PC from sleeping (error {error:#x}). Keep it awake during the migration."
            ));
            KeepAwake { handle: None, _reason: reason }
        }
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = PowerClearRequest(handle, PowerRequestSystemRequired);
                let _ = PowerClearRequest(handle, PowerRequestExecutionRequired);
                let _ = CloseHandle(handle);
            }
        }
    }
}
