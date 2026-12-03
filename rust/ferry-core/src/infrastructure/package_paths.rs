//! Joins a path taken from a migration package onto a folder the migrator chose. Entry names are not
//! authenticated (an unencrypted file is accepted as-is), so a rooted path or a ".." segment must not be able to
//! write outside that folder.

use std::path::Path;

use super::paths;

/// `root` plus `relative`. None when `relative` is rooted, contains a ".." segment, or the full path of the result
/// leaves `root`.
pub fn try_combine_under(root: &str, relative: &str) -> Option<String> {
    if root.is_empty() || is_rooted(relative) || has_parent_segment(relative) {
        return None;
    }
    // Same string a plain join produced before this check, so a path this program captured is unchanged.
    let combined = paths::join(root, relative);
    let root_full = std::path::absolute(Path::new(root)).ok()?;
    let combined_full = std::path::absolute(Path::new(&combined.replace('/', "\\"))).ok()?;
    stays_under(&root_full.to_string_lossy(), &combined_full.to_string_lossy()).then_some(combined)
}

/// Joining drops the destination when the relative part is rooted ("C:\...", "\Windows", "C:foo").
pub fn is_rooted(path: &str) -> bool {
    let b = path.as_bytes();
    !b.is_empty() && (b[0] == b'\\' || b[0] == b'/' || (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()))
}

/// Package paths use either separator. ".." anywhere in them walks out of the destination.
fn has_parent_segment(path: &str) -> bool {
    path.split(['\\', '/']).any(|segment| segment == "..")
}

/// True when `candidate` is `root` or a child of it. Trailing separators are ignored and the comparison is
/// case-insensitive, so "C:\Dest\" contains "c:\dest\file" and "C:\Dest" does not contain "C:\Destination".
fn stays_under(root: &str, candidate: &str) -> bool {
    let root = root.trim_end_matches('\\');
    let candidate = candidate.trim_end_matches('\\');
    if root.is_empty() {
        return false;
    }
    candidate.eq_ignore_ascii_case(root) || paths::starts_with_ci(candidate, &format!("{root}\\"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ported from Ferry 1.0's PackagePathTests.
    #[test]
    fn relative_paths_stay_inside_the_destination() {
        let parent = crate::test_support::new_folder("paths");
        let dest = parent.join("Dest");
        std::fs::create_dir_all(&dest).unwrap();
        let dest = dest.to_string_lossy().into_owned();

        let inside = try_combine_under(&format!("{dest}\\"), r"notes\a.txt").unwrap();
        assert!(paths::ends_with_ci(&inside, r"Dest\notes\a.txt"), "{inside}");
        assert!(try_combine_under(&format!("{dest}\\"), "notes/readme.txt").is_some());
        assert!(try_combine_under(&dest, "").is_some());
        assert!(try_combine_under(&dest, "a..b.txt").is_some());

        assert!(try_combine_under(&dest, r"..\outside.txt").is_none());
        assert!(try_combine_under(&dest, "../outside.txt").is_none());
        assert!(try_combine_under(&dest, r"..\..\..\Windows\System32\x.dll").is_none());
        assert!(try_combine_under(&dest, r"sub\..\file.txt").is_none());
        assert!(try_combine_under(r"C:\Users\alex\Documents", r"..\..\..\Windows\System32\x.dll").is_none());
        assert!(try_combine_under(r"C:\Users\alex\Documents", r"C:\Windows\System32\x.dll").is_none());
        assert!(try_combine_under(r"C:\Users\alex\Documents", "C:foo.txt").is_none());
        assert!(try_combine_under(r"C:\Users\alex\Documents", r"\Windows\System32\x.dll").is_none());
        assert!(try_combine_under(r"C:\Users\alex\Documents", r"\\server\share\x").is_none());
        assert!(try_combine_under(&dest, &parent.join("outside.txt").to_string_lossy()).is_none());
        assert!(try_combine_under("", "a.txt").is_none());
    }

    #[test]
    fn a_sibling_with_a_longer_name_is_not_inside() {
        assert!(stays_under(r"C:\Dest", r"C:\Dest\file"));
        assert!(stays_under(r"C:\Dest\", r"c:\dest"));
        assert!(!stays_under(r"C:\Dest", r"C:\Destination\file"));
        assert!(stays_under(r"C:\", r"C:\anything"));
    }
}
