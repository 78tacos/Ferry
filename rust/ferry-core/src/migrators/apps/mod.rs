//! Installed programs: reinstalled with winget on the new PC, or (experimentally) copied as-is.

mod app_record;
mod app_registry_finder;
mod applications;
mod known_winget_ids;

pub use app_record::AppRecord;
pub use app_registry_finder::ServiceRecord;
pub use applications::ApplicationsMigrator;

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::GUID;

// TODO(shared): known_folders has no machine-wide folder lookup yet; this belongs there.
/// A shell folder of this PC (Windows, Program Files, the all-users Start menu…), or "" when Windows doesn't
/// have it, like .NET's Environment.GetFolderPath.
pub(crate) fn special_folder(id: &GUID) -> String {
    // SAFETY: SHGetKnownFolderPath returns a NUL-terminated string allocated with CoTaskMemAlloc, freed here once
    // copied.
    unsafe {
        match SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) {
            Ok(path) => {
                let text = path.to_string().unwrap_or_default();
                CoTaskMemFree(Some(path.0 as *const _));
                text
            }
            Err(_) => String::new(),
        }
    }
}

// TODO(shared): move with try_combine_under into infrastructure/package_paths.rs.
/// .NET's Path.Combine for two parts: `relative` alone when it is rooted, otherwise joined with one backslash.
pub(crate) fn path_combine(base: &str, relative: &str) -> String {
    if base.is_empty() {
        return relative.to_string();
    }
    if relative.is_empty() {
        return base.to_string();
    }
    let b = relative.as_bytes();
    if b[0] == b'\\' || b[0] == b'/' || (b.len() >= 2 && b[1] == b':') {
        return relative.to_string();
    }
    if base.ends_with(['\\', '/', ':']) { format!("{base}{relative}") } else { format!("{base}\\{relative}") }
}

// TODO(shared): infrastructure/package_paths.rs (with is_rooted, has_parent_segment, stays_under and
// trim_ending_separator below).
/// `root` plus `relative`, a path taken from the package. None when `relative` is rooted, has a ".." segment, or
/// would otherwise leave `root`: entry names are not authenticated, so they must not write outside the folder the
/// migrator chose. (Ferry 1.0's PackagePaths.TryCombineUnder.)
pub(crate) fn try_combine_under(root: &str, relative: &str) -> Option<String> {
    if root.is_empty() || is_rooted(relative) || has_parent_segment(relative) {
        return None;
    }
    // The same string Path.Combine produced before this check, so a path this program captured is unchanged.
    let combined = path_combine(root, relative);
    let root_full = std::path::absolute(root).ok()?;
    let candidate_full = std::path::absolute(combined.replace('/', "\\")).ok()?;
    stays_under(&root_full.to_string_lossy(), &candidate_full.to_string_lossy()).then_some(combined)
}

fn is_rooted(path: &str) -> bool {
    let b = path.as_bytes();
    // Path.Combine drops the destination when the relative part is rooted ("C:\...", "\Windows", "C:foo").
    !b.is_empty() && (b[0] == b'\\' || b[0] == b'/' || (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()))
}

/// Package paths use either separator. ".." anywhere in them walks out of the destination.
fn has_parent_segment(path: &str) -> bool {
    path.split(['\\', '/']).any(|segment| segment == "..")
}

/// True when `candidate` is `root` or a child of it, ignoring case and a trailing separator, so "C:\Dest\" contains
/// "c:\dest\file" and "C:\Dest" does not contain "C:\Destination".
fn stays_under(root: &str, candidate: &str) -> bool {
    let root = trim_ending_separator(root);
    let candidate = trim_ending_separator(candidate);
    if root.is_empty() {
        return false;
    }
    if crate::json::ci_eq(candidate, root) {
        return true;
    }
    let prefix = if root.ends_with(['\\', '/']) { root.to_string() } else { format!("{root}\\") };
    crate::infrastructure::paths::starts_with_ci(candidate, &prefix)
}

/// .NET's Path.TrimEndingDirectorySeparator: one trailing separator goes, unless it ends a root like "C:\".
fn trim_ending_separator(path: &str) -> &str {
    let is_root = crate::infrastructure::paths::path_root(path).is_some_and(|r| r.len() == path.len());
    if path.len() > 1 && path.ends_with(['\\', '/']) && !is_root { &path[..path.len() - 1] } else { path }
}

// TODO(shared): infrastructure/process.rs (ProcessRunner.FormatArguments).
/// The command line .NET's ProcessStartInfo.ArgumentList produces on Windows (its PasteArguments): each argument
/// is quoted when empty or when it has whitespace or a quote, so CommandLineToArgvW reads the same list back.
/// Undo stores this text and runs it later as a raw command line.
pub(crate) fn format_arguments<S: AsRef<str>>(arguments: &[S]) -> String {
    let mut out = String::new();
    for argument in arguments {
        let argument = argument.as_ref();
        if !out.is_empty() {
            out.push(' ');
        }
        if !argument.is_empty() && !argument.chars().any(|c| c.is_whitespace() || c == '"') {
            out.push_str(argument);
            continue;
        }
        out.push('"');
        let chars: Vec<char> = argument.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            i += 1;
            if c == '\\' {
                let mut slashes = 1;
                while i < chars.len() && chars[i] == '\\' {
                    i += 1;
                    slashes += 1;
                }
                if i == chars.len() {
                    // Doubled so the closing quote isn't escaped.
                    out.push_str(&"\\".repeat(slashes * 2));
                } else if chars[i] == '"' {
                    out.push_str(&"\\".repeat(slashes * 2 + 1));
                    out.push('"');
                    i += 1;
                } else {
                    out.push_str(&"\\".repeat(slashes));
                }
                continue;
            }
            if c == '"' {
                out.push_str("\\\"");
                continue;
            }
            out.push(c);
        }
        out.push('"');
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // TODO(shared): goes with format_arguments' tests in infrastructure/process.rs.
    /// CommandLineToArgvW rules, including the post-2008 "" inside quotes, so an undo line can be checked.
    pub(crate) fn parse_windows_arguments(command_line: &str) -> Vec<String> {
        let chars: Vec<char> = command_line.chars().collect();
        let mut args = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            while i < chars.len() && matches!(chars[i], ' ' | '\t') {
                i += 1;
            }
            if i >= chars.len() {
                break;
            }
            let mut current = String::new();
            let mut in_quotes = false;
            while i < chars.len() {
                let mut slashes = 0;
                while i < chars.len() && chars[i] == '\\' {
                    slashes += 1;
                    i += 1;
                }
                if i < chars.len() && chars[i] == '"' {
                    current.push_str(&"\\".repeat(slashes / 2));
                    if slashes % 2 == 0 {
                        if in_quotes && i + 1 < chars.len() && chars[i + 1] == '"' {
                            current.push('"');
                            i += 2;
                        } else {
                            in_quotes = !in_quotes;
                            i += 1;
                        }
                    } else {
                        current.push('"');
                        i += 1;
                    }
                } else {
                    current.push_str(&"\\".repeat(slashes));
                    if i >= chars.len() {
                        break;
                    }
                    let c = chars[i];
                    if !in_quotes && matches!(c, ' ' | '\t') {
                        break;
                    }
                    current.push(c);
                    i += 1;
                }
            }
            args.push(current);
        }
        args
    }

    #[test]
    fn arguments_are_quoted_like_dotnet_argument_lists() {
        assert_eq!(format_arguments(&["delete", "Spooler"]), "delete Spooler");
        assert_eq!(format_arguments(&["delete", "Print Spooler"]), r#"delete "Print Spooler""#);
        assert_eq!(format_arguments(&["delete", "foo\"bar"]), r#"delete "foo\"bar""#);
        assert_eq!(format_arguments(&["delete", "line\nbreak"]), "delete \"line\nbreak\"");
        assert_eq!(format_arguments(&["delete", ""]), r#"delete """#);
        assert_eq!(format_arguments(&[r"C:\Program Files\"]), r#""C:\Program Files\\""#);
        assert_eq!(format_arguments(&[r#"a\"b c"#]), r#""a\\\"b c""#);
        for argv in [
            vec!["x", r"C:\Program Files\App\", "tail"],
            vec![r#"a\\"b"#, "", "\t", r"\\server\share\"],
            vec!["ok\" binPath= C:\\Windows\\System32\\cmd.exe", "Display\" start= auto"],
        ] {
            assert_eq!(parse_windows_arguments(&format_arguments(&argv)), argv);
        }
    }

    #[test]
    fn package_paths_stay_inside_the_destination() {
        let parent = crate::packaging::tests::temp_dir("paths");
        let dest = parent.join("Dest").to_string_lossy().into_owned();
        std::fs::create_dir_all(&dest).unwrap();

        let inside = try_combine_under(&format!("{dest}\\"), r"notes\a.txt").unwrap();
        assert_eq!(inside, format!(r"{dest}\notes\a.txt"));
        assert!(try_combine_under(&format!("{dest}\\"), "notes/readme.txt").is_some());
        assert_eq!(try_combine_under(&dest, "").as_deref(), Some(dest.as_str()));

        assert_eq!(try_combine_under(&dest, r"..\outside.txt"), None);
        assert_eq!(try_combine_under(&dest, r"..\..\..\Windows\System32\x.dll"), None);
        assert_eq!(try_combine_under(&dest, r"sub\..\file.txt"), None);
        assert_eq!(try_combine_under(&dest, "sub/../file.txt"), None);
        assert_eq!(try_combine_under(r"C:\Users\alex\Documents", r"..\..\..\Windows\System32\x.dll"), None);
        assert_eq!(try_combine_under(r"C:\Users\alex\Documents", r"C:\Windows\System32\x.dll"), None);
        assert_eq!(try_combine_under(r"C:\Users\alex\Documents", r"\Windows\System32\x.dll"), None);
        assert_eq!(try_combine_under(r"C:\Users\alex\Documents", "C:foo"), None);
        assert_eq!(try_combine_under(&dest, &parent.join("outside.txt").to_string_lossy()), None);
        assert_eq!(try_combine_under("", "a.txt"), None);
        let _ = std::fs::remove_dir_all(parent);
    }

    #[test]
    fn combining_paths_follows_dotnet() {
        assert_eq!(path_combine(r"C:\", r"Apps\X"), r"C:\Apps\X");
        assert_eq!(path_combine(r"C:\Data", r"Apps\X"), r"C:\Data\Apps\X");
        assert_eq!(path_combine(r"C:\Data", r"\X"), r"\X");
        assert_eq!(path_combine(r"C:\Data", r"D:\X"), r"D:\X");
        assert_eq!(path_combine(r"C:\Data", ""), r"C:\Data");
        assert_eq!(trim_ending_separator(r"C:\"), r"C:\");
        assert_eq!(trim_ending_separator(r"C:\Dest\"), r"C:\Dest");
        assert!(stays_under(r"C:\Dest\", r"c:\dest\file"));
        assert!(!stays_under(r"C:\Dest", r"C:\Destination"));
        assert!(stays_under(r"C:\", r"C:\anything"));
    }
}
