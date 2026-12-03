//! Shared network printers (\\server\printer, per user), network (TCP/IP) printers installed on the PC, and each
//! user's default printer. USB and WSD printers are found automatically on the new PC, so they are not moved.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{compact_json, get_sz, is_safe_quoted_value};
use crate::engine::{CaptureContext, EntryStream, RestoreContext, ScanContext};
use crate::error::{CancelToken, Error, Result};
use crate::infrastructure::paths::contains_ci;
use crate::infrastructure::process::{self, powershell};
use crate::infrastructure::registry::{RegKey, RegValueData};
use crate::infrastructure::{elevation, log};
use crate::json::{self, CiMap};
use crate::migrators::Migrator;
use crate::model::{InventoryItem, MigrationCategory};

pub struct PrintersMigrator;

const CONNECTION_KIND: &str = "connection";
const TCP_KIND: &str = "tcp";
const DEFAULT_KIND: &str = "default";

const VIRTUAL_PRINTER_HINTS: [&str; 10] = [
    "Microsoft Print to PDF",
    "Microsoft XPS",
    "OneNote",
    "Fax",
    "Adobe PDF",
    "PDF",
    "Snagit",
    "Send To",
    "Webex",
    "Foxit",
];

const WINDOWS_KEY: &str = r"Software\Microsoft\Windows NT\CurrentVersion\Windows";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TcpPrinter {
    pub name: String,
    pub driver_name: String,
    pub port_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub printer_host_address: Option<String>,
    pub port_number: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

impl Default for TcpPrinter {
    fn default() -> Self {
        Self {
            name: String::new(),
            driver_name: String::new(),
            port_name: String::new(),
            printer_host_address: None,
            port_number: 9100,
            location: None,
            comment: None,
        }
    }
}

fn is_virtual(name: &str) -> bool {
    VIRTUAL_PRINTER_HINTS.iter().any(|h| contains_ci(name, h))
}

impl Migrator for PrintersMigrator {
    fn id(&self) -> &'static str {
        "printers"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::WindowsSettings
    }

    fn order(&self) -> i32 {
        11
    }

    fn scan(&self, ctx: &ScanContext, cancel: &CancelToken) -> Result<()> {
        ctx.status("Looking for printers");
        for user in &ctx.users {
            let Some(hive) = ctx.user_registry(user) else { continue };
            for connection in read_connections(&hive.root) {
                let mut item = self.new_item(
                    &format!("{}:{CONNECTION_KIND}:{connection}", user.sid),
                    &user.account_name,
                    &connection,
                    Some(&user.sid),
                );
                item.description = Some("Shared printer on a print server".into());
                item.group = "Printers".into();
                item.set_prop("kind", CONNECTION_KIND);
                item.set_prop("connection", connection.clone());
                ctx.add(item);
            }
            if let Some(default) = read_default(&hive.root).filter(|p| !is_virtual(p)) {
                let mut item = self.new_item(
                    &format!("{}:{DEFAULT_KIND}", user.sid),
                    "Printers",
                    &format!("Default printer for {}: {default}", user.user_name),
                    Some(&user.sid),
                );
                item.set_prop("kind", DEFAULT_KIND);
                item.set_prop("printer", default);
                ctx.add(item);
            }
        }

        for printer in read_tcp_printers(cancel)? {
            let mut item = self.new_item(&format!("{TCP_KIND}:{}", printer.name), "Printers", &printer.name, None);
            item.description = Some(format!(
                "Network printer at {} · driver {}",
                printer.printer_host_address.as_deref().unwrap_or(""),
                printer.driver_name
            ));
            item.set_prop("kind", TCP_KIND);
            item.set_prop("printer", compact_json(&printer));
            item.warnings
                .push("The new PC needs the same printer driver; Windows Update provides most of them.".into());
            ctx.add(item);
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], _cancel: &CancelToken) -> Result<()> {
        for item in items {
            let key = item.id.get(self.id().len() + 1..).unwrap_or_default();
            let name = format!("{}.json", key.replace([':', '\\'], "_"));
            ctx.writer.write_json(&self.entry(&[&name]), &item.id, &item.properties, None)?;
            ctx.results.file_done(item, 0);
        }
        Ok(())
    }

    fn restore_entry(
        &self,
        ctx: &RestoreContext,
        item: &InventoryItem,
        entry: &mut EntryStream,
        cancel: &CancelToken,
    ) -> Result<()> {
        let props: CiMap = entry.read_json()?;
        let required = |key: &str| {
            props.get(key).map(str::to_string).ok_or_else(|| Error::msg(format!("The entry has no \"{key}\".")))
        };
        match props.get("kind") {
            Some(CONNECTION_KIND) => restore_connection(ctx, item, &required("connection")?, cancel),
            Some(DEFAULT_KIND) => restore_default(ctx, item, &required("printer")?),
            Some(TCP_KIND) => {
                let printer: TcpPrinter = json::from_text(&required("printer")?)
                    .map_err(|e| Error::msg(format!("The printer's details can't be read: {e}")))?;
                restore_tcp(ctx, item, &printer, cancel)
            }
            _ => Ok(()),
        }
    }
}

/// Stored as ",,server,printer" subkeys of Printers\Connections.
fn read_connections(hive: &RegKey) -> Vec<String> {
    let Some(key) = hive.open_opt(r"Printers\Connections") else { return Vec::new() };
    key.subkey_names()
        .unwrap_or_default()
        .iter()
        .map(|n| n.split(',').collect::<Vec<_>>())
        .filter(|p| p.len() >= 4 && !p[2].is_empty())
        .map(|p| format!(r"\\{}\{}", p[2], p[3..].join(",")))
        .collect()
}

fn read_default(hive: &RegKey) -> Option<String> {
    let device = hive.open_opt(WINDOWS_KEY).and_then(|k| get_sz(&k, "Device"))?;
    if device.is_empty() {
        return None;
    }
    Some(device.split(',').next().unwrap_or_default().to_string())
}

fn read_tcp_printers(cancel: &CancelToken) -> Result<Vec<TcpPrinter>> {
    let script = "$ports=@{};Get-PrinterPort | Where-Object PrinterHostAddress | ForEach-Object { $ports[$_.Name]=$_ };\
                  Get-Printer | Where-Object { $_.Type -eq 'Local' -and $ports.ContainsKey($_.PortName) } | ForEach-Object {\
                  \x20$p=$ports[$_.PortName]; [pscustomobject]@{Name=$_.Name;DriverName=$_.DriverName;PortName=$_.PortName;\
                  \x20PrinterHostAddress=$p.PrinterHostAddress;PortNumber=[int]$p.PortNumber;Location=$_.Location;Comment=$_.Comment} }";
    let rows = match powershell::query(script, cancel, Some(Duration::from_secs(120))) {
        Ok(rows) => rows,
        Err(Error::Cancelled) => return Err(Error::Cancelled),
        Err(e) => {
            log::warn(format!("Could not list printers: {e}"));
            return Ok(Vec::new());
        }
    };
    Ok(rows
        .iter()
        .map(|row| TcpPrinter {
            name: powershell::get_str(row, "Name").unwrap_or_default(),
            driver_name: powershell::get_str(row, "DriverName").unwrap_or_default(),
            port_name: powershell::get_str(row, "PortName").unwrap_or_default(),
            printer_host_address: powershell::get_str(row, "PrinterHostAddress"),
            port_number: powershell::get_i64(row, "PortNumber").and_then(|n| i32::try_from(n).ok()).unwrap_or(9100),
            location: powershell::get_str(row, "Location"),
            comment: powershell::get_str(row, "Comment"),
        })
        .filter(|p| !is_virtual(&p.name))
        .collect())
}

fn restore_connection(
    ctx: &RestoreContext,
    item: &InventoryItem,
    connection: &str,
    cancel: &CancelToken,
) -> Result<()> {
    let Some(target) = ctx.try_get_target_user(item) else { return Ok(()) };
    let for_current_user = target.sid == elevation::current_user_sid();
    let Some((args, undo)) = connection_arguments(Some(connection), for_current_user) else {
        ctx.results.mark_failed(
            item,
            "This printer's path can't be passed to the printer setup safely, so it was left unchanged.",
        );
        return Ok(());
    };
    let print_ui = process::system32("rundll32.exe").to_string_lossy().into_owned();
    let result = ctx.run(
        item,
        &format!("Printer {connection}"),
        &print_ui,
        &args,
        Some(&print_ui),
        Some(&undo),
        cancel,
        Some(Duration::from_secs(300)),
    )?;
    if result.succeeded() {
        ctx.results.info(
            item,
            if for_current_user {
                "Connected.".to_string()
            } else {
                format!("Added; it appears for {} at their next sign-in.", target.user_name)
            },
        );
    } else {
        ctx.results
            .error(item, format!("Could not connect to {connection}. Check that this PC can reach the print server."));
        ctx.results.manual_step(format!(
            "Add the printer {connection} (Settings > Bluetooth & devices > Printers & scanners)."
        ));
    }
    Ok(())
}

fn restore_default(ctx: &RestoreContext, item: &InventoryItem, printer: &str) -> Result<()> {
    let Some(target) = ctx.try_get_target_user(item) else { return Ok(()) };
    let Some(root) = ctx.user_registry(item, target) else { return Ok(()) };
    if ctx.dry_run() {
        return Ok(());
    }
    // Stop Windows from picking the default itself, then set ours; applies at the next sign-in.
    root.set_value(WINDOWS_KEY, &RegValueData::dword("LegacyDefaultPrinterMode", 1), ctx.journal)?;
    root.set_value(WINDOWS_KEY, &RegValueData::string("Device", &format!("{printer},winspool,Ne00:")), ctx.journal)?;
    ctx.results.info(item, format!("{printer} becomes the default printer at the next sign-in."));
    Ok(())
}

fn restore_tcp(ctx: &RestoreContext, item: &InventoryItem, printer: &TcpPrinter, cancel: &CancelToken) -> Result<()> {
    let q = powershell::quote;
    let exists = powershell::run(
        &format!("if(Get-Printer -Name {} -ErrorAction SilentlyContinue){{exit 0}}else{{exit 1}}", q(&printer.name)),
        cancel,
        None,
    )?;
    if exists.succeeded() {
        ctx.results.info(item, "Already installed on this PC.");
        return Ok(());
    }

    let mut script = format!(
        "if(-not (Get-PrinterPort -Name {port} -ErrorAction SilentlyContinue)){{\
         Add-PrinterPort -Name {port} -PrinterHostAddress {host} -PortNumber {number}}};\
         if(-not (Get-PrinterDriver -Name {driver} -ErrorAction SilentlyContinue)){{\
         Add-PrinterDriver -Name {driver}}};\
         Add-Printer -Name {name} -DriverName {driver} -PortName {port}",
        port = q(&printer.port_name),
        host = q(printer.printer_host_address.as_deref().unwrap_or("")),
        number = printer.port_number,
        driver = q(&printer.driver_name),
        name = q(&printer.name),
    );
    if let Some(location) = printer.location.as_deref().filter(|l| !l.is_empty()) {
        script.push_str(&format!(" -Location {}", q(location)));
    }
    if let Some(comment) = printer.comment.as_deref().filter(|c| !c.is_empty()) {
        script.push_str(&format!(" -Comment {}", q(comment)));
    }
    let undo = format!("Remove-Printer -Name {} -ErrorAction SilentlyContinue", q(&printer.name));
    let result = ctx.run_powershell(
        item,
        &format!("Printer {}", printer.name),
        &script,
        Some(&undo),
        cancel,
        Some(Duration::from_secs(300)),
    )?;
    if result.succeeded() {
        ctx.results.info(item, "Installed.");
    } else {
        let driver_missing = contains_ci(&result.stderr, "driver");
        ctx.results.error(
            item,
            if driver_missing {
                format!("The driver \"{}\" isn't available on this PC.", printer.driver_name)
            } else {
                format!("Could not add it: {}", result.stderr.trim())
            },
        );
        let host = printer.printer_host_address.as_deref().unwrap_or("");
        let tail = if driver_missing {
            format!(" (get the \"{}\" driver from the maker's website).", printer.driver_name)
        } else {
            ".".to_string()
        };
        ctx.results.manual_step(format!("Install the printer {} at {host}{tail}", printer.name));
    }
    Ok(())
}

/// printui parses the raw command line, and the share is `/n"…"`. A quote, a line break, or a leading dash can
/// break out of that form, so those paths are refused. The undo command uses the same quoting. Returns the add and
/// undo arguments.
pub(crate) fn connection_arguments(connection: Option<&str>, for_current_user: bool) -> Option<(String, String)> {
    if !is_safe_quoted_value(connection) {
        return None;
    }
    let connection = connection.unwrap_or_default();
    // The account running Ferry connects right away. Another user's connection appears at their next sign-in.
    let (add, remove) = if for_current_user { ("/in", "/dn") } else { ("/ga", "/gd") };
    Some((
        format!("printui.dll,PrintUIEntry {add} /q /n\"{connection}\""),
        format!("printui.dll,PrintUIEntry {remove} /q /n\"{connection}\""),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printer_connections_are_quoted_for_printui() {
        let (args, undo) = connection_arguments(Some(r"\\server\printer"), true).unwrap();
        assert_eq!(args, r#"printui.dll,PrintUIEntry /in /q /n"\\server\printer""#);
        assert_eq!(undo, r#"printui.dll,PrintUIEntry /dn /q /n"\\server\printer""#);

        let (args, undo) = connection_arguments(Some(r"\\server\printer"), false).unwrap();
        assert_eq!(args, r#"printui.dll,PrintUIEntry /ga /q /n"\\server\printer""#);
        assert_eq!(undo, r#"printui.dll,PrintUIEntry /gd /q /n"\\server\printer""#);

        for safe in [r"\\server\Room 4", r"\\server\Joe's Printer"] {
            assert!(connection_arguments(Some(safe), true).is_some(), "{safe}");
        }
    }

    #[test]
    fn printer_connections_that_break_out_of_quotes_are_refused() {
        for unsafe_path in [r#"\\server\a" /x"#, "\\\\server\\a\nb", "\\\\server\\a\rb", r"-\\server\printer"] {
            assert!(connection_arguments(Some(unsafe_path), true).is_none(), "{unsafe_path:?}");
            assert!(connection_arguments(Some(unsafe_path), false).is_none(), "{unsafe_path:?}");
        }
    }

    #[test]
    fn tcp_printers_use_the_1_0_json_names() {
        let printer = TcpPrinter {
            name: "Office".into(),
            driver_name: "HP Universal".into(),
            port_name: "IP_10.0.0.5".into(),
            printer_host_address: Some("10.0.0.5".into()),
            ..TcpPrinter::default()
        };
        assert_eq!(
            compact_json(&printer),
            r#"{"name":"Office","driverName":"HP Universal","portName":"IP_10.0.0.5","printerHostAddress":"10.0.0.5","portNumber":9100}"#
        );
        let back: TcpPrinter =
            json::from_text(r#"{"name":"Office","driverName":"HP Universal","portName":"P"}"#).unwrap();
        assert_eq!(back.port_number, 9100);
        assert!(is_virtual("Microsoft Print to PDF") && is_virtual("my pdf printer") && !is_virtual("Office"));
    }
}
