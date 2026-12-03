//! Saved Wi-Fi networks, with their passwords when running as administrator.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use super::is_safe_quoted_value;
use crate::engine::{CaptureContext, EntryStream, RestoreContext, ScanContext};
use crate::error::{CancelToken, Result, io_message};
use crate::infrastructure::process::{self, OutputEncoding};
use crate::infrastructure::{app_paths, elevation, log, paths};
use crate::json::CiMap;
use crate::migrators::Migrator;
use crate::model::{InventoryItem, MigrationCategory};

pub struct WifiMigrator;

struct WifiProfile {
    name: String,
    xml: String,
    authentication: String,
    has_key: bool,
}

fn netsh() -> String {
    process::system32("netsh.exe").to_string_lossy().into_owned()
}

impl Migrator for WifiMigrator {
    fn id(&self) -> &'static str {
        "wifi"
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::WindowsSettings
    }

    fn order(&self) -> i32 {
        10
    }

    fn scan(&self, ctx: &ScanContext, cancel: &CancelToken) -> Result<()> {
        ctx.status("Looking for saved Wi-Fi networks");
        for profile in export(cancel)? {
            let mut item = self.new_item(&profile.name, "Wi-Fi networks", &profile.name, None);
            item.size_bytes = utf16_len(&profile.xml);
            if !profile.has_key && profile.authentication.to_lowercase().contains("personal") {
                item.warnings.push(
                    "The password can only be included when Ferry runs as administrator; you'll be asked for it on the new PC."
                        .into(),
                );
            }
            item.description = Some(profile.authentication);
            ctx.add(item);
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], cancel: &CancelToken) -> Result<()> {
        let profiles: HashMap<String, WifiProfile> = export(cancel)?.into_iter().map(|p| (p.name.clone(), p)).collect();
        for item in items {
            let Some(profile) = profiles.get(&item.name) else {
                ctx.results.warn(item, "This network is no longer saved on this PC.");
                continue;
            };
            ctx.status(Some(item), None);
            let mut meta = CiMap::new();
            meta.insert("name", profile.name.clone());
            ctx.writer.write_data(
                &self.entry(&[&format!("{}.xml", safe(&profile.name))]),
                &item.id,
                profile.xml.as_bytes(),
                Some(meta),
            )?;
            ctx.results.file_done(item, utf16_len(&profile.xml));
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
        let name = entry.header().get_meta("name").unwrap_or(&item.name).to_string();
        let xml = entry.read_all_bytes()?;
        let Some((show_arguments, delete_arguments)) = profile_arguments(Some(&name)) else {
            ctx.results
                .mark_failed(item, "This network's name can't be passed to netsh safely, so it was left unchanged.");
            return Ok(());
        };
        // The "already saved" check and the undo command both use `name`, so the profile netsh adds must be that
        // one. Otherwise it could replace another saved network and undo would delete the wrong one.
        if parse_profile(&decode_text(&xml)).ok().and_then(|p| p.name).as_deref() != Some(name.as_str()) {
            ctx.results
                .mark_failed(item, "This network's saved settings name a different network, so it was left unchanged.");
            return Ok(());
        }

        let netsh = netsh();
        let exists =
            process::run_raw(&netsh, &show_arguments, cancel, Some(Duration::from_secs(30)), OutputEncoding::Oem)?;
        if exists.succeeded() {
            ctx.results.info(item, "Already saved on this PC.");
            return Ok(());
        }
        if ctx.simulate_commands() {
            ctx.results.info(item, "Would be added.");
            return Ok(());
        }

        let dir = app_paths::new_temp_directory("wifi");
        let outcome = (|| -> Result<()> {
            let file = dir.join("profile.xml");
            fs::write(&file, &xml)?;
            let result = ctx.run(
                item,
                &format!("Wi-Fi network {name}"),
                &netsh,
                &format!("wlan add profile filename=\"{}\" user=all", file.display()),
                Some(&netsh),
                Some(&delete_arguments),
                cancel,
                None,
            )?;
            if result.succeeded() {
                ctx.results.file_done(item, xml.len() as i64);
            } else if result.combined_output().to_lowercase().contains("wlansvc") {
                ctx.results.mark_skipped(item, "This PC has no Wi-Fi (the WLAN AutoConfig service isn't running).");
            } else {
                ctx.results.error(item, format!("netsh couldn't add it: {}", result.combined_output().trim()));
            }
            Ok(())
        })();
        app_paths::try_delete_directory(&dir);
        outcome
    }
}

/// Exports every profile to XML via netsh (key=clear needs admin) and reads them back.
fn export(cancel: &CancelToken) -> Result<Vec<WifiProfile>> {
    let dir = app_paths::new_temp_directory("wifi");
    let result = read_exported(&dir, cancel);
    app_paths::try_delete_directory(&dir);
    result
}

fn read_exported(dir: &Path, cancel: &CancelToken) -> Result<Vec<WifiProfile>> {
    let key = if elevation::is_administrator() { " key=clear" } else { "" };
    let result = process::run_raw(
        netsh(),
        &format!("wlan export profile folder=\"{}\"{key}", dir.display()),
        cancel,
        Some(Duration::from_secs(60)),
        OutputEncoding::Oem,
    )?;
    if !result.succeeded() {
        log::debug(format!("No Wi-Fi profiles exported: {}", result.combined_output().trim()));
        return Ok(Vec::new());
    }
    let mut profiles = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else { return Ok(profiles) };
    for file in entries.flatten().map(|e| e.path()) {
        if !file.is_file() || !paths::extension(&file.to_string_lossy()).eq_ignore_ascii_case(".xml") {
            continue;
        }
        let parsed = fs::read(&file).map_err(|e| io_message(&e)).and_then(|bytes| {
            let xml = decode_text(&bytes);
            parse_profile(&xml).map(|p| (xml, p))
        });
        match parsed {
            Ok((xml, info)) => {
                let file_name = file.to_string_lossy().into_owned();
                profiles.push(WifiProfile {
                    name: info.name.unwrap_or_else(|| paths::file_stem(&file_name).to_string()),
                    xml,
                    authentication: describe(info.authentication.as_deref().unwrap_or("open")),
                    has_key: info.has_key,
                });
            }
            Err(e) => log::warn(format!("Skipping unreadable Wi-Fi profile {}: {e}", file.display())),
        }
    }
    Ok(profiles)
}

fn describe(auth: &str) -> String {
    match auth {
        "WPA2PSK" => "WPA2-Personal",
        "WPA3SAE" => "WPA3-Personal",
        "WPAPSK" => "WPA-Personal",
        "WPA2" => "WPA2-Enterprise",
        "WPA3ENT" | "WPA3ENT192" => "WPA3-Enterprise",
        "WPA" => "WPA-Enterprise",
        "open" => "Open network",
        other => other,
    }
    .to_string()
}

/// The name with characters Windows doesn't allow in file names replaced.
fn safe(name: &str) -> String {
    name.chars()
        .map(
            |c| {
                if (c as u32) < 32 || matches!(c, '"' | '<' | '>' | '|' | ':' | '*' | '?' | '\\' | '/') {
                    '_'
                } else {
                    c
                }
            },
        )
        .collect()
}

/// .NET string length (UTF-16 code units), which 1.0 used for sizes.
fn utf16_len(text: &str) -> i64 {
    text.encode_utf16().count() as i64
}

/// netsh parses its own command line. A profile name is `name="…"`, including when it contains spaces. A quote, a
/// line break, or a leading dash can break out of that form, so those names are refused. The delete command
/// stored for undo uses the same quoting. Returns (show, delete) arguments.
pub(crate) fn profile_arguments(name: Option<&str>) -> Option<(String, String)> {
    if !is_safe_quoted_value(name) {
        return None;
    }
    let name = name.unwrap_or("");
    Some((format!("wlan show profile name=\"{name}\""), format!("wlan delete profile name=\"{name}\"")))
}

/// Text from a file the way .NET's File.ReadAllText reads it: BOM-detected, UTF-8 otherwise.
fn decode_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        return String::from_utf16_lossy(&units);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ProfileInfo {
    /// The root element's own <name>.
    name: Option<String>,
    /// The first <authentication> anywhere in the document.
    authentication: Option<String>,
    has_key: bool,
}

/// Reads the few things Ferry needs from a WLAN profile. A small well-formedness check stands in for a full XML
/// parser: unbalanced or unknown markup is an error, like XDocument.Parse in 1.0.
fn parse_profile(xml: &str) -> std::result::Result<ProfileInfo, String> {
    let mut info = ProfileInfo::default();
    let mut stack: Vec<(String, String)> = Vec::new();
    let mut saw_root = false;
    let mut rest = xml;
    while !rest.is_empty() {
        let Some(lt) = rest.find('<') else {
            if let Some((_, text)) = stack.last_mut() {
                text.push_str(rest);
            } else if !rest.trim().is_empty() {
                return Err("Text outside the root element.".into());
            }
            break;
        };
        if let Some((_, text)) = stack.last_mut() {
            text.push_str(&rest[..lt]);
        } else if !rest[..lt].trim().is_empty() {
            return Err("Text outside the root element.".into());
        }
        rest = &rest[lt..];
        if let Some(body) = rest.strip_prefix("<!--") {
            let end = body.find("-->").ok_or("Unterminated comment.")?;
            rest = &body[end + 3..];
        } else if let Some(body) = rest.strip_prefix("<![CDATA[") {
            let end = body.find("]]>").ok_or("Unterminated CDATA section.")?;
            // Kept raw; entity decoding below must not touch it, so escape the ampersands.
            if let Some((_, text)) = stack.last_mut() {
                text.push_str(&body[..end].replace('&', "&amp;"));
            }
            rest = &body[end + 3..];
        } else if let Some(body) = rest.strip_prefix("<?") {
            let end = body.find("?>").ok_or("Unterminated processing instruction.")?;
            rest = &body[end + 2..];
        } else if rest.starts_with("<!") {
            let end = rest.find('>').ok_or("Unterminated declaration.")?;
            rest = &rest[end + 1..];
        } else if let Some(body) = rest.strip_prefix("</") {
            let end = body.find('>').ok_or("Unterminated end tag.")?;
            let closing = local_name(body[..end].trim());
            let (open, text) = stack.pop().ok_or("End tag without a start tag.")?;
            if open != closing {
                return Err(format!("</{closing}> does not close <{open}>."));
            }
            let value = decode_entities(&text)?;
            record(&mut info, &open, stack.len(), value);
            rest = &body[end + 1..];
        } else {
            let end = tag_end(rest).ok_or("Unterminated start tag.")?;
            let inner = &rest[1..end];
            let self_closing = inner.ends_with('/');
            let inner = inner.trim_end_matches('/');
            let tag = inner.split(|c: char| c.is_whitespace()).next().unwrap_or("");
            if tag.is_empty() {
                return Err("Empty tag name.".into());
            }
            if stack.is_empty() {
                if saw_root {
                    return Err("More than one root element.".into());
                }
                saw_root = true;
            }
            let name = local_name(tag).to_string();
            if self_closing {
                record(&mut info, &name, stack.len(), String::new());
            } else {
                stack.push((name, String::new()));
            }
            rest = &rest[end + 1..];
        }
    }
    if !stack.is_empty() || !saw_root {
        return Err("The document is incomplete.".into());
    }
    Ok(info)
}

fn record(info: &mut ProfileInfo, name: &str, depth: usize, value: String) {
    match name {
        // Depth 1 is a direct child of the root element (the SSID's own <name> is deeper).
        "name" if depth == 1 && info.name.is_none() => info.name = Some(value),
        "authentication" if info.authentication.is_none() => info.authentication = Some(value),
        "keyMaterial" => info.has_key = true,
        _ => {}
    }
}

/// Where a start tag ends, skipping '>' inside quoted attribute values.
fn tag_end(text: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (i, c) in text.char_indices().skip(1) {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '>') => return Some(i),
            (None, '<') => return None,
            _ => {}
        }
    }
    None
}

fn local_name(tag: &str) -> &str {
    tag.rsplit(':').next().unwrap_or(tag)
}

fn decode_entities(text: &str) -> std::result::Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let semi = after.find(';').ok_or("Unterminated entity.")?;
        let entity = &after[..semi];
        let decoded = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let code = if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok()
                } else if let Some(dec) = entity.strip_prefix('#') {
                    dec.parse().ok()
                } else {
                    None
                };
                code.and_then(char::from_u32).ok_or_else(|| format!("Unknown entity &{entity};."))?
            }
        };
        out.push(decoded);
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROFILE: &str = r#"<?xml version="1.0"?>
<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1">
	<name>Joe&apos;s &amp; Co</name>
	<SSIDConfig>
		<SSID>
			<hex>4A6F65</hex>
			<name>SSID name</name>
		</SSID>
	</SSIDConfig>
	<MSM>
		<security>
			<authEncryption>
				<authentication>WPA2PSK</authentication>
				<encryption>AES</encryption>
				<useOneX>false</useOneX>
			</authEncryption>
			<sharedKey>
				<keyType>passPhrase</keyType>
				<protected>false</protected>
				<keyMaterial>secret</keyMaterial>
			</sharedKey>
		</security>
	</MSM>
	<MacRandomization xmlns="http://www.microsoft.com/networking/WLAN/profile/v3">
		<enableRandomization>false</enableRandomization>
	</MacRandomization>
</WLANProfile>
"#;

    #[test]
    fn reads_name_authentication_and_key() {
        let info = parse_profile(PROFILE).unwrap();
        assert_eq!(info.name.as_deref(), Some("Joe's & Co"));
        assert_eq!(info.authentication.as_deref(), Some("WPA2PSK"));
        assert!(info.has_key);
        assert_eq!(describe("WPA2PSK"), "WPA2-Personal");

        let open = parse_profile("<WLANProfile><name>Cafe</name><x/></WLANProfile>").unwrap();
        assert_eq!(open, ProfileInfo { name: Some("Cafe".into()), authentication: None, has_key: false });
        assert!(parse_profile("<WLANProfile><name>Cafe</WLANProfile>").is_err());
        assert!(parse_profile("<WLANProfile><name>a &bogus; b</name></WLANProfile>").is_err());
        assert!(parse_profile("not xml").is_err());
    }

    #[test]
    fn normal_wifi_names_keep_the_netsh_quoting() {
        for name in ["Cafe WiFi", "Home", "Joe's (Guest)", "My-Network", ""] {
            let (show, delete) = profile_arguments(Some(name)).unwrap();
            assert_eq!(show, format!("wlan show profile name=\"{name}\""));
            assert_eq!(delete, format!("wlan delete profile name=\"{name}\""));
        }
    }

    #[test]
    fn unsafe_wifi_names_are_refused() {
        for name in ["Cafe\"WiFi", "bad\nname", "bad\rname", "-hidden", "\""] {
            assert!(profile_arguments(Some(name)).is_none(), "{name:?}");
        }
    }

    #[test]
    fn file_names_drop_reserved_characters() {
        assert_eq!(safe("Home/5G: \"fast\""), "Home_5G_ _fast_");
        assert_eq!(utf16_len("Café 😀"), 7);
    }
}
