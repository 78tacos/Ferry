//! Which app opens web links, PDFs, email and media on the old PC. Windows protects these choices from being set
//! by other programs, so Ferry records them and lists them in the report for the user to set in Settings.

use serde::{Deserialize, Serialize};

use super::{compact_json, get_sz};
use crate::engine::{CaptureContext, EntryStream, RestoreContext, ScanContext};
use crate::error::{CancelToken, Result};
use crate::infrastructure::paths::starts_with_ci;
use crate::infrastructure::registry::RegKey;
use crate::migrators::Migrator;
use crate::model::{InventoryItem, MigrationCategory};

pub struct DefaultAppsMigrator;

const ASSOCIATIONS: [(&str, &str, &str); 13] = [
    ("url", "http", "Web browser"),
    ("url", "mailto", "Email"),
    ("ext", ".pdf", "PDF files"),
    ("ext", ".htm", "Web pages (.htm)"),
    ("ext", ".txt", "Text files"),
    ("ext", ".jpg", "Photos (.jpg)"),
    ("ext", ".png", "Pictures (.png)"),
    ("ext", ".mp4", "Videos (.mp4)"),
    ("ext", ".mp3", "Music (.mp3)"),
    ("ext", ".docx", "Word documents"),
    ("ext", ".xlsx", "Excel workbooks"),
    ("ext", ".zip", "Zip files"),
    ("url", "callto", "Calls"),
];

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DefaultChoice {
    pub label: String,
    pub name: String,
    pub prog_id: String,
    pub app_name: String,
}

impl Migrator for DefaultAppsMigrator {
    fn id(&self) -> &'static str {
        "defaultapps"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::WindowsSettings
    }

    fn order(&self) -> i32 {
        15
    }

    fn scan(&self, ctx: &ScanContext, _cancel: &CancelToken) -> Result<()> {
        for user in &ctx.users {
            let Some(hive) = ctx.user_registry(user) else { continue };
            let choices = read(&hive.root);
            if choices.is_empty() {
                continue;
            }
            let mut item = self.new_item(&user.sid, &user.account_name, "Default apps", Some(&user.sid));
            let shown: Vec<String> = choices.iter().take(3).map(|c| format!("{}: {}", c.label, c.app_name)).collect();
            item.description = Some(shown.join(", ") + if choices.len() > 3 { ", …" } else { "" });
            item.set_prop("choices", compact_json(&choices));
            item.warnings.push(
                "Windows doesn't let other programs set default apps, so the report lists them for you to set in Settings > Apps > Default apps."
                    .into(),
            );
            ctx.add(item);
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], _cancel: &CancelToken) -> Result<()> {
        for item in items {
            let sid = item.user_sid.clone().unwrap_or_default();
            let choices = item.prop("choices").unwrap_or("[]").to_string();
            ctx.writer.write_data(&self.entry(&[&format!("{sid}.json")]), &item.id, choices.as_bytes(), None)?;
            ctx.results.file_done(item, 0);
        }
        Ok(())
    }

    fn restore_entry(
        &self,
        ctx: &RestoreContext,
        item: &InventoryItem,
        entry: &mut EntryStream,
        _cancel: &CancelToken,
    ) -> Result<()> {
        let choices: Vec<DefaultChoice> = entry.read_json()?;
        let user = ctx.target_user(item).map(|u| u.user_name.clone());
        for choice in &choices {
            let who = user.as_ref().map(|u| format!(" ({u})")).unwrap_or_default();
            ctx.results.manual_step(format!(
                "Default app for {}{who}: {} — set it in Settings > Apps > Default apps.",
                choice.label, choice.app_name
            ));
        }
        ctx.results.info(item, "Listed in the report's to-do list.");
        ctx.results.file_done(item, 0);
        Ok(())
    }
}

fn read(hive: &RegKey) -> Vec<DefaultChoice> {
    let mut result = Vec::new();
    for (kind, name, label) in ASSOCIATIONS {
        let path = if kind == "url" {
            format!(r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\{name}\UserChoice")
        } else {
            format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\{name}\UserChoice")
        };
        let Some(prog_id) = hive.open_opt(&path).and_then(|k| get_sz(&k, "ProgId")).filter(|p| !p.is_empty()) else {
            continue;
        };
        result.push(DefaultChoice {
            label: label.into(),
            name: name.into(),
            app_name: friendly_name(hive, &prog_id),
            prog_id,
        });
    }
    result
}

/// "ChromeHTML" → "Google Chrome", via the ProgID's application name when it has one.
fn friendly_name(hive: &RegKey, prog_id: &str) -> String {
    let machine = RegKey::hklm();
    for (root, path) in
        [(hive, format!(r"Software\Classes\{prog_id}")), (&machine, format!(r"SOFTWARE\Classes\{prog_id}"))]
    {
        if let Some(name) = root.open_opt(&format!(r"{path}\Application")).and_then(|k| get_sz(&k, "ApplicationName"))
            && !name.starts_with('@')
        {
            return name;
        }
        if let Some(description) = root.open_opt(&path).and_then(|k| get_sz(&k, ""))
            && !description.is_empty()
            && !description.starts_with('@')
        {
            return description;
        }
    }
    fallback_name(prog_id)
}

fn fallback_name(prog_id: &str) -> String {
    if starts_with_ci(prog_id, "ChromeHTML") {
        "Google Chrome".into()
    } else if starts_with_ci(prog_id, "MSEdge") {
        "Microsoft Edge".into()
    } else if starts_with_ci(prog_id, "FirefoxURL") || starts_with_ci(prog_id, "FirefoxHTML") {
        "Firefox".into()
    } else if starts_with_ci(prog_id, "Acrobat") {
        "Adobe Acrobat".into()
    } else {
        prog_id.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    #[test]
    fn choices_use_the_1_0_json_names() {
        let choice = DefaultChoice {
            label: "Web browser".into(),
            name: "http".into(),
            prog_id: "ChromeHTML".into(),
            app_name: "Google Chrome".into(),
        };
        let text = compact_json(&vec![choice.clone()]);
        assert_eq!(text, r#"[{"label":"Web browser","name":"http","progId":"ChromeHTML","appName":"Google Chrome"}]"#);
        let back: Vec<DefaultChoice> = json::from_text(&text).unwrap();
        assert_eq!(back, vec![choice]);
        assert_eq!(fallback_name("MSEdgeHTM"), "Microsoft Edge");
        assert_eq!(fallback_name("FirefoxURL-308046B0AF4A39CB"), "Firefox");
        assert_eq!(fallback_name("Unknown.Thing"), "Unknown.Thing");
    }
}
