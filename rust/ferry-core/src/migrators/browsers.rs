//! Browser profiles: Chrome, Edge, Brave, Vivaldi, Opera (bookmarks, history, extensions, settings) and Firefox
//! (all of that plus saved passwords), and Thunderbird mail. Chromium browsers lock saved passwords and cookies to
//! the old PC, so those are left out rather than copied in a form the new PC can't read.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::appdata::source_folder;
use super::files::measure_all;
use super::{Migrator, join_under};
use crate::engine::{CaptureContext, EntryStream, RestoreContext, RestoreFileOptions, ScanContext};
use crate::error::{CancelToken, Result};
use crate::infrastructure::exclusions::ExclusionRules;
use crate::infrastructure::ini::IniFile;
use crate::infrastructure::known_folders::{KnownFolder, LOCAL_APP_DATA, ROAMING_APP_DATA};
use crate::infrastructure::paths;
use crate::infrastructure::running_apps;
use crate::model::{ConflictPolicy, InventoryItem, MigrationCategory, UserProfileInfo};
use crate::packaging::{EntryKind, entry_after, entry_split_first};

const ID: &str = "browsers";

struct Chromium {
    key: &'static str,
    name: &'static str,
    base: KnownFolder,
    user_data: &'static str,
    process: &'static str,
    single_profile: bool,
}

const fn chromium(key: &'static str, name: &'static str, user_data: &'static str, process: &'static str) -> Chromium {
    Chromium { key, name, base: LOCAL_APP_DATA, user_data, process, single_profile: false }
}

const CHROMIUM_BROWSERS: &[Chromium] = &[
    chromium("chrome", "Google Chrome", r"Google\Chrome\User Data", "chrome"),
    chromium("edge", "Microsoft Edge", r"Microsoft\Edge\User Data", "msedge"),
    chromium("brave", "Brave", r"BraveSoftware\Brave-Browser\User Data", "brave"),
    chromium("vivaldi", "Vivaldi", r"Vivaldi\User Data", "vivaldi"),
    chromium("chromium", "Chromium", r"Chromium\User Data", "chrome"),
    Chromium {
        key: "opera",
        name: "Opera",
        base: ROAMING_APP_DATA,
        user_data: r"Opera Software\Opera Stable",
        process: "opera",
        single_profile: true,
    },
];

const LOCAL_STATE_ENTRY: &str = "_LocalState.json";
const PROFILES_ENTRY: &str = "_profiles.json";
const FIREFOX_KEY: &str = "firefox";
const THUNDERBIRD_KEY: &str = "thunderbird";

/// Files Chromium encrypts with a key tied to the old PC's Windows account, plus caches and device state.
const CHROMIUM_EXCLUSIONS: &[&str] = &[
    "Login Data",
    "Login Data-journal",
    "Login Data For Account",
    "Login Data For Account-journal",
    "Cookies",
    "Cookies-journal",
    r"Network\Cookies",
    r"Network\Cookies-journal",
    "Safe Browsing*",
    "File System",
    "optimization_guide*",
    "Download Service",
    "GCM Store",
    "BudgetDatabase",
    "Local State",
    "Trust Tokens*",
    "DIPS*",
    "heavy_ad_intervention_opt_out*",
    "VideoDecodeStats",
    "shared_proto_db",
    "Site Characteristics Database",
    "*.tmp",
    r"**\Cache",
    r"**\Code Cache",
    r"**\GPUCache",
    r"**\DawnCache",
    r"**\DawnGraphiteCache",
    r"**\DawnWebGPUCache",
    r"**\GrShaderCache",
    r"**\ShaderCache",
    r"**\Service Worker\CacheStorage",
    r"**\Service Worker\ScriptCache",
    "Crashpad",
    "LOCK",
    "lockfile",
    "SingletonLock",
    "SingletonCookie",
    "SingletonSocket",
];

const FIREFOX_EXCLUSIONS: &[&str] = &[
    "cache2",
    "startupCache",
    "thumbnails",
    "crashes",
    "minidumps",
    "datareporting",
    "saved-telemetry-pings",
    "shader-cache",
    "parent.lock",
    "lock",
    ".parentlock",
    "*.tmp",
    r"storage\temporary",
    "safebrowsing",
];

const THUNDERBIRD_EXTRA_EXCLUSIONS: &[&str] = &["Crash Reports", "Pending Pings"];

fn browser_by_key(key: &str) -> Option<&'static Chromium> {
    CHROMIUM_BROWSERS.iter().find(|b| b.key == key)
}

fn rules_for(base: &ExclusionRules, key: &str) -> ExclusionRules {
    match key {
        FIREFOX_KEY => base.with(FIREFOX_EXCLUSIONS),
        THUNDERBIRD_KEY => base.with(FIREFOX_EXCLUSIONS).with(THUNDERBIRD_EXTRA_EXCLUSIONS),
        _ => base.with(CHROMIUM_EXCLUSIONS),
    }
}

fn read_json(path: &Path) -> Option<Value> {
    let bytes = fs::read(path).ok()?;
    parse_json(&bytes)
}

fn parse_json(bytes: &[u8]) -> Option<Value> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    serde_json::from_slice(bytes).ok()
}

/// The object at `key`, replacing anything that isn't an object.
fn object_at<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    if !map.get(key).is_some_and(Value::is_object) {
        map.insert(key.to_string(), Value::Object(Map::new()));
    }
    map.get_mut(key).and_then(Value::as_object_mut).expect("set above")
}

/// (profile folder, display name) for each profile of a Chromium browser.
fn chromium_profiles(user_data: &str, browser: &Chromium) -> Vec<(String, String)> {
    if browser.single_profile {
        return vec![("Default".into(), "Default profile".into())];
    }
    let mut profiles = Vec::new();
    let local_state = read_json(&Path::new(user_data).join("Local State"));
    if let Some(cache) = local_state.as_ref().and_then(|s| s.pointer("/profile/info_cache")).and_then(Value::as_object)
    {
        for (dir, info) in cache {
            if !Path::new(user_data).join(dir).is_dir() {
                continue;
            }
            let name = info.get("name").and_then(Value::as_str).unwrap_or(dir);
            let label = match info.get("user_name").and_then(Value::as_str) {
                Some(email) if !email.is_empty() => format!("{name} ({email})"),
                _ => name.to_string(),
            };
            profiles.push((dir.clone(), label));
        }
    }
    if !profiles.iter().any(|(d, _)| d.eq_ignore_ascii_case("Default")) && Path::new(user_data).join("Default").is_dir()
    {
        profiles.push(("Default".into(), "Default profile".into()));
    }
    profiles
}

struct FirefoxProfile {
    folder: String,
    path: String,
    name: String,
}

fn firefox_profiles(root: &str) -> Vec<FirefoxProfile> {
    let ini = IniFile::load(&Path::new(root).join("profiles.ini"));
    let mut profiles = Vec::new();
    for (section, values) in ini.sections.iter().filter(|(name, _)| paths::starts_with_ci(name, "Profile")) {
        let value = |key: &str| values.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        let Some(path) = value("Path").filter(|p| !p.is_empty()) else { continue };
        let full = if value("IsRelative") != Some("0") {
            paths::join(root, &path.replace('/', "\\"))
        } else {
            path.to_string()
        };
        if !Path::new(&full).is_dir() {
            continue;
        }
        profiles.push(FirefoxProfile {
            folder: paths::file_name(full.trim_end_matches('\\')).to_string(),
            name: value("Name").unwrap_or(section).to_string(),
            path: full,
        });
    }
    profiles
}

fn firefox_source_root(user: &UserProfileInfo) -> String {
    paths::join(&source_folder(user, ROAMING_APP_DATA), r"Mozilla\Firefox")
}

fn firefox_target_root(ctx: &RestoreContext, target: &UserProfileInfo) -> String {
    paths::join(&ctx.target_folder(target, ROAMING_APP_DATA), r"Mozilla\Firefox")
}

/// A profile that was only just created on this PC: little history and no real bookmarks.
fn is_fresh_chromium_profile(dir: &str) -> bool {
    let size = |name: &str| fs::metadata(Path::new(dir).join(name)).map(|m| m.len()).unwrap_or(0);
    size("History") < 2 << 20 && size("Bookmarks") < 8 << 10
}

#[derive(Default)]
struct RestoreState {
    /// Item id → profile folder name chosen on this PC (may differ when the original name is taken).
    target_dirs: HashMap<String, String>,
    blocked: HashSet<String>,
    /// Profile folders (redirected, lower-cased) already used by an item in this restore.
    assigned: HashSet<String>,
    firefox_ini: Vec<(InventoryItem, HashMap<String, String>)>,
}

fn state<R>(ctx: &RestoreContext, f: impl FnOnce(&mut RestoreState) -> R) -> R {
    ctx.with_state::<RestoreState, _>(ID, f)
}

pub struct BrowsersMigrator;

impl BrowsersMigrator {
    /// Picks where a profile goes. A profile folder that is new or barely used on this PC is replaced (its old
    /// contents go to undo storage); one that holds real data is kept, and the incoming profile gets a new folder.
    ///
    /// Folders already filled earlier in this restore are never picked again or replaced, so two old profiles (or
    /// two old users mapped to one new user) can't overwrite each other. Returns None when there's nowhere to put it.
    fn prepare_target(
        &self,
        ctx: &RestoreContext,
        item: &InventoryItem,
        target: &UserProfileInfo,
        key: &str,
    ) -> Result<Option<String>> {
        let profile = item.prop("profile").unwrap_or_default();
        let slot = |logical: &str| ctx.redirect(logical).to_lowercase();
        let taken = |logical: &str| {
            let slot = slot(logical);
            state(ctx, |s| s.assigned.contains(&slot))
        };
        let claim = |logical: &str| {
            let slot = slot(logical);
            state(ctx, |s| s.assigned.insert(slot))
        };
        let exists = |logical: &str| Path::new(&ctx.redirect(logical)).is_dir();

        match key {
            FIREFOX_KEY => {
                let profiles = paths::join(&firefox_target_root(ctx, target), "Profiles");
                let mut dir = profile.to_string();
                let mut n = 2;
                while exists(&paths::join(&profiles, &dir)) || taken(&paths::join(&profiles, &dir)) {
                    dir = format!("{profile}-{n}");
                    n += 1;
                }
                claim(&paths::join(&profiles, &dir));
                Ok(Some(dir))
            }
            THUNDERBIRD_KEY => {
                let root = paths::join(&ctx.target_folder(target, ROAMING_APP_DATA), "Thunderbird");
                if !claim(&root) {
                    return Ok(None);
                }
                ctx.replace_directory(&root)?;
                Ok(Some(String::new()))
            }
            _ => {
                let Some(browser) = browser_by_key(key) else { return Ok(None) };
                let user_data = paths::join(&ctx.target_folder(target, browser.base), browser.user_data);
                if browser.single_profile {
                    if !claim(&user_data) {
                        return Ok(None);
                    }
                    ctx.replace_directory(&user_data)?;
                    return Ok(Some(String::new()));
                }
                let same = paths::join(&user_data, profile);
                if !taken(&same) {
                    if !exists(&same) {
                        claim(&same);
                        return Ok(Some(profile.to_string()));
                    }
                    if is_fresh_chromium_profile(&ctx.redirect(&same)) {
                        ctx.replace_directory(&same)?;
                        claim(&same);
                        return Ok(Some(profile.to_string()));
                    }
                }
                let mut n = 1;
                while exists(&paths::join(&user_data, &format!("Profile {n}")))
                    || taken(&paths::join(&user_data, &format!("Profile {n}")))
                {
                    n += 1;
                }
                let dir = format!("Profile {n}");
                claim(&paths::join(&user_data, &dir));
                ctx.results.info(
                    item,
                    format!(
                        "This PC already has a {} profile in use, so this one was added as a separate profile \
                         (pick it from the profile menu in the browser's toolbar).",
                        browser.name
                    ),
                );
                Ok(Some(dir))
            }
        }
    }

    /// Adds the profile to the browser's profile list on this PC, keeping this PC's own encryption key.
    fn merge_local_state(
        &self,
        ctx: &RestoreContext,
        item: &InventoryItem,
        incoming_bytes: &[u8],
        user_data: &str,
        browser: &Chromium,
        target_dir: &str,
    ) -> Result<()> {
        let logical = paths::join(user_data, "Local State");
        if browser.single_profile {
            if !Path::new(&ctx.redirect(&logical)).exists() {
                ctx.write_bytes(item, &logical, incoming_bytes, false)?;
            }
            return Ok(());
        }
        let incoming = parse_json(incoming_bytes).and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        });
        let source_dir = item.prop("profile").unwrap_or_default();
        let info = incoming
            .as_ref()
            .and_then(|m| m.get("profile"))
            .and_then(|p| p.get("info_cache"))
            .and_then(|c| c.get(source_dir))
            .cloned();
        let existing = read_json(Path::new(&ctx.redirect(&logical))).and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        });

        let mut result = match existing {
            Some(existing) => existing,
            None => {
                // Nothing here yet: take the old PC's settings, listing just this profile.
                let mut result = incoming.unwrap_or_default();
                let profile = object_at(&mut result, "profile");
                profile.insert("info_cache".into(), Value::Object(Map::new()));
                profile.insert("last_used".into(), json!(target_dir));
                profile.insert("last_active_profiles".into(), json!([target_dir]));
                result
            }
        };
        let cache = object_at(object_at(&mut result, "profile"), "info_cache");
        match info {
            Some(Value::Object(mut info)) => {
                if !target_dir.eq_ignore_ascii_case(source_dir) {
                    let name = info.get("name").and_then(Value::as_str).unwrap_or("Profile").to_string();
                    info.insert("name".into(), json!(format!("{name} (from {})", ctx.source_computer())));
                }
                cache.insert(target_dir.to_string(), Value::Object(info));
            }
            _ if !cache.contains_key(target_dir) => {
                cache.insert(target_dir.to_string(), json!({ "name": format!("From {}", ctx.source_computer()) }));
            }
            _ => {}
        }
        let bytes = serde_json::to_vec(&result)?;
        ctx.write_bytes(item, &logical, &bytes, true)
    }

    /// Registers the moved profile in profiles.ini. On a PC without Firefox profiles it becomes the default.
    fn update_firefox_profiles(
        &self,
        ctx: &RestoreContext,
        item: &InventoryItem,
        target: &UserProfileInfo,
        data: &HashMap<String, String>,
        folder: &str,
    ) -> Result<()> {
        let logical = paths::join(&firefox_target_root(ctx, target), "profiles.ini");
        let existing_path = ctx.redirect(&logical);
        let had_profiles = Path::new(&existing_path).is_file();
        let mut ini = if had_profiles { IniFile::load(Path::new(&existing_path)) } else { IniFile::default() };
        let relative_path = format!("Profiles/{folder}");

        let already_listed = ini.sections.iter().any(|(name, values)| {
            paths::starts_with_ci(name, "Profile")
                && values.iter().any(|(k, v)| k == "Path" && v.eq_ignore_ascii_case(&relative_path))
        });
        if already_listed {
            return Ok(());
        }

        if !had_profiles {
            ini.set("General", "StartWithLastProfile", "1");
            ini.set("General", "Version", "2");
        }
        let mut index = 0;
        while ini.sections.iter().any(|(name, _)| name.eq_ignore_ascii_case(&format!("Profile{index}"))) {
            index += 1;
        }
        let mut name = data.get("name").filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| folder.to_string());
        if had_profiles {
            name = format!("{name} (from {})", ctx.source_computer());
        }
        let section = format!("Profile{index}");
        ini.set(&section, "Name", &name);
        ini.set(&section, "IsRelative", "1");
        ini.set(&section, "Path", &relative_path);
        if !had_profiles {
            ini.set(&section, "Default", "1");
            // Firefox pins each installation to a profile; carry the old PC's pins over for this profile.
            let source = IniFile::parse(data.get("profiles").map(String::as_str).unwrap_or_default());
            let old_folder = format!("/{}", data.get("folder").map(String::as_str).unwrap_or_default());
            for (install, values) in source.sections.iter().filter(|(name, _)| paths::starts_with_ci(name, "Install")) {
                if values.iter().any(|(k, v)| k == "Default" && paths::ends_with_ci(v, &old_folder)) {
                    ini.set(install, "Default", &relative_path);
                    ini.set(install, "Locked", "1");
                }
            }
        }
        ctx.write_bytes(item, &logical, ini.to_string().as_bytes(), true)?;
        if had_profiles {
            ctx.results.manual_step(format!(
                "In Firefox, open about:profiles and choose \"{name}\" to use the profile from {}.",
                ctx.source_computer()
            ));
        }
        Ok(())
    }
}

fn restore_path(
    ctx: &RestoreContext,
    item: &InventoryItem,
    entry: &mut EntryStream,
    root: &str,
    relative: &str,
    cancel: &CancelToken,
) -> Result<()> {
    let Some(path) = join_under(ctx, item, entry, root, relative)? else { return Ok(()) };
    let path = path.as_str();
    ctx.status(Some(item), Some(path));
    if entry.header().kind == EntryKind::Directory {
        return ctx.restore_directory(&entry.header().clone(), path);
    }
    let options = RestoreFileOptions {
        remap: Some(ctx.remapper_for(item)),
        policy: Some(ConflictPolicy::Overwrite),
        remap_text: true,
        background: true,
    };
    ctx.restore_file(entry, item, path, &options, cancel).map(|_| ())
}

impl Migrator for BrowsersMigrator {
    fn id(&self) -> &'static str {
        ID
    }

    fn category(&self) -> MigrationCategory {
        MigrationCategory::BrowsersAndEmail
    }

    fn order(&self) -> i32 {
        40
    }

    fn scan(&self, ctx: &ScanContext, cancel: &CancelToken) -> Result<()> {
        let mut jobs: Vec<(InventoryItem, String, ExclusionRules)> = Vec::new();
        for user in &ctx.users {
            cancel.check()?;
            ctx.status(&format!("Looking for {}'s browsers", user.user_name));
            for browser in CHROMIUM_BROWSERS {
                let user_data = paths::join(&source_folder(user, browser.base), browser.user_data);
                if !Path::new(&user_data).is_dir() {
                    continue;
                }
                let running = running_apps::is_running(browser.process);
                for (dir, name) in chromium_profiles(&user_data, browser) {
                    let mut item = self.new_item(
                        &format!("{}:{}:{dir}", user.sid, browser.key),
                        &user.account_name,
                        &format!("{} — {name}", browser.name),
                        Some(&user.sid),
                    );
                    let path = if browser.single_profile { user_data.clone() } else { paths::join(&user_data, &dir) };
                    item.description = Some("Bookmarks, history, extensions and settings".into());
                    item.set_prop("browser", browser.key);
                    item.set_prop("profile", dir.as_str());
                    item.set_prop("path", path.as_str());
                    item.warnings.push(format!(
                        "Saved passwords and cookies can't be moved: {} locks them to this PC. \
                         Turn on sync (or export your passwords) before switching PCs, and sign in again on the new one.",
                        browser.name
                    ));
                    if running {
                        item.warnings.push(format!(
                            "{} is open. Close it before moving so nothing is half-written.",
                            browser.name
                        ));
                    }
                    jobs.push((item, path, rules_for(&ctx.exclusions, browser.key)));
                }
            }

            let firefox_running = running_apps::is_running("firefox");
            for profile in firefox_profiles(&firefox_source_root(user)) {
                let mut item = self.new_item(
                    &format!("{}:{FIREFOX_KEY}:{}", user.sid, profile.folder),
                    &user.account_name,
                    &format!("Firefox — {}", profile.name),
                    Some(&user.sid),
                );
                item.description = Some("Bookmarks, history, saved passwords, extensions and settings".into());
                item.set_prop("browser", FIREFOX_KEY);
                item.set_prop("profile", profile.folder.as_str());
                item.set_prop("path", profile.path.as_str());
                item.set_prop("name", profile.name.as_str());
                if firefox_running {
                    item.warnings.push("Firefox is open. Close it before moving so nothing is half-written.".into());
                }
                jobs.push((item, profile.path, rules_for(&ctx.exclusions, FIREFOX_KEY)));
            }

            let thunderbird = paths::join(&source_folder(user, ROAMING_APP_DATA), "Thunderbird");
            if Path::new(&thunderbird).join("profiles.ini").is_file() {
                let mut item = self.new_item(
                    &format!("{}:{THUNDERBIRD_KEY}", user.sid),
                    &user.account_name,
                    "Thunderbird email",
                    Some(&user.sid),
                );
                item.description = Some("Mail, accounts, address books and settings".into());
                item.set_prop("browser", THUNDERBIRD_KEY);
                item.set_prop("path", thunderbird.as_str());
                jobs.push((item, thunderbird, rules_for(&ctx.exclusions, THUNDERBIRD_KEY)));
            }
        }
        for item in measure_all(jobs) {
            ctx.add(item);
        }
        Ok(())
    }

    fn capture(&self, ctx: &mut CaptureContext, items: &[InventoryItem], cancel: &CancelToken) -> Result<()> {
        for item in items {
            cancel.check()?;
            let key = item.prop("browser").unwrap_or_default();
            let path = item.prop("path").unwrap_or_default();
            let profile = item.prop("profile").unwrap_or_default();
            let sid = item.user_sid.as_deref().unwrap_or_default();
            let Some(user) = ctx.user_of(item) else { continue };
            ctx.status(Some(item), None);
            let rules = rules_for(&ctx.exclusions, key);
            match key {
                FIREFOX_KEY => {
                    let root = Path::new(&firefox_source_root(user)).to_path_buf();
                    let read = |name: &str| fs::read_to_string(root.join(name)).unwrap_or_default();
                    let data = BTreeMap::from([
                        ("profiles", read("profiles.ini")),
                        ("installs", read("installs.ini")),
                        ("folder", profile.to_string()),
                        ("name", item.prop("name").unwrap_or_default().to_string()),
                    ]);
                    ctx.writer.write_json(&self.entry(&[sid, FIREFOX_KEY, PROFILES_ENTRY]), &item.id, &data, None)?;
                    let prefix = self.entry(&[sid, FIREFOX_KEY, profile]);
                    ctx.capture_folder(item, Path::new(path), &prefix, Some(&rules), cancel)?;
                }
                THUNDERBIRD_KEY => {
                    let prefix = self.entry(&[sid, THUNDERBIRD_KEY]);
                    ctx.capture_folder(item, Path::new(path), &prefix, Some(&rules), cancel)?;
                }
                _ => {
                    let Some(browser) = browser_by_key(key) else { continue };
                    let user_data = paths::join(&source_folder(user, browser.base), browser.user_data);
                    if let Some(Value::Object(mut local_state)) = read_json(&Path::new(&user_data).join("Local State"))
                    {
                        // The encryption key is tied to this PC's Windows account; the new PC must make its own.
                        local_state.remove("os_crypt");
                        let bytes = serde_json::to_vec(&local_state)?;
                        ctx.writer.write_data(
                            &self.entry(&[sid, key, profile, LOCAL_STATE_ENTRY]),
                            &item.id,
                            &bytes,
                            None,
                        )?;
                    }
                    let prefix = self.entry(&[sid, key, profile]);
                    ctx.capture_folder(item, Path::new(path), &prefix, Some(&rules), cancel)?;
                }
            }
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
        let Some(target) = ctx.try_get_target_user(item) else { return Ok(()) };
        let key = item.prop("browser").unwrap_or_default();
        let sid = item.user_sid.as_deref().unwrap_or_default();

        let (known, blocked) = state(ctx, |s| (s.target_dirs.get(&item.id).cloned(), s.blocked.contains(&item.id)));
        if blocked {
            return Ok(());
        }
        let target_dir = match known {
            Some(dir) => dir,
            None => {
                let process = match key {
                    FIREFOX_KEY => "firefox",
                    THUNDERBIRD_KEY => "thunderbird",
                    _ => match browser_by_key(key) {
                        Some(browser) => browser.process,
                        None => return Ok(()),
                    },
                };
                if !ctx.simulate_commands()
                    && let Some(problem) = running_apps::ensure_closed(process, ctx.options.close_running_apps, cancel)?
                {
                    state(ctx, |s| s.blocked.insert(item.id.clone()));
                    ctx.results.mark_failed(item, problem);
                    return Ok(());
                }
                match self.prepare_target(ctx, item, target, key)? {
                    Some(dir) => {
                        state(ctx, |s| s.target_dirs.insert(item.id.clone(), dir.clone()));
                        dir
                    }
                    None => {
                        state(ctx, |s| s.blocked.insert(item.id.clone()));
                        let first_word = item.name.split(' ').next().unwrap_or_default();
                        ctx.results.mark_skipped(
                            item,
                            format!(
                                "Another {first_word} profile was already moved to {} in this migration; only one can go to the same user.",
                                target.user_name
                            ),
                        );
                        return Ok(());
                    }
                }
            }
        };

        match key {
            FIREFOX_KEY => {
                let Some(rest) = entry_after(entry.name(), &self.entry(&[sid, FIREFOX_KEY])).map(str::to_string) else {
                    return Ok(());
                };
                if rest == PROFILES_ENTRY {
                    let data: HashMap<String, String> = entry.read_json()?;
                    state(ctx, |s| s.firefox_ini.push((item.clone(), data)));
                    return Ok(());
                }
                let (_, relative) = entry_split_first(&rest);
                let profiles = paths::join(&firefox_target_root(ctx, target), "Profiles");
                restore_path(ctx, item, entry, &profiles, &paths::join(&target_dir, relative), cancel)
            }
            THUNDERBIRD_KEY => {
                let Some(relative) =
                    entry_after(entry.name(), &self.entry(&[sid, THUNDERBIRD_KEY])).map(str::to_string)
                else {
                    return Ok(());
                };
                let root = paths::join(&ctx.target_folder(target, ROAMING_APP_DATA), "Thunderbird");
                restore_path(ctx, item, entry, &root, &relative, cancel)
            }
            _ => {
                let Some(browser) = browser_by_key(key) else { return Ok(()) };
                let user_data = paths::join(&ctx.target_folder(target, browser.base), browser.user_data);
                let profile = item.prop("profile").unwrap_or_default();
                let Some(relative) = entry_after(entry.name(), &self.entry(&[sid, key, profile])).map(str::to_string)
                else {
                    return Ok(());
                };
                if relative == LOCAL_STATE_ENTRY {
                    let bytes = entry.read_all_bytes()?;
                    return self.merge_local_state(ctx, item, &bytes, &user_data, browser, &target_dir);
                }
                let relative = if browser.single_profile { relative } else { paths::join(&target_dir, &relative) };
                restore_path(ctx, item, entry, &user_data, &relative, cancel)
            }
        }
    }

    fn complete_restore(&self, ctx: &RestoreContext, items: &[InventoryItem], _cancel: &CancelToken) -> Result<()> {
        let (inis, blocked, target_dirs) =
            state(ctx, |s| (std::mem::take(&mut s.firefox_ini), s.blocked.clone(), s.target_dirs.clone()));
        for (item, data) in &inis {
            if blocked.contains(&item.id) {
                continue;
            }
            let Some(target) = ctx.try_get_target_user(item) else { continue };
            let folder = target_dirs.get(&item.id).or_else(|| data.get("folder")).cloned().unwrap_or_default();
            self.update_firefox_profiles(ctx, item, target, data, &folder)?;
        }
        for item in items {
            let Some(browser) = item.prop("browser") else { continue };
            if browser != FIREFOX_KEY && browser != THUNDERBIRD_KEY && !blocked.contains(&item.id) {
                ctx.results.info(item, "Sign in to the browser on this PC to bring back saved passwords through sync.");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    #[test]
    fn chromium_profiles_come_from_local_state() {
        let dir = test_support::new_folder("chromium-profiles");
        for name in ["Default", "Profile 1", "Profile 7"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        let local_state = json!({
            "profile": { "info_cache": {
                "Profile 1": { "name": "Work", "user_name": "someone@example.com" },
                "Profile 2": { "name": "Gone" },
                "Default": { "name": "Person 1", "user_name": "" },
            }}
        });
        fs::write(dir.join("Local State"), serde_json::to_vec(&local_state).unwrap()).unwrap();
        let chrome = browser_by_key("chrome").unwrap();
        let profiles = chromium_profiles(dir.to_str().unwrap(), chrome);
        assert_eq!(
            profiles,
            vec![
                ("Profile 1".to_string(), "Work (someone@example.com)".to_string()),
                ("Default".to_string(), "Person 1".to_string()),
            ]
        );
        let opera = browser_by_key("opera").unwrap();
        assert_eq!(chromium_profiles(dir.to_str().unwrap(), opera).len(), 1);
    }

    #[test]
    fn firefox_profiles_read_profiles_ini() {
        let root = test_support::new_folder("firefox-profiles");
        fs::create_dir_all(root.join(r"Profiles\abcd.default-release")).unwrap();
        let elsewhere = test_support::new_folder("firefox-elsewhere");
        fs::write(
            root.join("profiles.ini"),
            format!(
                "[General]\r\nStartWithLastProfile=1\r\n\r\n[Profile0]\r\nName=default-release\r\nIsRelative=1\r\nPath=Profiles/abcd.default-release\r\n\r\n\
                 [Profile1]\r\nName=Old\r\nIsRelative=1\r\nPath=Profiles/missing\r\n\r\n[Profile2]\r\nIsRelative=0\r\nPath={}\r\n",
                elsewhere.display()
            ),
        )
        .unwrap();
        let profiles = firefox_profiles(root.to_str().unwrap());
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].folder, "abcd.default-release");
        assert_eq!(profiles[0].name, "default-release");
        assert!(profiles[0].path.ends_with(r"Profiles\abcd.default-release"));
        assert_eq!(profiles[1].name, "Profile2");
        assert_eq!(profiles[1].path, elsewhere.to_str().unwrap());
    }

    #[test]
    fn fresh_profile_detection() {
        let dir = test_support::new_folder("fresh-profile");
        assert!(is_fresh_chromium_profile(dir.to_str().unwrap()));
        fs::write(dir.join("Bookmarks"), vec![b' '; 9000]).unwrap();
        assert!(!is_fresh_chromium_profile(dir.to_str().unwrap()));
    }

    #[test]
    fn object_at_replaces_non_objects() {
        let mut map = Map::new();
        map.insert("profile".into(), json!(5));
        object_at(&mut map, "profile").insert("x".into(), json!(1));
        assert_eq!(Value::Object(map), json!({ "profile": { "x": 1 } }));
    }
}
