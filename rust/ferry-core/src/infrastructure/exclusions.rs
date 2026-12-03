//! File and folder exclusion patterns. A pattern without a backslash matches a file or folder name anywhere
//! ("*.tmp", "node_modules"); a pattern with one matches the path relative to the folder being copied
//! ("AppData\Local\Temp", "**\Cache\*"). '*' matches within one path segment, '**' across segments.

use regex::Regex;

/// Junk that is never worth moving, wherever it is.
pub const BUILT_IN: &[&str] = &[
    "Thumbs.db",
    "ehthumbs.db",
    "~$*",
    "*.tmp",
    "*.tmp.*",
    "*.temp",
    "$RECYCLE.BIN",
    "System Volume Information",
    "*.ferrytmp",
    "*.ost",
    "*.nst",
    "hiberfil.sys",
    "pagefile.sys",
    "swapfile.sys",
    "~WRL*.tmp",
];

#[derive(Clone, Debug, Default)]
pub struct ExclusionRules {
    name_patterns: Vec<Regex>,
    path_patterns: Vec<Regex>,
    pattern_text: Vec<String>,
}

impl ExclusionRules {
    pub fn new<S: AsRef<str>>(patterns: &[S], include_built_in: bool) -> Self {
        let mut rules = Self::default();
        if include_built_in {
            rules.add_all(BUILT_IN);
        }
        rules.add_all(patterns);
        rules
    }

    pub fn built_in() -> Self {
        Self::new::<&str>(&[], true)
    }

    pub fn patterns(&self) -> &[String] {
        &self.pattern_text
    }

    pub fn add_all<S: AsRef<str>>(&mut self, patterns: &[S]) -> &mut Self {
        for p in patterns {
            self.add(p.as_ref());
        }
        self
    }

    /// A leading backslash anchors a single name to the root: "\desktop.ini" excludes only the top-level one.
    pub fn add(&mut self, pattern: &str) -> &mut Self {
        let raw = pattern.trim().replace('/', "\\");
        let anchored = raw.starts_with('\\');
        let p = raw.trim_matches('\\');
        if p.is_empty() {
            return self;
        }
        self.pattern_text.push(if anchored { format!("\\{p}") } else { p.to_string() });
        let regex =
            Regex::new(&format!("(?i)^{}$", glob_to_regex(p))).expect("glob patterns always make valid regexes");
        if anchored || p.contains('\\') {
            self.path_patterns.push(regex);
        } else {
            self.name_patterns.push(regex);
        }
        self
    }

    /// A copy with extra patterns, leaving this one untouched.
    pub fn with<S: AsRef<str>>(&self, extra: &[S]) -> Self {
        let mut copy = Self::default();
        copy.add_all(&self.pattern_text);
        copy.add_all(extra);
        copy
    }

    /// `relative_path` is relative to the root being copied, backslash-separated.
    pub fn is_excluded(&self, relative_path: &str) -> bool {
        let name = relative_path.rsplit('\\').next().unwrap_or("");
        self.name_patterns.iter().any(|r| r.is_match(name))
            || self.path_patterns.iter().any(|r| r.is_match(relative_path))
    }
}

pub fn glob_to_regex(glob: &str) -> String {
    let chars: Vec<char> = glob.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '*' {
            if i + 1 < chars.len() && chars[i + 1] == '*' {
                // "**\" matches zero or more whole segments; a trailing "**" matches anything.
                if i + 2 < chars.len() && chars[i + 2] == '\\' {
                    out.push_str(r"(?:.*\\)?");
                    i += 2;
                } else {
                    out.push_str(".*");
                    i += 1;
                }
            } else {
                out.push_str(r"[^\\]*");
            }
        } else if c == '?' {
            out.push_str(r"[^\\]");
        } else {
            out.push_str(&regex::escape(&c.to_string()));
        }
        i += 1;
    }
    out
}

/// Matches a simple glob ('*' and '?', case-insensitive) against a whole string, '*' crossing anything.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let mut re = String::from("(?is)^");
    for c in pattern.chars() {
        match c {
            '*' => re.push_str(".*"),
            '?' => re.push('.'),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');
    Regex::new(&re).map(|r| r.is_match(text)).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_paths_and_anchors() {
        let rules = ExclusionRules::new(&["node_modules", r"AppData\Local\Temp", r"**\Cache\*", r"\desktop.ini"], true);
        assert!(rules.is_excluded(r"src\app\node_modules"));
        assert!(rules.is_excluded(r"x\~$doc.docx"));
        assert!(rules.is_excluded("a.TMP"));
        assert!(rules.is_excluded(r"AppData\Local\Temp"));
        assert!(!rules.is_excluded(r"AppData\Local\Temporary"));
        assert!(rules.is_excluded(r"Chrome\Default\Cache\f_001"));
        assert!(rules.is_excluded(r"Cache\f_001"));
        assert!(rules.is_excluded("desktop.ini"));
        assert!(!rules.is_excluded(r"Docs\desktop.ini"));
        assert!(wildcard_match("Old Accounting*", "old accounting 2019"));
    }
}
