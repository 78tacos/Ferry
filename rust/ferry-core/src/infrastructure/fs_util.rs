//! File-system helpers: shared opens, Windows metadata (attributes, creation time), volumes.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{
    FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetVolumeInformationW,
    SetFileAttributesW,
};
use windows::core::HSTRING;

use crate::time::Timestamp;

pub const ATTR_READONLY: u32 = 0x1;
pub const ATTR_HIDDEN: u32 = 0x2;
pub const ATTR_SYSTEM: u32 = 0x4;
pub const ATTR_DIRECTORY: u32 = 0x10;
pub const ATTR_ARCHIVE: u32 = 0x20;
pub const ATTR_NORMAL: u32 = 0x80;
pub const ATTR_TEMPORARY: u32 = 0x100;
pub const ATTR_REPARSE_POINT: u32 = 0x400;
pub const ATTR_OFFLINE: u32 = 0x1000;
pub const ATTR_NOT_CONTENT_INDEXED: u32 = 0x2000;
pub const ATTR_RECALL_ON_OPEN: u32 = 0x40000;
pub const ATTR_RECALL_ON_DATA_ACCESS: u32 = 0x400000;

const SHARE_ALL: u32 = FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0;

/// Child directories of `path`, shared by the file and settings scans. Empty when the path is missing or cannot be
/// read. Symbolic links and junctions are left out, and so is an entry whose type cannot be read.
pub fn safe_directories(path: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(path) else { return Vec::new() };
    entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink())).map(|e| e.path()).collect()
}

/// Opens a file for reading even while another program has it open for writing or deletion.
pub fn open_shared_read(path: &Path) -> io::Result<File> {
    OpenOptions::new().read(true).share_mode(SHARE_ALL).open(path)
}

/// Attributes, creation and last-write times, and length, as stored in packages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileInfo {
    pub attributes: u32,
    pub created: Timestamp,
    pub modified: Timestamp,
    pub length: i64,
}

impl FileInfo {
    pub fn from_metadata(m: &fs::Metadata) -> Self {
        Self {
            attributes: m.file_attributes(),
            created: Timestamp::from_filetime(m.creation_time() as i64),
            modified: Timestamp::from_filetime(m.last_write_time() as i64),
            length: m.file_size() as i64,
        }
    }

    pub fn is_dir(&self) -> bool {
        self.attributes & ATTR_DIRECTORY != 0
    }

    pub fn meta(&self) -> crate::packaging::FileMeta {
        crate::packaging::FileMeta {
            attributes: self.attributes,
            created: self.created,
            modified: self.modified,
            length: self.length,
        }
    }
}

/// Metadata without following a final symlink or junction.
pub fn file_info(path: &Path) -> io::Result<FileInfo> {
    fs::symlink_metadata(path).map(|m| FileInfo::from_metadata(&m))
}

pub fn set_attributes(path: &Path, attributes: u32) -> io::Result<()> {
    unsafe { SetFileAttributesW(&HSTRING::from(path.as_os_str()), FILE_FLAGS_AND_ATTRIBUTES(attributes)) }
        .map_err(win_err)
}

/// Sets creation and last-write times on a file or directory.
pub fn set_times(path: &Path, created: Option<Timestamp>, modified: Option<Timestamp>) -> io::Result<()> {
    let is_dir = fs::symlink_metadata(path).map(|m| m.is_dir()).unwrap_or(false);
    let mut options = OpenOptions::new();
    options.access_mode(0x100 /* FILE_WRITE_ATTRIBUTES */).share_mode(SHARE_ALL);
    if is_dir {
        options.custom_flags(0x0200_0000 /* FILE_FLAG_BACKUP_SEMANTICS */);
    }
    let file = options.open(path)?;
    set_times_on(&file, created, modified)
}

/// Sets creation and last-write times on an open file (saves reopening it, which antivirus would scan again).
pub fn set_times_on(file: &File, created: Option<Timestamp>, modified: Option<Timestamp>) -> io::Result<()> {
    use std::os::windows::fs::FileTimesExt;
    let mut times = fs::FileTimes::new();
    if let Some(m) = modified.filter(|t| t.0 > 0) {
        times = times.set_modified(m.to_system_time());
    }
    if let Some(c) = created.filter(|t| t.0 > 0) {
        times = times.set_created(c.to_system_time());
    }
    file.set_times(times)
}

/// The file system of a volume ("NTFS", "FAT32", "exFAT"), or None when it can't be read.
pub fn volume_format(root: &str) -> Option<String> {
    let mut root = root.to_string();
    if !root.ends_with('\\') {
        root.push('\\');
    }
    let mut name = [0u16; 64];
    unsafe { GetVolumeInformationW(&HSTRING::from(root.as_str()), None, None, None, None, Some(&mut name)) }.ok()?;
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    Some(String::from_utf16_lossy(&name[..len]))
}

/// A `windows` error as an `io::Error` with the same OS error code.
pub fn win_err(e: windows::core::Error) -> io::Error {
    let code = e.code().0 as u32;
    // HRESULT_FROM_WIN32 wraps Win32 codes as 0x8007xxxx.
    if code & 0xFFFF_0000 == 0x8007_0000 {
        io::Error::from_raw_os_error((code & 0xFFFF) as i32)
    } else {
        io::Error::other(e.message())
    }
}

/// Number of hard links to a file, or 0 if it can't be read.
pub fn link_count(path: &Path) -> u32 {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    let Ok(file) = open_shared_read(path) else { return 0 };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    match unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) } {
        Ok(()) => info.nNumberOfLinks,
        Err(_) => 0,
    }
}
