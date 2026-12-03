//! The people who have a profile on this PC, and which one a migration is most likely for.

use std::io;

use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows::Win32::Security::{LookupAccountSidW, PSID, SID_NAME_USE};
use windows::Win32::System::RemoteDesktop::{
    WTS_INFO_CLASS, WTSDomainName, WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW,
    WTSUserName,
};
use windows::core::{HSTRING, PWSTR};

use crate::infrastructure::known_folders::expand_environment;
use crate::infrastructure::registry::RegKey;
use crate::infrastructure::{elevation, log, paths, system_time};
use crate::model::{AccountKind, UserProfileInfo};
use crate::time::Timestamp;

const PROFILE_LIST_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";

/// Profile folder names that belong to Windows rather than to a person.
const SYSTEM_PROFILE_NAMES: [&str; 8] = [
    "defaultuser0",
    "defaultuser1",
    "defaultuser100000",
    "WDAGUtilityAccount",
    "Public",
    "Default",
    "Default User",
    "All Users",
];

/// Real user profiles on this PC: local, domain and Entra ID accounts with a profile folder.
pub fn enumerate() -> Vec<UserProfileInfo> {
    let interactive = interactive_account_name();
    let mut result = Vec::new();
    let Some(list) = RegKey::hklm().open_opt(PROFILE_LIST_KEY) else {
        return result;
    };
    for sid in list.subkey_names().unwrap_or_default() {
        // S-1-5-21: local and AD accounts. S-1-12-1: Microsoft Entra ID accounts. Skip .bak duplicates and service
        // SIDs.
        if !(sid.starts_with("S-1-5-21-") || sid.starts_with("S-1-12-1-")) || paths::ends_with_ci(&sid, ".bak") {
            continue;
        }
        let Some(key) = list.open_opt(&sid) else { continue };
        let Some(raw_path) = key.get_text("ProfileImagePath") else { continue };
        let path = expand_environment(&raw_path);
        let folder_name = paths::file_name(path.trim_end_matches('\\')).to_string();
        if !std::path::Path::new(&path).is_dir()
            || SYSTEM_PROFILE_NAMES.iter().any(|n| n.eq_ignore_ascii_case(&folder_name))
        {
            continue;
        }
        let account = translate_sid(&sid).unwrap_or_else(|| folder_name.clone());
        let user_name = match account.find('\\') {
            Some(i) => account[i + 1..].to_string(),
            None => account.clone(),
        };
        let kind = if sid.starts_with("S-1-12-1-") {
            AccountKind::EntraId
        } else if is_local_account(&account) {
            AccountKind::Local
        } else {
            AccountKind::Domain
        };
        let is_interactive_user = interactive.as_deref().is_some_and(|i| i.eq_ignore_ascii_case(&account));
        result.push(UserProfileInfo {
            is_loaded: is_hive_loaded(&sid),
            last_used_utc: read_last_use(&key),
            sid,
            account_name: account,
            user_name,
            profile_path: path,
            kind,
            is_interactive_user,
            ..Default::default()
        });
    }

    // Fall back to the account running Ferry when nobody is signed in at the console (e.g. RDP).
    if !result.iter().any(|p| p.is_interactive_user) {
        let current = elevation::current_user_sid();
        if let Some(p) = result.iter_mut().find(|p| p.sid == current) {
            p.is_interactive_user = true;
        }
    }

    result
        .sort_by(|a, b| b.is_interactive_user.cmp(&a.is_interactive_user).then(b.last_used_utc.cmp(&a.last_used_utc)));
    result
}

pub fn is_hive_loaded(sid: &str) -> bool {
    match RegKey::hku().open(sid) {
        Ok(_) => true,
        // Another signed-in user's hive: it exists, we just can't read it without admin rights.
        Err(e) => e.raw_os_error() == Some(ERROR_ACCESS_DENIED.0 as i32),
    }
}

/// Picks the best target user for a source user: same SID, account or user name, a look-alike name, else the
/// signed-in user.
pub fn suggest_mapping<'a>(source: &UserProfileInfo, targets: &'a [UserProfileInfo]) -> Option<&'a UserProfileInfo> {
    targets
        .iter()
        .find(|t| t.sid.eq_ignore_ascii_case(&source.sid))
        .or_else(|| targets.iter().find(|t| t.account_name.eq_ignore_ascii_case(&source.account_name)))
        .or_else(|| targets.iter().find(|t| t.user_name.eq_ignore_ascii_case(&source.user_name)))
        .or_else(|| targets.iter().find(|t| names_look_alike(&t.user_name, &source.user_name)))
        .or_else(|| targets.iter().find(|t| t.is_interactive_user))
}

/// "jane.smith" vs "JaneSmith" (AD vs Entra ID naming of the same person).
fn names_look_alike(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> String {
        s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
    }
    let na = norm(a);
    na.chars().count() >= 3 && na == norm(b)
}

/// DOMAIN\user for a SID, or None for a deleted account or a domain account while the domain controller is
/// unreachable.
pub fn translate_sid(sid: &str) -> Option<String> {
    unsafe {
        let mut psid = PSID::default();
        ConvertStringSidToSidW(&HSTRING::from(sid), &mut psid).ok()?;
        let mut name_len = 0u32;
        let mut domain_len = 0u32;
        let mut use_ = SID_NAME_USE::default();
        let _ = LookupAccountSidW(None, psid, None, &mut name_len, None, &mut domain_len, &mut use_);
        let result = if name_len == 0 {
            None
        } else {
            let mut name = vec![0u16; name_len as usize];
            let mut domain = vec![0u16; domain_len.max(1) as usize];
            match LookupAccountSidW(
                None,
                psid,
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_len,
                Some(PWSTR(domain.as_mut_ptr())),
                &mut domain_len,
                &mut use_,
            ) {
                Ok(()) => {
                    let name = String::from_utf16_lossy(&name[..name_len as usize]);
                    let domain = String::from_utf16_lossy(&domain[..domain_len as usize]);
                    Some(if domain.is_empty() { name } else { format!("{domain}\\{name}") })
                }
                Err(_) => None,
            }
        };
        LocalFree(Some(HLOCAL(psid.0)));
        result
    }
}

fn is_local_account(account: &str) -> bool {
    paths::starts_with_ci(account, &format!("{}\\", system_time::computer_name())) || !account.contains('\\')
}

fn read_last_use(key: &RegKey) -> Option<Timestamp> {
    let high = key.get_dword("LocalProfileLoadTimeHigh")?;
    let low = key.get_dword("LocalProfileLoadTimeLow")?;
    let file_time = ((high as u64) << 32 | low as u64) as i64;
    (file_time > 0).then(|| Timestamp::from_filetime(file_time))
}

/// DOMAIN\user of whoever is signed in at the physical console, or None.
pub fn interactive_account_name() -> Option<String> {
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    if session == u32::MAX {
        return None;
    }
    let user = match query_session_string(session, WTSUserName) {
        Ok(u) => u,
        Err(e) => {
            log::debug(format!("Console session lookup failed: {e}"));
            return None;
        }
    };
    if user.is_empty() {
        return None;
    }
    let domain = query_session_string(session, WTSDomainName).unwrap_or_default();
    Some(if domain.is_empty() { user } else { format!("{domain}\\{user}") })
}

fn query_session_string(session: u32, class: WTS_INFO_CLASS) -> io::Result<String> {
    unsafe {
        let mut buffer = PWSTR::null();
        let mut bytes = 0u32;
        WTSQuerySessionInformationW(None, session, class, &mut buffer, &mut bytes).map_err(io::Error::other)?;
        let text = buffer.to_string().unwrap_or_default();
        WTSFreeMemory(buffer.0.cast());
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(sid: &str, account: &str, interactive: bool) -> UserProfileInfo {
        UserProfileInfo {
            sid: sid.into(),
            account_name: account.into(),
            user_name: account.rsplit('\\').next().unwrap().into(),
            is_interactive_user: interactive,
            ..Default::default()
        }
    }

    #[test]
    fn suggests_the_same_person_on_the_new_pc() {
        let targets =
            vec![profile("S-1-12-1-1", r"AzureAD\JaneSmith", false), profile("S-1-5-21-9", r"NEWPC\admin", true)];
        let source = profile("S-1-5-21-1", r"CONTOSO\jane.smith", false);
        assert_eq!(suggest_mapping(&source, &targets).unwrap().sid, "S-1-12-1-1");
        let stranger = profile("S-1-5-21-2", r"CONTOSO\bob", false);
        assert_eq!(suggest_mapping(&stranger, &targets).unwrap().sid, "S-1-5-21-9");
    }

    #[test]
    fn finds_the_current_user() {
        let me = elevation::current_user_sid();
        assert!(enumerate().iter().any(|p| p.sid == me));
        assert!(translate_sid(&me).is_some_and(|a| a.contains('\\')));
    }
}
