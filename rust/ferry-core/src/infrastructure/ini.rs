//! Minimal INI reader/writer that keeps section and key order (for Firefox's profiles.ini).

use std::path::Path;

#[derive(Clone, Debug, Default)]
pub struct IniFile {
    pub sections: Vec<(String, Vec<(String, String)>)>,
}

impl IniFile {
    pub fn parse(text: &str) -> Self {
        let mut ini = IniFile::default();
        for raw in text.split('\n') {
            let line = raw.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') && line.len() >= 2 {
                ini.sections.push((line[1..line.len() - 1].to_string(), Vec::new()));
                continue;
            }
            if let (Some(eq), Some(section)) = (line.find('='), ini.sections.last_mut()) {
                if eq > 0 {
                    section.1.push((line[..eq].trim().to_string(), line[eq + 1..].trim().to_string()));
                }
            }
        }
        ini
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read(path).map(|b| Self::parse(&String::from_utf8_lossy(&b))).unwrap_or_default()
    }

    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(section))?
            .1
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    pub fn section_mut(&mut self, name: &str) -> &mut Vec<(String, String)> {
        let index = match self.sections.iter().position(|(n, _)| n.eq_ignore_ascii_case(name)) {
            Some(i) => i,
            None => {
                self.sections.push((name.to_string(), Vec::new()));
                self.sections.len() - 1
            }
        };
        &mut self.sections[index].1
    }

    pub fn set(&mut self, section: &str, key: &str, value: &str) {
        let values = self.section_mut(section);
        match values.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
            Some(slot) => *slot = (key.to_string(), value.to_string()),
            None => values.push((key.to_string(), value.to_string())),
        }
    }
}

impl std::fmt::Display for IniFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (name, values) in &self.sections {
            write!(f, "[{name}]\r\n")?;
            for (k, v) in values {
                write!(f, "{k}={v}\r\n")?;
            }
            write!(f, "\r\n")?;
        }
        Ok(())
    }
}
