//! Walks a folder tree for migration. Never follows junctions or symbolic links (Windows profiles are full of
//! legacy junctions that loop), and skips cloud-only placeholder files so OneDrive does not start downloading.

use std::collections::VecDeque;
use std::fs::{self, ReadDir};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::infrastructure::exclusions::ExclusionRules;
use crate::infrastructure::fs_util::{
    ATTR_DIRECTORY, ATTR_OFFLINE, ATTR_RECALL_ON_DATA_ACCESS, ATTR_RECALL_ON_OPEN, FileInfo,
};
use crate::packaging::FileMeta;
use crate::time::Timestamp;

#[derive(Clone, Debug)]
pub struct WalkEntry {
    pub full_path: PathBuf,
    /// Backslash-separated, relative to the walk's root.
    pub relative_path: String,
    pub is_directory: bool,
    pub length: i64,
    pub attributes: u32,
    pub created: Timestamp,
    pub modified: Timestamp,
}

impl WalkEntry {
    pub fn meta(&self) -> FileMeta {
        FileMeta { attributes: self.attributes, created: self.created, modified: self.modified, length: self.length }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WalkStats {
    pub bytes: i64,
    pub files: i32,
    pub directories: i32,
    pub cloud_only_skipped: i32,
    pub links_skipped: i32,
}

/// Attributes Windows sets on placeholders whose data lives in the cloud.
pub fn is_cloud_only(attributes: u32) -> bool {
    attributes & (ATTR_RECALL_ON_DATA_ACCESS | ATTR_RECALL_ON_OPEN | ATTR_OFFLINE) != 0
}

/// Enumerates files and directories under a root, parents before children. Inaccessible folders are skipped.
pub struct Walker<'a> {
    rules: Option<&'a ExclusionRules>,
    max_file_size: Option<i64>,
    pending: VecDeque<(PathBuf, String)>,
    current: Option<(ReadDir, String)>,
    pub stats: WalkStats,
}

impl<'a> Walker<'a> {
    pub fn new(root: &Path, rules: Option<&'a ExclusionRules>, max_file_size: Option<i64>) -> Self {
        let mut pending = VecDeque::new();
        if root.is_dir() {
            pending.push_back((root.to_path_buf(), String::new()));
        }
        Self { rules, max_file_size, pending, current: None, stats: WalkStats::default() }
    }

    /// Total size and file count of what the walk would return.
    pub fn measure(root: &Path, rules: Option<&ExclusionRules>) -> WalkStats {
        let mut walker = Walker::new(root, rules, None);
        for _ in walker.by_ref() {}
        walker.stats
    }

    fn excluded(&self, relative: &str) -> bool {
        self.rules.is_some_and(|r| r.is_excluded(relative))
    }
}

impl Iterator for Walker<'_> {
    type Item = WalkEntry;

    fn next(&mut self) -> Option<WalkEntry> {
        loop {
            if self.current.is_none() {
                let (dir, relative) = self.pending.pop_front()?;
                match fs::read_dir(&dir) {
                    Ok(rd) => self.current = Some((rd, relative)),
                    Err(_) => continue,
                }
            }
            let (rd, parent_relative) = self.current.as_mut().expect("set above");
            let Some(entry) = rd.next() else {
                self.current = None;
                continue;
            };
            let Ok(entry) = entry else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if parent_relative.is_empty() { name } else { format!("{parent_relative}\\{name}") };
            let Ok(file_type) = entry.file_type() else { continue };
            let Ok(metadata) = entry.metadata() else { continue };
            if self.excluded(&relative) {
                continue;
            }
            // Symbolic links and junctions (name surrogates), but not other reparse points such as OneDrive
            // placeholders.
            if file_type.is_symlink() {
                self.stats.links_skipped += 1;
                continue;
            }
            let attributes = metadata.file_attributes();
            let is_directory = attributes & ATTR_DIRECTORY != 0;
            let info = FileInfo::from_metadata(&metadata);
            if !is_directory {
                if is_cloud_only(attributes) {
                    self.stats.cloud_only_skipped += 1;
                    continue;
                }
                if self.max_file_size.is_some_and(|max| info.length > max) {
                    continue;
                }
                self.stats.files += 1;
                self.stats.bytes += info.length;
            } else {
                self.stats.directories += 1;
                self.pending.push_back((entry.path(), relative.clone()));
            }
            return Some(WalkEntry {
                full_path: entry.path(),
                relative_path: relative,
                is_directory,
                length: if is_directory { 0 } else { info.length },
                attributes,
                created: info.created,
                modified: info.modified,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_parents_first_and_honours_rules() {
        let root = crate::packaging::tests::temp_dir("walk");
        fs::create_dir_all(root.join(r"a\node_modules\x")).unwrap();
        fs::write(root.join(r"a\one.txt"), "1").unwrap();
        fs::write(root.join(r"a\node_modules\x\skip.js"), "x").unwrap();
        fs::write(root.join("b.tmp"), "t").unwrap();
        fs::write(root.join("c.txt"), "22").unwrap();
        let rules = ExclusionRules::new(&["node_modules"], true);
        let mut walker = Walker::new(&root, Some(&rules), None);
        let entries: Vec<String> = walker.by_ref().map(|e| e.relative_path).collect();
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert!(
            entries.iter().position(|e| e == "a").unwrap() < entries.iter().position(|e| e == r"a\one.txt").unwrap()
        );
        assert_eq!(walker.stats.files, 2);
        assert_eq!(walker.stats.bytes, 3);
        let _ = fs::remove_dir_all(root);
    }
}
