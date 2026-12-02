//! Migration files can be split into parts (name.ferry, name.ferry.002, name.ferry.003…) so they fit on FAT32
//! drives, which cannot hold files over 4 GB. Readers join the parts transparently.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use super::{MAGIC, MAX_HEADER_LENGTH, PackageHeader};
use crate::infrastructure::fs_util;
use crate::json;

/// Just under FAT32's 4 GiB file limit.
pub const FAT32_PART_SIZE: i64 = 4 * 1024 * 1024 * 1024 - 64 * 1024 * 1024;

pub fn part_path(base: &Path, part: u32) -> PathBuf {
    if part <= 1 {
        base.to_path_buf()
    } else {
        let mut s = base.as_os_str().to_os_string();
        s.push(format!(".{part:03}"));
        PathBuf::from(s)
    }
}

pub fn existing_parts(base: &Path) -> Vec<PathBuf> {
    (1..).map(|n| part_path(base, n)).take_while(|p| p.is_file()).collect()
}

pub fn total_size(base: &Path) -> u64 {
    existing_parts(base).iter().filter_map(|p| fs::metadata(p).ok()).map(|m| m.len()).sum()
}

/// The part size to use for a destination, or None when no splitting is needed.
pub fn auto_part_size(destination: &Path) -> Option<i64> {
    let full = std::path::absolute(destination).ok()?;
    let root = crate::infrastructure::paths::path_root(&full.to_string_lossy())?;
    if root.starts_with(r"\\") {
        return None;
    }
    let format = fs_util::volume_format(&root)?;
    (format.eq_ignore_ascii_case("FAT32") || format.eq_ignore_ascii_case("FAT")).then_some(FAT32_PART_SIZE)
}

pub fn open_write(base: &Path, part_size: Option<i64>) -> io::Result<Box<dyn Write + Send>> {
    // Leftover parts from an earlier, longer file with the same name would be read back as garbage.
    let mut n = 2;
    while part_path(base, n).is_file() {
        fs::remove_file(part_path(base, n))?;
        n += 1;
    }
    Ok(match part_size {
        Some(size) => Box::new(SplitFileWriter {
            base: base.to_path_buf(),
            part_size: size as u64,
            current: create_part(base)?,
            part: 1,
            written: 0,
        }),
        None => Box::new(create_part(base)?),
    })
}

/// Opens a package for reading, joining its parts only if its header says it was written in parts, so stray
/// .002 files left next to a single-file package from an older migration are never read as part of it.
pub fn open_read(base: &Path) -> io::Result<Box<dyn Read + Send>> {
    Ok(if is_split(base) {
        Box::new(SplitFileReader { base: base.to_path_buf(), current: Some(open_part(base)?), part: 1 })
    } else {
        Box::new(open_part(base)?)
    })
}

fn is_split(base: &Path) -> bool {
    if !part_path(base, 2).is_file() {
        return false;
    }
    let read = || -> Option<bool> {
        let mut f = open_part(base).ok()?;
        let mut prefix = [0u8; 12];
        f.read_exact(&mut prefix).ok()?;
        let length = i32::from_le_bytes(prefix[8..].try_into().ok()?);
        if &prefix[..8] != MAGIC || length <= 0 || length > MAX_HEADER_LENGTH {
            return Some(false);
        }
        let mut header = vec![0u8; length as usize];
        f.read_exact(&mut header).ok()?;
        let header: PackageHeader = json::from_bytes(&header).ok()?;
        Some(header.split_part_size.is_some_and(|s| s > 0))
    };
    // On any problem, let the package reader report the real one.
    read().unwrap_or(false)
}

fn create_part(path: &Path) -> io::Result<File> {
    File::create(path)
}

fn open_part(path: &Path) -> io::Result<File> {
    fs_util::open_shared_read(path)
}

struct SplitFileWriter {
    base: PathBuf,
    part_size: u64,
    current: File,
    part: u32,
    written: u64,
}

impl Write for SplitFileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.written >= self.part_size {
            self.current.flush()?;
            self.part += 1;
            self.current = create_part(&part_path(&self.base, self.part))?;
            self.written = 0;
        }
        let n = (buf.len() as u64).min(self.part_size - self.written) as usize;
        let n = self.current.write(&buf[..n])?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.current.flush()
    }
}

struct SplitFileReader {
    base: PathBuf,
    current: Option<File>,
    part: u32,
}

impl Read for SplitFileReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while let Some(f) = self.current.as_mut() {
            let n = f.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            self.part += 1;
            let next = part_path(&self.base, self.part);
            self.current = if next.is_file() { Some(open_part(&next)?) } else { None };
        }
        Ok(0)
    }
}
