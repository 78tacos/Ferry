//! Local time and the computer's name, from Windows.

use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

use crate::time::{Civil, Timestamp};

fn civil_of(st: &SYSTEMTIME) -> Civil {
    Civil {
        year: st.wYear as i64,
        month: st.wMonth as u32,
        day: st.wDay as u32,
        hour: st.wHour as u32,
        minute: st.wMinute as u32,
        second: st.wSecond as u32,
        fraction: st.wMilliseconds as u32 * 10_000,
    }
}

/// The current local date and time.
pub fn local_now() -> Civil {
    civil_of(&unsafe { GetLocalTime() })
}

/// A UTC timestamp in this PC's time zone (with the daylight-saving rule in force on that date).
pub fn to_local(t: Timestamp) -> Civil {
    let ft = t.to_filetime() as u64;
    let ft = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_err()
            || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err()
        {
            return t.civil();
        }
    }
    civil_of(&local)
}

/// "17/10/2026 14:05"-style short date and time, in the user's order where it matters little: Ferry uses an
/// unambiguous "2026-10-17 14:05" everywhere instead.
pub fn format_local(t: Timestamp) -> String {
    let c = to_local(t);
    format!("{:04}-{:02}-{:02} {:02}:{:02}", c.year, c.month, c.day, c.hour, c.minute)
}

/// The NetBIOS name of this PC, like .NET's Environment.MachineName.
pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into())
}
