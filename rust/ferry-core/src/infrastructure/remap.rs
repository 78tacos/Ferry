//! Rewrites old-PC paths to new-PC paths inside strings: registry values, shortcuts, JSON and INI settings.
//! "C:\Users\olduser\Documents\x" → "C:\Users\newuser\OneDrive\Documents\x". Longer (more specific) prefixes
//! win, matches are case-insensitive and only at a path boundary, so C:\Users\joe never rewrites C:\Users\joey.

#[derive(Clone, Debug, Default)]
pub struct PathRemapper {
    /// (from, to) as characters, longest `from` first once sorted.
    pairs: Vec<(Vec<char>, String)>,
    sorted: bool,
}

fn chars_eq_ci(a: char, b: char) -> bool {
    a == b || a.eq_ignore_ascii_case(&b) || (!a.is_ascii() && a.to_lowercase().eq(b.to_lowercase()))
}

fn starts_with_ci(text: &[char], at: usize, prefix: &[char]) -> bool {
    at + prefix.len() <= text.len() && text[at..at + prefix.len()].iter().zip(prefix).all(|(a, b)| chars_eq_ci(*a, *b))
}

impl PathRemapper {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    pub fn add(&mut self, from: &str, to: &str) -> &mut Self {
        let from = from.trim_end_matches(['\\', '/']);
        let to = to.trim_end_matches(['\\', '/']);
        if from.chars().count() < 3 || crate::json::ci_eq(from, to) {
            return self;
        }
        let from_chars: Vec<char> = from.chars().collect();
        if self.pairs.iter().any(|(f, _)| f.len() == from_chars.len() && starts_with_ci(f, 0, &from_chars)) {
            return self;
        }
        self.pairs.push((from_chars, to.to_string()));
        // Forward-slash form (C:/Users/x) and JSON-escaped form (C:\\Users\\x) used by many config files.
        self.pairs.push((from.replace('\\', "/").chars().collect(), to.replace('\\', "/")));
        self.pairs.push((from.replace('\\', "\\\\").chars().collect(), to.replace('\\', "\\\\")));
        self.sorted = false;
        self
    }

    fn ensure_sorted(&mut self) {
        if !self.sorted {
            self.pairs.sort_by_key(|p| std::cmp::Reverse(p.0.len()));
            self.sorted = true;
        }
    }

    /// Sorts the pairs so the remapper can be shared read-only (remapping needs them longest first).
    pub fn prepared(mut self) -> Self {
        self.ensure_sorted();
        self
    }

    pub fn remap(&self, value: &str) -> String {
        if self.pairs.is_empty() || value.is_empty() {
            return value.to_string();
        }
        let pairs = self.sorted_pairs();
        let chars: Vec<char> = value.chars().collect();
        let mut out: Option<String> = None;
        let mut copied_up_to = 0;
        let mut i = 0;
        while i < chars.len() {
            let mut matched = false;
            for (from, to) in pairs.iter() {
                if !starts_with_ci(&chars, i, from) {
                    continue;
                }
                if !is_boundary_before(&chars, i) || !is_boundary_after(&chars, i + from.len()) {
                    continue;
                }
                let o = out.get_or_insert_with(|| String::with_capacity(value.len() + 32));
                o.extend(&chars[copied_up_to..i]);
                o.push_str(to);
                i += from.len();
                copied_up_to = i;
                matched = true;
                break;
            }
            if !matched {
                i += 1;
            }
        }
        match out {
            None => value.to_string(),
            Some(mut o) => {
                o.extend(&chars[copied_up_to..]);
                o
            }
        }
    }

    pub fn remap_all(&self, values: &[String]) -> Vec<String> {
        values.iter().map(|v| self.remap(v)).collect()
    }

    /// Rewrites a path, but only if it starts with one of the mapped folders. Returns None if none apply.
    pub fn remap_prefix(&self, path: &str) -> Option<String> {
        let chars: Vec<char> = path.chars().collect();
        for (from, to) in self.sorted_pairs().iter() {
            if starts_with_ci(&chars, 0, from) && is_boundary_after(&chars, from.len()) {
                let rest: String = chars[from.len()..].iter().collect();
                return Some(format!("{to}{rest}"));
            }
        }
        None
    }

    fn sorted_pairs(&self) -> std::borrow::Cow<'_, [(Vec<char>, String)]> {
        if self.sorted {
            std::borrow::Cow::Borrowed(&self.pairs)
        } else {
            let mut pairs = self.pairs.clone();
            pairs.sort_by_key(|p| std::cmp::Reverse(p.0.len()));
            std::borrow::Cow::Owned(pairs)
        }
    }
}

/// A drive-letter path must not be preceded by a letter/digit ("XC:\Users" is not "C:\Users").
fn is_boundary_before(s: &[char], index: usize) -> bool {
    index == 0 || !s[index - 1].is_alphanumeric()
}

/// The match must end the string or be followed by a separator or a delimiter, never by more name characters.
fn is_boundary_after(s: &[char], index: usize) -> bool {
    index >= s.len()
        || matches!(
            s[index],
            '\\' | '/' | '"' | '\'' | ';' | ',' | ' ' | '\0' | '>' | '<' | ')' | ']' | '|' | '\r' | '\n' | '\t'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_at_path_boundaries_only() {
        let mut r = PathRemapper::new();
        r.add(r"C:\Users\joe", r"C:\Users\JoeSmith");
        r.add(r"C:\Users\joe\Documents", r"C:\Users\JoeSmith\OneDrive\Documents");
        let r = r.prepared();
        assert_eq!(r.remap(r"c:\users\JOE\Documents\a.txt"), r"C:\Users\JoeSmith\OneDrive\Documents\a.txt");
        assert_eq!(r.remap(r"C:\Users\joey\x"), r"C:\Users\joey\x");
        assert_eq!(r.remap(r#"{"p":"C:\\Users\\joe\\x"}"#), r#"{"p":"C:\\Users\\JoeSmith\\x"}"#);
        assert_eq!(r.remap("C:/Users/joe;XC:\\Users\\joe"), "C:/Users/JoeSmith;XC:\\Users\\joe");
        assert_eq!(r.remap_prefix(r"C:\Users\joe\Music").as_deref(), Some(r"C:\Users\JoeSmith\Music"));
        assert_eq!(r.remap_prefix(r"D:\x"), None);
    }
}
