//! JSON the way Ferry 1.0 wrote it: camelCase names, nulls left out, enums as their names.

use std::fs;
use std::io::Read;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Compact JSON for wire and package data.
pub fn to_bytes<T: Serialize + ?Sized>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).expect("Ferry's own types always serialize")
}

/// Indented JSON for files people may read or edit (plans, journal info files).
pub fn to_text<T: Serialize + ?Sized>(value: &T) -> String {
    serde_json::to_string_pretty(value).expect("Ferry's own types always serialize")
}

pub fn from_bytes<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    // .NET wrote a UTF-8 BOM in some hand-edited files; serde_json doesn't accept one.
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    serde_json::from_slice(bytes).map_err(|e| Error::invalid(e.to_string()))
}

pub fn from_text<T: DeserializeOwned>(text: &str) -> Result<T> {
    from_bytes(text.as_bytes())
}

/// Reads without blocking a writer that is replacing the file at the same time.
pub fn read_file<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let mut bytes = Vec::new();
    crate::infrastructure::fs_util::open_shared_read(path)?.read_to_end(&mut bytes)?;
    from_bytes(&bytes)
}

/// Writes to a temporary file and swaps it into place, so readers never see half a file.
pub fn write_file<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let temp = path.with_extension(format!(
        "{}.{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or(""),
        std::process::id()
    ));
    fs::write(&temp, to_text(value))?;
    let mut attempt = 1;
    loop {
        match fs::rename(&temp, path) {
            Ok(()) => return Ok(()),
            Err(_) if attempt < 5 => {
                std::thread::sleep(std::time::Duration::from_millis(40 * attempt));
                attempt += 1;
            }
            Err(e) => {
                let _ = fs::remove_file(&temp);
                return Err(e.into());
            }
        }
    }
}

/// A string map whose keys compare without regard to case (like .NET's OrdinalIgnoreCase dictionaries),
/// keeping insertion order so JSON comes out the way it went in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CiMap(Vec<(String, String)>);

impl CiMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.iter().find(|(k, _)| k.eq_ignore_ascii_case(key) || ci_eq(k, key)).map(|(_, v)| v.as_str())
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Sets a value, replacing any existing key that matches without regard to case.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        let value = value.into();
        if let Some(slot) = self.0.iter_mut().find(|(k, _)| ci_eq(k, &key)) {
            slot.1 = value;
        } else {
            self.0.push((key, value));
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<String> {
        let i = self.0.iter().position(|(k, _)| ci_eq(k, key))?;
        Some(self.0.remove(i).1)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_str())
    }

    pub fn values(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(_, v)| v.as_str())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for CiMap {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut map = CiMap::new();
        for (k, v) in iter {
            map.insert(k, v);
        }
        map
    }
}

/// Case-insensitive comparison for Windows names (ASCII fast path, then Unicode simple case folding).
pub fn ci_eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || (!a.is_ascii() || !b.is_ascii()) && a.to_lowercase() == b.to_lowercase()
}

impl Serialize for CiMap {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            map.serialize_entry(k, v)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for CiMap {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = CiMap;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object of strings")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut access: A) -> std::result::Result<CiMap, A::Error> {
                let mut map = CiMap::new();
                while let Some((k, v)) = access.next_entry::<String, Option<String>>()? {
                    map.insert(k, v.unwrap_or_default());
                }
                Ok(map)
            }
            fn visit_unit<E>(self) -> std::result::Result<CiMap, E> {
                Ok(CiMap::new())
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// Declares an enum that is written as its variant name and read case-insensitively (or by number), the way
/// .NET's JsonStringEnumConverter handles enums.
#[macro_export]
macro_rules! string_enum {
    ($(#[$m:meta])* pub enum $name:ident { $($(#[$vm:meta])* $variant:ident),* $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name { $($(#[$vm])* $variant),* }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),*];

            pub fn as_str(self) -> &'static str {
                match self { $($name::$variant => stringify!($variant)),* }
            }

            /// The variant with this name (any case) or index.
            pub fn parse(text: &str) -> Option<Self> {
                let t = text.trim();
                if let Some(v) = Self::ALL.iter().find(|v| v.as_str().eq_ignore_ascii_case(t)) {
                    return Some(*v);
                }
                t.parse::<usize>().ok().and_then(|i| Self::ALL.get(i).copied())
            }
        }

        impl Default for $name {
            fn default() -> Self { Self::ALL[0] }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.as_str()) }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
                let v = serde_json::Value::deserialize(d)?;
                let parsed = match &v {
                    serde_json::Value::String(s) => Self::parse(s),
                    serde_json::Value::Number(n) => n.as_u64().and_then(|i| Self::ALL.get(i as usize).copied()),
                    _ => None,
                };
                parsed.ok_or_else(|| serde::de::Error::custom(format!(
                    "{} is not a valid {}; use one of: {}", v, stringify!($name),
                    Self::ALL.iter().map(|v| v.as_str()).collect::<Vec<_>>().join(", "))))
            }
        }
    };
}
