//! Each user's persistent mapped network drives (Z: → \\server\share). They reconnect at the next sign-in.

use super::get_sz;
use crate::engine::{CaptureContext, EntryStream, RestoreContext, ScanContext};
use crate::error::{CancelToken, Error, Result};
use crate::infrastructure::registry::{CaptureFilter, RegistryExport};
use crate::migrators::Migrator;
use crate::model::{InventoryItem, MigrationCategory};

pub struct MappedDrivesMigrator;

impl Migrator for MappedDrivesMigrator {
    fn id(&self) -> &'static str {
        "drives"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::WindowsSettings
    }

    fn order(&self) -> i32 {
        12
    }

    fn scan(&self, ctx: &ScanContext, _cancel: &CancelToken) -> Result<()> {
        for user in &ctx.users {
            let Some(hive) = ctx.user_registry(user) else { continue };
            let Some(network) = hive.root.open_opt("Network") else { continue };
            for letter in network.subkey_names().unwrap_or_default() {
                let Some(remote) = network.open_opt(&letter).and_then(|k| get_sz(&k, "RemotePath")) else { continue };
                let mut item = self.new_item(
                    &format!("{}:{letter}", user.sid),
                    "Mapped network drives",
                    &format!("{}: → {remote}", letter.to_uppercase()),
                    Some(&user.sid),
                );
                item.description = Some(format!("For {}", user.user_name));
                item.set_prop("letter", letter.clone());
                item.set_prop("remote", remote);
                ctx.add(item);
            }
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], _cancel: &CancelToken) -> Result<()> {
        for item in items {
            let Some(hive) = ctx.user_registry(item) else { continue };
            let letter = item.prop("letter").unwrap_or_default().to_string();
            let sid = item.user_sid.clone().unwrap_or_default();
            let entry = self.entry(&[&sid, &format!("{letter}.json")]);
            if ctx.capture_registry(
                item,
                &hive.root,
                "HKCU",
                &format!(r"Network\{letter}"),
                &entry,
                &CaptureFilter::default(),
            )? {
                ctx.results.file_done(item, 0);
            }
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
        let Some(target) = ctx.try_get_target_user(item) else { return Ok(()) };
        // A drive letter, and the settings go under its own Network key whatever path the package recorded.
        let letter = item.prop("letter").unwrap_or_default();
        if letter.len() != 1 || !letter.chars().all(|c| c.is_ascii_alphabetic()) {
            return Err(Error::msg(format!("\"{letter}\" is not a drive letter.")));
        }
        let export: RegistryExport = entry.read_json()?;
        let Some(root) = ctx.user_registry(item, target) else { return Ok(()) };

        if let Some(current) = root.key().open_opt(&format!(r"Network\{letter}")).and_then(|k| get_sz(&k, "RemotePath"))
        {
            if item.prop("remote").is_some_and(|r| r.to_lowercase() == current.to_lowercase()) {
                ctx.results.info(item, "Already mapped on this PC.");
            } else {
                ctx.results.warn(
                    item,
                    format!(
                        "{}: is already mapped to {current} for {}; left as it is.",
                        letter.to_uppercase(),
                        target.user_name
                    ),
                );
            }
            return Ok(());
        }
        // Saved credentials can't move; the user is asked for them on first use if the share needs them.
        let result = root.apply(&export, ctx.journal, ctx.dry_run(), None, Some(&format!(r"Network\{letter}")));
        for error in result.errors {
            ctx.results.warn(item, error);
        }
        ctx.results.info(item, format!("Reconnects the next time {} signs in.", target.user_name));
        ctx.results.file_done(item, 0);
        Ok(())
    }
}
