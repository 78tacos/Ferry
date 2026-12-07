//! "ferry-cli <command> [positional…] [--option value] [--flag]" parsing. Options may repeat; names ignore case.

use std::fmt;

/// Bad arguments: exit code 64.
#[derive(Debug)]
pub struct UsageError(pub String);

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Options that never take a value, so "--dry-run something" doesn't swallow "something".
const FLAGS: &[&str] = &[
    "dry-run",
    "close-apps",
    "no-restore-point",
    "no-shadow",
    "verbose",
    "quiet",
    "yes",
    "list",
    "help",
    "all",
    "details",
    "from-scan",
    "no-winget",
    "h",
    "?",
];

/// What a flag given without a value reads as.
const PRESENT: &str = "true";

#[derive(Debug, Default)]
pub struct CliArgs {
    pub command: Option<String>,
    pub positionals: Vec<String>,
    /// Lower-cased name → values in the order given.
    options: Vec<(String, Vec<String>)>,
}

impl CliArgs {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Self {
        let args: Vec<String> = args.into_iter().collect();
        let mut result = CliArgs::default();
        let mut i = 0;
        while i < args.len() {
            let arg = &args[i];
            if arg.starts_with("--") || (arg.starts_with('-') && arg.chars().count() == 2) || arg == "/?" {
                let mut name = arg.trim_start_matches(['-', '/']).to_string();
                let mut value = None;
                if let Some(eq) = name.find('=').filter(|&eq| eq > 0) {
                    value = Some(name[eq + 1..].to_string());
                    name.truncate(eq);
                } else if !FLAGS.iter().any(|f| f.eq_ignore_ascii_case(&name))
                    && i + 1 < args.len()
                    && !args[i + 1].starts_with("--")
                {
                    i += 1;
                    value = Some(args[i].clone());
                }
                result.add(name.to_lowercase(), value.unwrap_or_else(|| PRESENT.into()));
            } else if result.command.is_none() {
                result.command = Some(arg.to_lowercase());
            } else {
                result.positionals.push(arg.clone());
            }
            i += 1;
        }
        result
    }

    fn add(&mut self, name: String, value: String) {
        match self.options.iter_mut().find(|(n, _)| *n == name) {
            Some((_, values)) => values.push(value),
            None => self.options.push((name, vec![value])),
        }
    }

    fn values(&self, name: &str) -> &[String] {
        self.options.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_slice()).unwrap_or_default()
    }

    pub fn has(&self, name: &str) -> bool {
        !self.values(name).is_empty()
    }

    /// The last value given, or "true" for a bare flag.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.values(name).last().map(String::as_str)
    }

    /// The last value given, when one was (not a bare flag).
    pub fn value(&self, name: &str) -> Option<&str> {
        self.get(name).filter(|v| *v != PRESENT)
    }

    pub fn all(&self, name: &str) -> &[String] {
        self.values(name)
    }

    pub fn require(&self, name: &str, description: &str) -> Result<&str, UsageError> {
        self.value(name)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| UsageError(format!("Missing --{name} <{description}>.")))
    }

    /// Options given that aren't in `known`.
    pub fn unknown<'a>(&'a self, known: &[&str]) -> impl Iterator<Item = &'a str> {
        let known: Vec<String> = known.iter().map(|k| k.to_lowercase()).collect();
        self.options.iter().map(|(n, _)| n.as_str()).filter(move |n| !known.iter().any(|k| k == n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &[&str]) -> CliArgs {
        CliArgs::parse(line.iter().map(|s| s.to_string()))
    }

    #[test]
    fn options_values_flags_and_positionals_parse_like_ferry_1_0() {
        let a =
            parse(&["Restore", "--IN", "x.ferry", "--dry-run", "extra", "--map", "a=b", "--map=c=d", "-h", "--code"]);
        assert_eq!(a.command.as_deref(), Some("restore"));
        assert_eq!(a.get("in"), Some("x.ferry"));
        assert!(a.has("dry-run"));
        assert_eq!(a.positionals, ["extra"]);
        assert_eq!(a.all("map"), ["a=b", "c=d"]);
        assert!(a.has("h"));
        assert_eq!(a.get("code"), Some("true"));
        assert_eq!(a.value("code"), None);
        assert!(a.require("code", "code").is_err());
        assert_eq!(a.unknown(&["in", "dry-run", "map", "code"]).collect::<Vec<_>>(), ["h"]);
    }

    #[test]
    fn a_value_that_looks_like_an_option_is_not_swallowed() {
        let a = parse(&["send", "--to", "--code", "ABC"]);
        assert_eq!(a.get("to"), Some("true"));
        assert_eq!(a.get("code"), Some("ABC"));
        let b = parse(&["undo", "/?"]);
        assert!(b.has("?"));
    }
}
