//! Windows path helpers that work on text, the way Ferry's migrators handle paths from another PC
//! (which need not exist here). Comparisons ignore case, and '/' is treated like '\'.

use std::path::Path;

use crate::json::ci_eq;

/// The root of a path, like .NET's Path.GetPathRoot: "C:\" for "C:\x", "\\server\share" for UNC paths,
/// "\\?\C:\" for long paths. None for relative paths.
pub fn path_root(path: &str) -> Option<String> {
    let p = path.replace('/', "\\");
    let b = p.as_bytes();
    if let Some(rest) = p.strip_prefix(r"\\?\").or_else(|| p.strip_prefix(r"\\.\")) {
        if rest.len() >= 2 && rest.as_bytes()[1] == b':' {
            return Some(format!("{}{}\\", &p[..4], &rest[..2]));
        }
        if let Some(unc) = rest.strip_prefix(r"UNC\") {
            let parts: Vec<&str> = unc.splitn(3, '\\').collect();
            return (parts.len() >= 2).then(|| format!(r"{}UNC\{}\{}", &p[..4], parts[0], parts[1]));
        }
        return Some(p[..4].to_string());
    }
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        return Some(if b.len() >= 3 && b[2] == b'\\' { p[..3].to_string() } else { p[..2].to_string() });
    }
    if let Some(unc) = p.strip_prefix(r"\\") {
        let parts: Vec<&str> = unc.splitn(3, '\\').collect();
        return match parts.as_slice() {
            [server, share, ..] if !server.is_empty() && !share.is_empty() => Some(format!(r"\\{server}\{share}")),
            [server] | [server, _] if !server.is_empty() => Some(format!(r"\\{server}")),
            _ => None,
        };
    }
    if p.starts_with('\\') {
        return Some("\\".into());
    }
    None
}

/// Backslashes throughout and no trailing separator (except on a drive root like "C:\").
pub fn normalize(path: &str) -> String {
    let mut p = path.replace('/', "\\");
    while p.len() > 1 && p.ends_with('\\') && !(p.len() == 3 && p.as_bytes()[1] == b':') {
        p.pop();
    }
    p
}

/// True when `path` is `root` itself or inside it.
pub fn is_under(path: &Path, root: &Path) -> bool {
    is_under_str(&path.to_string_lossy(), &root.to_string_lossy())
}

pub fn is_under_str(path: &str, root: &str) -> bool {
    relative_to(path, root).is_some()
}

/// The part of `path` below `root` ("" when they are the same), or None when it isn't inside it.
pub fn relative_to(path: &str, root: &str) -> Option<String> {
    let p = normalize(path);
    let r = normalize(root);
    if p.len() < r.len() || !p.is_char_boundary(r.len()) || !ci_eq(&p[..r.len()], &r) {
        return None;
    }
    let rest = &p[r.len()..];
    if rest.is_empty() {
        return Some(String::new());
    }
    if r.ends_with('\\') {
        return Some(rest.to_string());
    }
    rest.strip_prefix('\\').map(str::to_string)
}

/// `text` made safe to use inside one file or folder name: characters Windows doesn't allow in names, and control
/// characters, become '_'; surrounding spaces and trailing dots go; it is cut to `max_chars`. `fallback` when
/// nothing usable is left (".." included).
pub fn safe_name_part(text: &str, max_chars: usize, fallback: &str) -> String {
    let cleaned: String =
        text.chars()
            .take(max_chars)
            .map(|c| {
                if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                    '_'
                } else {
                    c
                }
            })
            .collect();
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() { fallback.to_string() } else { trimmed.to_string() }
}

/// Joins path parts with backslashes.
pub fn join(base: &str, rest: &str) -> String {
    if base.is_empty() {
        return rest.replace('/', "\\");
    }
    if rest.is_empty() {
        return base.to_string();
    }
    let rest = rest.replace('/', "\\");
    let rest = rest.trim_start_matches('\\');
    if base.ends_with('\\') || base.ends_with('/') { format!("{base}{rest}") } else { format!("{base}\\{rest}") }
}

/// Replaces a leading `from` with `to` when `path` is inside `from`.
pub fn rebase(path: &str, from: &str, to: &str) -> Option<String> {
    relative_to(path, from).map(|rel| if rel.is_empty() { to.to_string() } else { join(to, &rel) })
}

/// The last component of a path ("" for a root).
pub fn file_name(path: &str) -> &str {
    let trimmed = path.trim_end_matches(['\\', '/']);
    trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed)
}

/// Everything but the last component, or None at a root.
pub fn parent(path: &str) -> Option<String> {
    let p = normalize(path);
    let root = path_root(&p);
    if let Some(r) = &root {
        if ci_eq(r.trim_end_matches('\\'), p.trim_end_matches('\\')) {
            return None;
        }
    }
    let i = p.rfind('\\')?;
    let parent = &p[..i];
    match root {
        Some(r) if parent.len() <= r.trim_end_matches('\\').len() => Some(r),
        _ if parent.is_empty() => None,
        _ => Some(parent.to_string()),
    }
}

/// The extension including the dot (".txt"), or "" when there is none.
pub fn extension(path: &str) -> &str {
    let name = file_name(path);
    match name.rfind('.') {
        Some(i) if i + 1 < name.len() => &name[i..],
        _ => "",
    }
}

/// The file name without its extension.
pub fn file_stem(path: &str) -> &str {
    let name = file_name(path);
    let ext = extension(path);
    &name[..name.len() - ext.len()]
}

/// Case-insensitive starts_with.
pub fn starts_with_ci(text: &str, prefix: &str) -> bool {
    text.len() >= prefix.len() && text.is_char_boundary(prefix.len()) && ci_eq(&text[..prefix.len()], prefix)
}

/// Case-insensitive ends_with.
pub fn ends_with_ci(text: &str, suffix: &str) -> bool {
    text.len() >= suffix.len()
        && text.is_char_boundary(text.len() - suffix.len())
        && ci_eq(&text[text.len() - suffix.len()..], suffix)
}

/// Case-insensitive search; the byte offset of the first match.
pub fn find_ci(text: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let lt = text.to_lowercase();
    let ln = needle.to_lowercase();
    if lt.len() != text.len() {
        return text.find(needle);
    }
    lt.find(&ln)
}

pub fn contains_ci(text: &str, needle: &str) -> bool {
    find_ci(text, needle).is_some()
}

/// Case-insensitive replacement of every occurrence of `from` in `text`.
pub fn replace_ci(text: &str, from: &str, to: &str) -> String {
    if from.is_empty() {
        return text.to_string();
    }
    let lower_text = text.to_lowercase();
    let lower_from = from.to_lowercase();
    if lower_text.len() != text.len() || lower_from.len() != from.len() {
        // Lower-casing changed byte lengths (rare non-ASCII); fall back to an exact replacement.
        return text.replace(from, to);
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (i, _) in lower_text.match_indices(&lower_from) {
        if i < last {
            continue;
        }
        out.push_str(&text[last..i]);
        out.push_str(to);
        last = i + from.len();
    }
    out.push_str(&text[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_parts_cannot_carry_separators_or_parent_steps() {
        assert_eq!(safe_name_part("OLDPC", 63, "old PC"), "OLDPC");
        assert_eq!(safe_name_part(r"..\..\evil", 63, "old PC"), ".._.._evil");
        assert_eq!(safe_name_part("a/b:c*d", 63, "old PC"), "a_b_c_d");
        assert_eq!(safe_name_part("line\r\n[Profile0]", 63, "old PC"), "line__[Profile0]");
        assert_eq!(safe_name_part("..", 63, "old PC"), "old PC");
        assert_eq!(safe_name_part(" PC. ", 63, "old PC"), "PC");
        assert_eq!(safe_name_part("", 63, "old PC"), "old PC");
        assert_eq!(safe_name_part(&"x".repeat(100), 63, "old PC").len(), 63);
    }

    #[test]
    fn roots_and_relations() {
        assert_eq!(path_root(r"C:\Users\joe").as_deref(), Some(r"C:\"));
        assert_eq!(path_root(r"\\srv\share\x").as_deref(), Some(r"\\srv\share"));
        assert_eq!(path_root("relative"), None);
        assert_eq!(relative_to(r"C:\Users\Joe\Docs\a.txt", r"c:\users\joe").as_deref(), Some(r"Docs\a.txt"));
        assert_eq!(relative_to(r"C:\Users\Joey", r"C:\Users\Joe"), None);
        assert_eq!(relative_to(r"C:\x", r"C:\").as_deref(), Some("x"));
        assert_eq!(rebase(r"D:\Data\a\b.txt", r"D:\Data", r"C:\Data").as_deref(), Some(r"C:\Data\a\b.txt"));
        assert_eq!(parent(r"C:\a\b").as_deref(), Some(r"C:\a"));
        assert_eq!(parent(r"C:\a").as_deref(), Some(r"C:\"));
        assert_eq!(parent(r"C:\"), None);
        assert_eq!(extension(r"C:\a\b.TXT"), ".TXT");
        assert_eq!(file_stem(r"C:\a\b.tar.gz"), "b.tar");
        assert_eq!(replace_ci(r"C:\USERS\joe\x", r"c:\users\joe", r"C:\Users\Jane"), r"C:\Users\Jane\x");
    }
}
