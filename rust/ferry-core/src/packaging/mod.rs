//! The .ferry format, shared by migration files and network transfers.
//!
//! ```text
//!   "FERRYPK1" | i32 headerLength | PackageHeader JSON (plaintext)
//!   body: [AES-256-GCM segments, if encrypted] carrying a sequence of records:
//!     0x01 Entry: i32 len | EntryHeader JSON | 8-byte header check | (content chunks…)?
//!          chunk: i32 n > 0 → n raw bytes; n < 0 → i32 rawLength + (-n) Brotli bytes; n == 0 → end + 32-byte SHA-256
//!     0x02 End:   i32 len | PackageFooter JSON | 8-byte header check
//! ```
//! All integers are little-endian. The header check (the first 8 bytes of the JSON's SHA-256) catches damaged
//! names and ids even in unencrypted files. Everything is written strictly sequentially so the same format
//! streams over a socket and restores on the fly. Byte-for-byte compatible with Ferry 1.0.

pub mod crypto;
pub mod reader;
pub mod split;
pub mod writer;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::json::CiMap;
use crate::string_enum;
use crate::time::Timestamp;

pub use reader::{CaptureInfo, PackageEntry, PackageReader};
pub use writer::{FileMeta, PackageWriter};

pub const MAGIC: &[u8; 8] = b"FERRYPK1";
pub const CURRENT_VERSION: i32 = 1;
pub const CHUNK_SIZE: usize = 1 << 20;
pub const ENTRY_RECORD: u8 = 0x01;
pub const END_RECORD: u8 = 0x02;
pub const MAX_HEADER_LENGTH: i32 = 16 << 20;
/// Chunk length that marks an entry abandoned by the writer (its source could not be read to the end).
pub const ABORTED_CHUNK: i32 = i32::MIN;
pub const HEADER_CHECK_LENGTH: usize = 8;
pub const FILE_EXTENSION: &str = ".ferry";
/// Name of the first entry in every package: the inventory of what it contains.
pub const MANIFEST_ENTRY: &str = "manifest/inventory.json";
pub const CAPTURE_INFO_ENTRY: &str = "manifest/capture.json";

pub(crate) fn header_check(bytes: &[u8]) -> [u8; HEADER_CHECK_LENGTH] {
    let hash = Sha256::digest(bytes);
    let mut check = [0u8; HEADER_CHECK_LENGTH];
    check.copy_from_slice(&hash[..HEADER_CHECK_LENGTH]);
    check
}

/// Extensions whose content is already compressed; Brotli is not attempted on them.
pub fn is_incompressible(name: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        "jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif", "mp3", "m4a", "aac", "ogg", "opus", "flac", "wma",
        "mp4", "m4v", "mov", "mkv", "avi", "wmv", "webm", "zip", "7z", "rar", "gz", "tgz", "bz2", "xz", "zst", "cab",
        "docx", "xlsx", "pptx", "docm", "xlsm", "pptm", "odt", "ods", "odp", "epub", "jar", "apk", "msi", "msix",
        "appx", "nupkg", "iso", "vhd", "vhdx", "jfif", "pdf",
    ];
    let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match file.rfind('.') {
        Some(i) if i + 1 < file.len() => {
            let ext = &file[i + 1..];
            EXTENSIONS.iter().any(|e| e.eq_ignore_ascii_case(ext))
        }
        _ => false,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PackageHeader {
    pub format_version: i32,
    pub package_id: Uuid,
    pub created_utc: Timestamp,
    pub source_computer: String,
    pub app_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encryption: Option<EncryptionInfo>,
    pub compressed: bool,
    /// Set when the file was written in parts (name.ferry.002, …); readers only join parts when it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split_part_size: Option<i64>,
}

impl Default for PackageHeader {
    fn default() -> Self {
        Self {
            format_version: CURRENT_VERSION,
            package_id: Uuid::new_v4(),
            created_utc: Timestamp::now(),
            source_computer: String::new(),
            app_version: String::new(),
            encryption: None,
            compressed: true,
            split_part_size: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct EncryptionInfo {
    pub algorithm: String,
    pub kdf: String,
    pub iterations: i32,
    pub salt: String,
    pub nonce_prefix: String,
    /// HMAC of a constant under the key, so a wrong password is reported clearly instead of as corruption.
    pub key_check: String,
    pub segment_size: i32,
}

impl Default for EncryptionInfo {
    fn default() -> Self {
        Self {
            algorithm: "AES-256-GCM-STREAM".into(),
            kdf: "PBKDF2-SHA256".into(),
            iterations: 0,
            salt: String::new(),
            nonce_prefix: String::new(),
            key_check: String::new(),
            segment_size: 0,
        }
    }
}

string_enum! {
    pub enum EntryKind {
        /// A file with content and file-system metadata.
        File,
        /// A directory (no content), so empty folders survive.
        Directory,
        /// Migrator data (JSON, exported settings) with content.
        Data,
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct EntryHeader {
    /// "<migratorId>/…" path inside the package.
    #[serde(rename = "n")]
    pub name: String,
    /// The inventory item this entry belongs to, so restore can honour per-item selection.
    #[serde(rename = "i")]
    pub item_id: String,
    #[serde(rename = "k")]
    pub kind: EntryKind,
    #[serde(rename = "l")]
    pub length: i64,
    #[serde(rename = "a")]
    pub attributes: i32,
    #[serde(rename = "c")]
    pub created_ticks: i64,
    #[serde(rename = "w")]
    pub modified_ticks: i64,
    /// Extra migrator metadata, e.g. the original path on the old PC.
    #[serde(rename = "p", skip_serializing_if = "Option::is_none")]
    pub meta: Option<CiMap>,
}

impl EntryHeader {
    pub fn has_content(&self) -> bool {
        self.kind != EntryKind::Directory
    }

    pub fn get_meta(&self, key: &str) -> Option<&str> {
        self.meta.as_ref()?.get(key)
    }

    pub fn created(&self) -> Timestamp {
        Timestamp(self.created_ticks)
    }

    pub fn modified(&self) -> Timestamp {
        Timestamp(self.modified_ticks)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PackageFooter {
    pub entry_count: i32,
    pub content_bytes: i64,
    pub completed_utc: Timestamp,
    pub cancelled: bool,
}

impl Default for PackageFooter {
    fn default() -> Self {
        Self { entry_count: 0, content_bytes: 0, completed_utc: Timestamp::now(), cancelled: false }
    }
}

/// Joins name parts with '/'. Relative paths inside a part keep their backslashes.
pub fn entry_name(parts: &[&str]) -> String {
    parts.iter().filter(|p| !p.is_empty()).copied().collect::<Vec<_>>().join("/")
}

/// The remainder of `name` after "`prefix`/", or None if it doesn't start with it.
pub fn entry_after<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    if name.len() > prefix.len() + 1 && name.starts_with(prefix) && name.as_bytes()[prefix.len()] == b'/' {
        Some(&name[prefix.len() + 1..])
    } else {
        None
    }
}

/// Splits off the first '/'-separated segment: "a/b/c" → ("a", "b/c").
pub fn entry_split_first(name: &str) -> (&str, &str) {
    match name.find('/') {
        Some(i) => (&name[..i], &name[i + 1..]),
        None => (name, ""),
    }
}

#[cfg(test)]
pub(crate) mod tests;
