//! The Windows registry: a small safe wrapper, subtree snapshots that move between PCs, journaled writes, and
//! user hives (another user's HKEY_CURRENT_USER), loaded from NTUSER.DAT when they aren't signed in.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, HKEY_USERS, KEY_READ, KEY_WOW64_64KEY, KEY_WRITE,
    REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW,
    RegDeleteTreeW, RegDeleteValueW, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use crate::error::CancelToken;
use crate::infrastructure::remap::PathRemapper;
use crate::infrastructure::{elevation, log, process};
use crate::model::UserProfileInfo;
use crate::rollback::ChangeJournal;

pub const REG_NONE: u32 = 0;
pub const REG_SZ: u32 = 1;
pub const REG_EXPAND_SZ: u32 = 2;
pub const REG_BINARY: u32 = 3;
pub const REG_DWORD: u32 = 4;
pub const REG_MULTI_SZ: u32 = 7;
pub const REG_QWORD: u32 = 11;

fn check(code: WIN32_ERROR) -> io::Result<()> {
    if code == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(code.0 as i32)) }
}

/// An open registry key. Closed when dropped (predefined roots are never closed).
pub struct RegKey {
    hkey: HKEY,
    owned: bool,
}

// Registry handles may be used from any thread.
unsafe impl Send for RegKey {}
unsafe impl Sync for RegKey {}

impl Drop for RegKey {
    fn drop(&mut self) {
        if self.owned && !self.hkey.0.is_null() {
            unsafe {
                let _ = RegCloseKey(self.hkey);
            }
        }
    }
}

/// A registry value as stored: its type and raw bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawValue {
    pub kind: u32,
    pub bytes: Vec<u8>,
}

impl RegKey {
    pub fn hklm() -> RegKey {
        RegKey { hkey: HKEY_LOCAL_MACHINE, owned: false }
    }

    pub fn hkcu() -> RegKey {
        RegKey { hkey: HKEY_CURRENT_USER, owned: false }
    }

    pub fn hku() -> RegKey {
        RegKey { hkey: HKEY_USERS, owned: false }
    }

    pub fn raw(&self) -> HKEY {
        self.hkey
    }

    fn open_access(&self, path: &str, access: REG_SAM_FLAGS) -> io::Result<RegKey> {
        let mut out = HKEY::default();
        check(unsafe { RegOpenKeyExW(self.hkey, &HSTRING::from(path), None, access | KEY_WOW64_64KEY, &mut out) })?;
        Ok(RegKey { hkey: out, owned: true })
    }

    /// Opens a subkey for reading ("" reopens this key).
    pub fn open(&self, path: &str) -> io::Result<RegKey> {
        self.open_access(path, KEY_READ)
    }

    /// Opens a subkey for reading, or None when it doesn't exist or can't be read.
    pub fn open_opt(&self, path: &str) -> Option<RegKey> {
        self.open(path).ok()
    }

    pub fn open_write(&self, path: &str) -> io::Result<RegKey> {
        self.open_access(path, KEY_READ | KEY_WRITE)
    }

    /// The 32-bit view of a key under HKLM\Software (WOW6432Node).
    pub fn open_32(&self, path: &str) -> io::Result<RegKey> {
        let mut out = HKEY::default();
        check(unsafe {
            RegOpenKeyExW(
                self.hkey,
                &HSTRING::from(path),
                None,
                KEY_READ | REG_SAM_FLAGS(0x0200 /* KEY_WOW64_32KEY */),
                &mut out,
            )
        })?;
        Ok(RegKey { hkey: out, owned: true })
    }

    /// Opens or creates a subkey (and any missing parents) for writing.
    pub fn create(&self, path: &str) -> io::Result<RegKey> {
        let mut out = HKEY::default();
        check(unsafe {
            RegCreateKeyExW(
                self.hkey,
                &HSTRING::from(path),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE | KEY_WOW64_64KEY,
                None,
                &mut out,
                None,
            )
        })?;
        Ok(RegKey { hkey: out, owned: true })
    }

    pub fn exists(&self, path: &str) -> bool {
        self.open(path).is_ok()
    }

    pub fn subkey_names(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        let mut buf = vec![0u16; 256];
        for index in 0.. {
            let mut len = buf.len() as u32;
            let code = unsafe {
                RegEnumKeyExW(self.hkey, index, Some(PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None)
            };
            if code == ERROR_NO_MORE_ITEMS {
                break;
            }
            if code == ERROR_MORE_DATA {
                buf.resize(buf.len() * 4, 0);
                continue;
            }
            check(code)?;
            names.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        Ok(names)
    }

    pub fn value_names(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        let mut buf = vec![0u16; 1024];
        let mut index = 0;
        loop {
            let mut len = buf.len() as u32;
            let code = unsafe {
                RegEnumValueW(self.hkey, index, Some(PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None)
            };
            if code == ERROR_NO_MORE_ITEMS {
                break;
            }
            if code == ERROR_MORE_DATA {
                if buf.len() >= 32768 {
                    index += 1;
                    continue;
                }
                buf.resize(32768, 0);
                continue;
            }
            check(code)?;
            names.push(String::from_utf16_lossy(&buf[..len as usize]));
            index += 1;
        }
        Ok(names)
    }

    /// A value's type and bytes, without expanding environment variables.
    pub fn get_raw(&self, name: &str) -> io::Result<RawValue> {
        let name = HSTRING::from(name);
        let mut kind = REG_VALUE_TYPE(0);
        let mut len = 0u32;
        let mut bytes: Vec<u8> = Vec::new();
        loop {
            let code = unsafe {
                RegQueryValueExW(
                    self.hkey,
                    &name,
                    None,
                    Some(&mut kind),
                    if bytes.is_empty() { None } else { Some(bytes.as_mut_ptr()) },
                    Some(&mut len),
                )
            };
            if code == ERROR_SUCCESS && (!bytes.is_empty() || len == 0) {
                bytes.truncate(len as usize);
                return Ok(RawValue { kind: kind.0, bytes });
            }
            if code == ERROR_SUCCESS || code == ERROR_MORE_DATA {
                bytes.resize(len.max(1) as usize + 2, 0);
                continue;
            }
            return Err(io::Error::from_raw_os_error(code.0 as i32));
        }
    }

    pub fn set_raw(&self, name: &str, kind: u32, bytes: &[u8]) -> io::Result<()> {
        check(unsafe { RegSetValueExW(self.hkey, &HSTRING::from(name), None, REG_VALUE_TYPE(kind), Some(bytes)) })
    }

    pub fn has_value(&self, name: &str) -> bool {
        self.get_raw(name).is_ok()
    }

    /// A REG_SZ or REG_EXPAND_SZ value (unexpanded), or a number's text.
    pub fn get_string(&self, name: &str) -> Option<String> {
        let v = self.get_raw(name).ok()?;
        match v.kind {
            REG_SZ | REG_EXPAND_SZ => Some(decode_string(&v.bytes)),
            REG_DWORD if v.bytes.len() >= 4 => Some(u32::from_le_bytes(v.bytes[..4].try_into().ok()?).to_string()),
            REG_QWORD if v.bytes.len() >= 8 => Some(u64::from_le_bytes(v.bytes[..8].try_into().ok()?).to_string()),
            _ => None,
        }
    }

    /// A string value that isn't empty or whitespace.
    pub fn get_text(&self, name: &str) -> Option<String> {
        self.get_string(name).filter(|s| !s.trim().is_empty())
    }

    pub fn get_dword(&self, name: &str) -> Option<u32> {
        let v = self.get_raw(name).ok()?;
        match v.kind {
            REG_DWORD if v.bytes.len() >= 4 => Some(u32::from_le_bytes(v.bytes[..4].try_into().ok()?)),
            REG_QWORD if v.bytes.len() >= 8 => Some(u64::from_le_bytes(v.bytes[..8].try_into().ok()?) as u32),
            REG_SZ | REG_EXPAND_SZ => decode_string(&v.bytes).trim().parse().ok(),
            _ => None,
        }
    }

    pub fn get_qword(&self, name: &str) -> Option<u64> {
        let v = self.get_raw(name).ok()?;
        match v.kind {
            REG_QWORD if v.bytes.len() >= 8 => Some(u64::from_le_bytes(v.bytes[..8].try_into().ok()?)),
            REG_DWORD if v.bytes.len() >= 4 => Some(u32::from_le_bytes(v.bytes[..4].try_into().ok()?) as u64),
            _ => None,
        }
    }

    pub fn get_multi(&self, name: &str) -> Option<Vec<String>> {
        let v = self.get_raw(name).ok()?;
        (v.kind == REG_MULTI_SZ).then(|| decode_multi(&v.bytes))
    }

    pub fn get_binary(&self, name: &str) -> Option<Vec<u8>> {
        self.get_raw(name).ok().map(|v| v.bytes)
    }

    pub fn set_string(&self, name: &str, value: &str) -> io::Result<()> {
        self.set_raw(name, REG_SZ, &encode_string(value))
    }

    pub fn set_expand_string(&self, name: &str, value: &str) -> io::Result<()> {
        self.set_raw(name, REG_EXPAND_SZ, &encode_string(value))
    }

    pub fn set_dword(&self, name: &str, value: u32) -> io::Result<()> {
        self.set_raw(name, REG_DWORD, &value.to_le_bytes())
    }

    pub fn set_multi(&self, name: &str, values: &[String]) -> io::Result<()> {
        self.set_raw(name, REG_MULTI_SZ, &encode_multi(values))
    }

    pub fn delete_value(&self, name: &str) -> io::Result<()> {
        match check(unsafe { RegDeleteValueW(self.hkey, &HSTRING::from(name)) }) {
            Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.0 as i32) => Ok(()),
            other => other,
        }
    }

    /// Deletes a subkey and everything under it. Missing keys are not an error.
    pub fn delete_tree(&self, path: &str) -> io::Result<()> {
        let not_found = |e: &io::Error| e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND.0 as i32);
        match check(unsafe { RegDeleteTreeW(self.hkey, &HSTRING::from(path)) }) {
            Err(e) if not_found(&e) => return Ok(()),
            Err(e) => return Err(e),
            Ok(()) => {}
        }
        match check(unsafe { RegDeleteKeyW(self.hkey, &HSTRING::from(path)) }) {
            Err(e) if not_found(&e) => Ok(()),
            other => other,
        }
    }
}

pub fn decode_string(bytes: &[u8]) -> String {
    let wide: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..end])
}

pub fn encode_string(value: &str) -> Vec<u8> {
    value.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect()
}

/// REG_MULTI_SZ as .NET reads it: empty strings are kept, except the terminating one.
pub fn decode_multi(bytes: &[u8]) -> Vec<String> {
    let wide: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let mut out = Vec::new();
    let len = wide.len();
    let mut cur = 0;
    while cur < len {
        let mut next = cur;
        while next < len && wide[next] != 0 {
            next += 1;
        }
        if next < len {
            if next > cur {
                out.push(String::from_utf16_lossy(&wide[cur..next]));
            } else if next != len - 1 {
                out.push(String::new());
            }
        } else {
            out.push(String::from_utf16_lossy(&wide[cur..]));
        }
        cur = next + 1;
    }
    out
}

pub fn encode_multi(values: &[String]) -> Vec<u8> {
    let mut wide: Vec<u16> = Vec::new();
    for v in values {
        wide.extend(v.encode_utf16());
        wide.push(0);
    }
    wide.push(0);
    wide.into_iter().flat_map(u16::to_le_bytes).collect()
}

// .NET RegistryValueKind numbers, which is how Ferry 1.0 wrote value kinds into packages and journals.
pub const KIND_NONE: i32 = -1;
pub const KIND_STRING: i32 = 1;
pub const KIND_EXPAND_STRING: i32 = 2;
pub const KIND_BINARY: i32 = 3;
pub const KIND_DWORD: i32 = 4;
pub const KIND_MULTI_STRING: i32 = 7;
pub const KIND_QWORD: i32 = 11;

/// A registry value in a portable form: strings stay text (so paths in them can be remapped).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RegValueData {
    pub name: String,
    /// .NET RegistryValueKind: 1 string, 2 expand string, 3 binary, 4 dword, 7 multi-string, 11 qword, -1 none.
    pub kind: i32,
    /// String and ExpandString data (unexpanded).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub s: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub m: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub n: Option<i64>,
    /// Binary and None data, base64.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub b: Option<String>,
}

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

impl RegValueData {
    pub fn from_raw(name: &str, raw: &RawValue) -> Self {
        let mut data = RegValueData { name: name.to_string(), ..Default::default() };
        match raw.kind {
            REG_SZ | REG_EXPAND_SZ => {
                data.kind = raw.kind as i32;
                data.s = Some(decode_string(&raw.bytes));
            }
            REG_MULTI_SZ => {
                data.kind = KIND_MULTI_STRING;
                data.m = Some(decode_multi(&raw.bytes));
            }
            REG_DWORD if raw.bytes.len() >= 4 => {
                data.kind = KIND_DWORD;
                data.n = Some(i32::from_le_bytes(raw.bytes[..4].try_into().unwrap()) as i64);
            }
            REG_QWORD if raw.bytes.len() >= 8 => {
                data.kind = KIND_QWORD;
                data.n = Some(i64::from_le_bytes(raw.bytes[..8].try_into().unwrap()));
            }
            REG_NONE => {
                data.kind = KIND_NONE;
                data.b = Some(b64().encode(&raw.bytes));
            }
            _ => {
                // Binary and exotic types; written back as binary.
                data.kind = KIND_BINARY;
                data.b = Some(b64().encode(&raw.bytes));
            }
        }
        data
    }

    pub fn from_key(key: &RegKey, name: &str) -> Option<Self> {
        key.get_raw(name).ok().map(|raw| Self::from_raw(name, &raw))
    }

    pub fn string(name: &str, value: &str) -> Self {
        RegValueData { name: name.into(), kind: KIND_STRING, s: Some(value.into()), ..Default::default() }
    }

    pub fn expand_string(name: &str, value: &str) -> Self {
        RegValueData { name: name.into(), kind: KIND_EXPAND_STRING, s: Some(value.into()), ..Default::default() }
    }

    pub fn dword(name: &str, value: i64) -> Self {
        RegValueData { name: name.into(), kind: KIND_DWORD, n: Some(value), ..Default::default() }
    }

    pub fn binary(name: &str, value: &[u8]) -> Self {
        RegValueData { name: name.into(), kind: KIND_BINARY, b: Some(b64().encode(value)), ..Default::default() }
    }

    /// The bytes to write, with paths in text remapped.
    pub fn to_raw(&self, remap: Option<&PathRemapper>) -> RawValue {
        let text = |s: &str| remap.map(|r| r.remap(s)).unwrap_or_else(|| s.to_string());
        match self.kind {
            KIND_STRING | KIND_EXPAND_STRING => {
                RawValue { kind: self.kind as u32, bytes: encode_string(&text(self.s.as_deref().unwrap_or(""))) }
            }
            KIND_MULTI_STRING => {
                let values: Vec<String> = self.m.as_deref().unwrap_or(&[]).iter().map(|s| text(s)).collect();
                RawValue { kind: REG_MULTI_SZ, bytes: encode_multi(&values) }
            }
            KIND_DWORD => RawValue { kind: REG_DWORD, bytes: (self.n.unwrap_or(0) as i32).to_le_bytes().to_vec() },
            KIND_QWORD => RawValue { kind: REG_QWORD, bytes: self.n.unwrap_or(0).to_le_bytes().to_vec() },
            KIND_NONE => {
                RawValue { kind: REG_NONE, bytes: b64().decode(self.b.as_deref().unwrap_or("")).unwrap_or_default() }
            }
            _ => {
                RawValue { kind: REG_BINARY, bytes: b64().decode(self.b.as_deref().unwrap_or("")).unwrap_or_default() }
            }
        }
    }

    pub fn write_to(&self, key: &RegKey, remap: Option<&PathRemapper>) -> io::Result<()> {
        let raw = self.to_raw(remap);
        key.set_raw(&self.name, raw.kind, &raw.bytes)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RegKeyData {
    /// Path relative to the exported key; empty for the exported key itself.
    pub path: String,
    pub values: Vec<RegValueData>,
}

/// A registry subtree captured on the old PC, replayable on the new one.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RegistryExport {
    /// "HKCU" or "HKLM".
    pub root: String,
    pub path: String,
    pub keys: Vec<RegKeyData>,
    pub truncated: bool,
    /// Written for readers of the JSON, like Ferry 1.0 did.
    #[serde(skip_deserializing)]
    pub value_count: i32,
}

impl Default for RegistryExport {
    fn default() -> Self {
        Self { root: "HKCU".into(), path: String::new(), keys: Vec::new(), truncated: false, value_count: 0 }
    }
}

impl RegistryExport {
    pub fn value_count(&self) -> usize {
        self.keys.iter().map(|k| k.values.len()).sum()
    }
}

#[derive(Clone, Debug, Default)]
pub struct ApplyResult {
    pub keys_created: i32,
    pub values_written: i32,
    pub errors: Vec<String>,
}

/// (relative key path, value name) → include?
pub type ValueFilter<'a> = &'a dyn Fn(&str, &str) -> bool;

pub struct CaptureFilter<'a> {
    pub max_keys: usize,
    /// Relative subkey path → skip it (and everything under it)?
    pub skip_subkey: Option<&'a dyn Fn(&str) -> bool>,
    /// (relative key path, value name) → include?
    pub value_filter: Option<ValueFilter<'a>>,
    pub recursive: bool,
}

impl Default for CaptureFilter<'_> {
    fn default() -> Self {
        Self { max_keys: 20_000, skip_subkey: None, value_filter: None, recursive: true }
    }
}

/// Captures a key and its subkeys. Returns None when the key does not exist.
pub fn capture(base: &RegKey, root: &str, path: &str, filter: &CaptureFilter) -> Option<RegistryExport> {
    let key = base.open(path).ok()?;
    let mut export = RegistryExport { root: root.into(), path: path.into(), ..Default::default() };
    let mut stack: Vec<(RegKey, String)> = vec![(key, String::new())];
    while let Some((current, relative)) = stack.pop() {
        let mut data = RegKeyData { path: relative.clone(), values: Vec::new() };
        for name in current.value_names().unwrap_or_default() {
            if filter.value_filter.is_some_and(|f| !f(&relative, &name)) {
                continue;
            }
            if let Some(v) = RegValueData::from_key(&current, &name) {
                data.values.push(v);
            }
        }
        export.keys.push(data);
        if export.keys.len() >= filter.max_keys {
            export.truncated = true;
            break;
        }
        if !filter.recursive {
            continue;
        }
        for sub in current.subkey_names().unwrap_or_default().into_iter().rev() {
            let sub_relative = if relative.is_empty() { sub.clone() } else { format!(r"{relative}\{sub}") };
            if filter.skip_subkey.is_some_and(|f| f(&sub_relative)) {
                continue;
            }
            if let Ok(child) = current.open(&sub) {
                stack.push((child, sub_relative));
            }
        }
    }
    export.value_count = export.value_count() as i32;
    Some(export)
}

/// Where a registry change was made, in a form undo can reopen later even if the user's hive is mounted
/// somewhere else by then. Root is "HKLM", "HKCU" (the account running Ferry) or "USER" (by SID).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegLocation {
    pub root: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_path: Option<String>,
}

impl std::fmt::Display for RegLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.root == "USER" {
            write!(f, r"HKU\{}\{}", self.sid.as_deref().unwrap_or(""), self.path)
        } else {
            write!(f, r"{}\{}", self.root, self.path)
        }
    }
}

enum RootKey {
    Key(RegKey),
    Hive(Arc<UserHive>),
}

/// A base key that registry changes are applied under, plus how to describe paths under it for undo.
pub struct RegistryRoot {
    key: RootKey,
    root: String,
    prefix: String,
    sid: Option<String>,
    profile_path: Option<String>,
    /// "HKLM" or "HKCU", for paths captured from the old PC.
    pub logical_root: String,
}

impl RegistryRoot {
    pub fn machine() -> Self {
        Self {
            key: RootKey::Key(RegKey::hklm()),
            root: "HKLM".into(),
            prefix: String::new(),
            sid: None,
            profile_path: None,
            logical_root: "HKLM".into(),
        }
    }

    pub fn user(hive: Arc<UserHive>, profile_path: &str) -> Self {
        let sid = hive.sid.clone();
        Self {
            key: RootKey::Hive(hive),
            root: "USER".into(),
            prefix: String::new(),
            sid: Some(sid),
            profile_path: Some(profile_path.into()),
            logical_root: "HKCU".into(),
        }
    }

    /// A stand-in root under HKCU\Software\FerrySandbox for test restores that must not touch the real registry.
    pub fn sandbox(name: &str, logical_root: &str) -> io::Result<Self> {
        let path = format!(r"Software\FerrySandbox\{name}");
        Ok(Self {
            key: RootKey::Key(RegKey::hkcu().create(&path)?),
            root: "HKCU".into(),
            prefix: path,
            sid: None,
            profile_path: None,
            logical_root: logical_root.into(),
        })
    }

    pub fn key(&self) -> &RegKey {
        match &self.key {
            RootKey::Key(k) => k,
            RootKey::Hive(h) => &h.root,
        }
    }

    pub fn locate(&self, relative: &str) -> RegLocation {
        let path = if self.prefix.is_empty() {
            relative.to_string()
        } else if relative.is_empty() {
            self.prefix.clone()
        } else {
            format!(r"{}\{relative}", self.prefix)
        };
        RegLocation { root: self.root.clone(), path, sid: self.sid.clone(), profile_path: self.profile_path.clone() }
    }

    /// Opens the base key a location refers to (loading the user's hive if needed).
    pub fn open_base(location: &RegLocation) -> crate::Result<RegistryRoot> {
        match location.root.as_str() {
            "HKLM" => Ok(Self::machine()),
            "HKCU" => Ok(Self {
                key: RootKey::Key(RegKey::hkcu()),
                root: "HKCU".into(),
                prefix: String::new(),
                sid: None,
                profile_path: None,
                logical_root: "HKCU".into(),
            }),
            "USER" => {
                let sid = location.sid.clone().unwrap_or_default();
                let hive = UserHive::open(&sid, location.profile_path.as_deref().unwrap_or(""), true)?;
                Ok(Self::user(Arc::new(hive), location.profile_path.as_deref().unwrap_or("")))
            }
            other => Err(crate::Error::invalid(format!("Unknown registry root {other}."))),
        }
    }

    /// Writes an export at `target_path` (defaults to the exported path), merging with what is there.
    /// Every change is journaled for undo.
    pub fn apply(
        &self,
        export: &RegistryExport,
        journal: &dyn ChangeJournal,
        dry_run: bool,
        remap: Option<&PathRemapper>,
        target_path: Option<&str>,
    ) -> ApplyResult {
        let base_path = target_path.unwrap_or(&export.path);
        let mut result = ApplyResult::default();
        for key_data in &export.keys {
            let full_path = if key_data.path.is_empty() {
                base_path.to_string()
            } else {
                format!(r"{base_path}\{}", key_data.path)
            };
            if dry_run {
                result.values_written += key_data.values.len() as i32;
                continue;
            }
            let created_top = self.first_missing_ancestor(&full_path);
            let key = match self.key().create(&full_path) {
                Ok(k) => k,
                Err(e) => {
                    result.errors.push(format!("{full_path}: {}", crate::error::io_message(&e)));
                    continue;
                }
            };
            if let Some(top) = &created_top {
                journal.registry_key_created(self.locate(top));
                result.keys_created += 1;
            }
            let is_new_key = created_top.is_some();
            for value in &key_data.values {
                let new_raw = value.to_raw(remap);
                if !is_new_key {
                    let previous = RegValueData::from_key(&key, &value.name);
                    if previous.as_ref().is_some_and(|p| p.kind == value.kind && p.to_raw(None) == new_raw) {
                        continue;
                    }
                    journal.registry_value_changed(self.locate(&full_path), &value.name, previous);
                }
                match key.set_raw(&value.name, new_raw.kind, &new_raw.bytes) {
                    Ok(()) => result.values_written += 1,
                    Err(e) => {
                        result.errors.push(format!(r"{full_path}\{}: {}", value.name, crate::error::io_message(&e)))
                    }
                }
            }
        }
        result
    }

    /// Sets a single value with journaling. Returns false when it was already set to this.
    pub fn set_value(&self, path: &str, value: &RegValueData, journal: &dyn ChangeJournal) -> io::Result<bool> {
        let created_top = self.first_missing_ancestor(path);
        let key = self.key().create(path)?;
        let raw = value.to_raw(None);
        match created_top {
            Some(top) => journal.registry_key_created(self.locate(&top)),
            None => {
                let previous = RegValueData::from_key(&key, &value.name);
                if previous.as_ref().is_some_and(|p| p.kind == value.kind && p.to_raw(None) == raw) {
                    return Ok(false);
                }
                journal.registry_value_changed(self.locate(path), &value.name, previous);
            }
        }
        key.set_raw(&value.name, raw.kind, &raw.bytes)?;
        Ok(true)
    }

    /// The shortest prefix of `path` that does not exist yet, or None if it all exists.
    pub fn first_missing_ancestor(&self, path: &str) -> Option<String> {
        let mut current = String::new();
        for part in path.split('\\').filter(|p| !p.is_empty()) {
            if !current.is_empty() {
                current.push('\\');
            }
            current.push_str(part);
            if !self.key().exists(&current) {
                return Some(current);
            }
        }
        None
    }
}

/// A user's registry hive (their HKEY_CURRENT_USER). Uses HKU\<SID> when the user is signed in, otherwise loads
/// their NTUSER.DAT under HKU\Ferry_<SID> and unloads it when the last reference is dropped. Loading needs
/// admin rights.
pub struct UserHive {
    pub sid: String,
    /// The subkey of HKEY_USERS the hive is mounted at.
    pub mount_name: String,
    pub root: RegKey,
    loaded_by_us: bool,
}

impl UserHive {
    pub fn open(sid: &str, profile_path: &str, writable: bool) -> crate::Result<UserHive> {
        if let Some(existing) = try_open(sid, writable) {
            return Ok(UserHive { sid: sid.into(), mount_name: sid.into(), root: existing, loaded_by_us: false });
        }
        let mount = format!("Ferry_{sid}");
        // A previous run may have crashed with the hive still mounted; reuse and unload it.
        if let Some(stale) = try_open(&mount, writable) {
            return Ok(UserHive { sid: sid.into(), mount_name: mount, root: stale, loaded_by_us: true });
        }
        if !elevation::is_administrator() {
            return Err(crate::Error::msg(
                "Administrator rights are needed to read or change the settings of a user who is not signed in.",
            ));
        }
        let hive_file = Path::new(profile_path).join("NTUSER.DAT");
        if !hive_file.is_file() {
            return Err(crate::Error::msg(format!("The registry hive {} was not found.", hive_file.display())));
        }
        let result = process::run(
            process::system32("reg.exe"),
            &["load", &format!(r"HKU\{mount}"), &hive_file.to_string_lossy()],
            &CancelToken::new(),
            Some(Duration::from_secs(60)),
        )?;
        if !result.succeeded() {
            return Err(crate::Error::msg(format!(
                "Could not load the registry hive for {profile_path}: {}",
                result.combined_output().trim()
            )));
        }
        let root = try_open(&mount, writable).ok_or_else(|| {
            crate::Error::msg(format!("The registry hive for {profile_path} loaded but could not be opened."))
        })?;
        log::debug(format!(r"Loaded hive {} at HKU\{mount}", hive_file.display()));
        Ok(UserHive { sid: sid.into(), mount_name: mount, root, loaded_by_us: true })
    }

    pub fn open_user(user: &UserProfileInfo, writable: bool) -> crate::Result<UserHive> {
        Self::open(&user.sid, &user.profile_path, writable)
    }
}

fn try_open(name: &str, writable: bool) -> Option<RegKey> {
    let users = RegKey::hku();
    if writable && let Ok(k) = users.open_write(name) {
        return Some(k);
    }
    users.open(name).ok()
}

impl Drop for UserHive {
    fn drop(&mut self) {
        // Close our handle first: any handle left open inside the hive blocks the unload.
        let root = std::mem::replace(&mut self.root, RegKey { hkey: HKEY::default(), owned: false });
        drop(root);
        if !self.loaded_by_us {
            return;
        }
        for _ in 0..6 {
            let result = process::run(
                process::system32("reg.exe"),
                &["unload", &format!(r"HKU\{}", self.mount_name)],
                &CancelToken::new(),
                Some(Duration::from_secs(60)),
            );
            if result.as_ref().is_ok_and(|r| r.succeeded()) {
                log::debug(format!(r"Unloaded hive HKU\{}", self.mount_name));
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        log::warn(format!(
            r"Could not unload registry hive HKU\{}. It will be released at the next restart.",
            self.mount_name
        ));
    }
}

/// Keeps user hives open for the length of an operation so each is loaded at most once.
/// Open hives by SID, and why a SID's hive could not be opened.
type HiveState = (HashMap<String, Arc<UserHive>>, HashMap<String, String>);

pub struct HiveCache {
    writable: bool,
    state: Mutex<HiveState>,
}

impl HiveCache {
    pub fn new(writable: bool) -> Self {
        Self { writable, state: Mutex::new((HashMap::new(), HashMap::new())) }
    }

    /// The user's hive, or the reason it can't be opened.
    pub fn get(&self, user: &UserProfileInfo) -> Result<Arc<UserHive>, String> {
        let key = user.sid.to_ascii_uppercase();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(h) = state.0.get(&key) {
            return Ok(h.clone());
        }
        if let Some(e) = state.1.get(&key) {
            return Err(e.clone());
        }
        match UserHive::open_user(user, self.writable) {
            Ok(h) => {
                let h = Arc::new(h);
                state.0.insert(key, h.clone());
                Ok(h)
            }
            Err(e) => {
                let text = e.to_string();
                log::warn(format!("Registry for {}: {text}", user.account_name));
                state.1.insert(key, text.clone());
                Err(text)
            }
        }
    }

    /// Releases the cache's references; hives unload once nothing else holds them.
    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0.clear();
    }
}

impl Drop for HiveCache {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip_through_the_portable_form() {
        let key = RegKey::hkcu().create(r"Software\FerryRsTest\Values").unwrap();
        key.set_string("s", r"C:\Users\joe\x").unwrap();
        key.set_expand_string("e", r"%USERPROFILE%\y").unwrap();
        key.set_dword("d", 0xFFFF_FFFF).unwrap();
        key.set_multi("m", &["a".into(), "".into(), "b".into()]).unwrap();
        key.set_raw("b", REG_BINARY, &[1, 2, 3]).unwrap();
        key.set_raw("q", REG_QWORD, &7i64.to_le_bytes()).unwrap();
        let export =
            capture(&RegKey::hkcu(), "HKCU", r"Software\FerryRsTest\Values", &CaptureFilter::default()).unwrap();
        let values = &export.keys[0].values;
        let get = |n: &str| values.iter().find(|v| v.name == n).unwrap().clone();
        assert_eq!(get("s").s.as_deref(), Some(r"C:\Users\joe\x"));
        assert_eq!(get("e").kind, KIND_EXPAND_STRING);
        assert_eq!(get("d").n, Some(-1));
        assert_eq!(get("m").m.as_deref(), Some(&["a".to_string(), "".to_string(), "b".to_string()][..]));
        assert_eq!(get("b").b.as_deref(), Some("AQID"));
        assert_eq!(get("q").n, Some(7));
        let json = crate::json::to_text(&get("d"));
        assert!(json.contains("\"kind\": 4"), "{json}");
        RegKey::hkcu().delete_tree(r"Software\FerryRsTest").unwrap();
        assert!(!RegKey::hkcu().exists(r"Software\FerryRsTest"));
    }
}
