//! Thin wrapper over the winget command line (App Installer).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use crate::error::{CancelToken, Result};
use crate::infrastructure::process::{self, OutputEncoding, ProcessResult};
use crate::infrastructure::{app_paths, elevation, log};
use crate::json::CiMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WingetPackage {
    pub name: String,
    pub id: String,
    pub version: String,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallResult {
    pub succeeded: bool,
    pub already_installed: bool,
    pub exit_code: i32,
    pub message: String,
}

const COMMON_ARGS: &str = "--accept-source-agreements --disable-interactivity";

static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

pub fn executable_path() -> Option<&'static Path> {
    PATH.get_or_init(locate).as_deref()
}

pub fn is_available() -> bool {
    executable_path().is_some()
}

fn locate() -> Option<PathBuf> {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let alias = Path::new(&local).join(r"Microsoft\WindowsApps\winget.exe");
        if alias.is_file() {
            return Some(alias);
        }
    }
    // Elevated as a different admin, or as SYSTEM: the execution alias isn't there, but the package folder is.
    // (WindowsApps is not listable for most accounts.)
    let program_files = std::env::var("ProgramW6432").or_else(|_| std::env::var("ProgramFiles")).unwrap_or_default();
    if let Ok(entries) = std::fs::read_dir(Path::new(&program_files).join("WindowsApps")) {
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let name = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
                name.starts_with("microsoft.desktopappinstaller_") && name.ends_with("_x64__8wekyb3d8bbwe")
            })
            .collect();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.to_string_lossy().to_lowercase()));
        if let Some(found) = dirs.into_iter().map(|d| d.join("winget.exe")).find(|p| p.is_file()) {
            return Some(found);
        }
    }
    std::env::var("PATH")
        .unwrap_or_default()
        .split(';')
        .filter(|d| !d.trim().is_empty())
        .map(|d| Path::new(d.trim()).join("winget.exe"))
        .find(|p| p.is_file())
}

fn run(arguments: &str, cancel: &CancelToken, timeout: Duration) -> Result<ProcessResult> {
    let exe = executable_path().expect("checked by callers");
    process::run_raw(exe, arguments, cancel, Some(timeout), OutputEncoding::Utf8)
}

/// Everything winget sees as installed, with ids for the ones it can reinstall.
pub fn list_installed(cancel: &CancelToken) -> Result<Vec<WingetPackage>> {
    if !is_available() {
        return Ok(Vec::new());
    }
    let result = run(&format!("list {COMMON_ARGS}"), cancel, Duration::from_secs(180))?;
    if result.stdout.is_empty() {
        log::warn(format!("winget list returned nothing (exit {}).", result.exit_code));
        return Ok(Vec::new());
    }
    Ok(parse_table(&result.stdout))
}

/// Exact package ids → source name (winget export never truncates ids like the table view can).
pub fn export_ids(cancel: &CancelToken) -> Result<CiMap> {
    let mut ids = CiMap::default();
    if !is_available() {
        return Ok(ids);
    }
    let file = app_paths::temp().join(format!("winget-export-{}.json", uuid::Uuid::new_v4().simple()));
    let outcome = (|| -> Result<()> {
        run(
            &format!("export -o \"{}\" --include-versions {COMMON_ARGS}", file.display()),
            cancel,
            Duration::from_secs(180),
        )?;
        if !file.is_file() {
            return Ok(());
        }
        let doc: serde_json::Value = match crate::json::read_file(&file) {
            Ok(d) => d,
            Err(e) => {
                log::warn(format!("Could not read winget export: {e}"));
                return Ok(());
            }
        };
        for source in doc.get("Sources").and_then(|s| s.as_array()).into_iter().flatten() {
            let source_name = source
                .get("SourceDetails")
                .and_then(|d| d.get("Name"))
                .and_then(|n| n.as_str())
                .unwrap_or("winget")
                .to_string();
            for package in source.get("Packages").and_then(|p| p.as_array()).into_iter().flatten() {
                if let Some(id) = package.get("PackageIdentifier").and_then(|i| i.as_str()).filter(|i| !i.is_empty()) {
                    ids.insert(id.to_string(), source_name.clone());
                }
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&file);
    outcome.map(|_| ids)
}

pub fn install(id: &str, source: Option<&str>, cancel: &CancelToken) -> Result<InstallResult> {
    if !is_available() {
        return Ok(InstallResult {
            succeeded: false,
            already_installed: false,
            exit_code: -1,
            message: "winget is not available on this PC.".into(),
        });
    }
    let source_arg = source.filter(|s| !s.is_empty()).map(|s| format!(" --source {s}")).unwrap_or_default();
    // When elevated, prefer a machine-wide install so the app is there for every user; fall back to the
    // package's default scope for packages that only install per user.
    let scope_arg = if elevation::is_administrator() { " --scope machine" } else { "" };
    let timeout = Duration::from_secs(45 * 60);
    let mut result = run(
        &format!(
            "install --id \"{id}\" --exact{source_arg} --silent{scope_arg} --accept-package-agreements {COMMON_ARGS}"
        ),
        cancel,
        timeout,
    )?;
    if !result.succeeded() && !looks_already_installed(&result) && !scope_arg.is_empty() {
        result = run(
            &format!("install --id \"{id}\" --exact{source_arg} --silent --accept-package-agreements {COMMON_ARGS}"),
            cancel,
            timeout,
        )?;
    }
    if looks_already_installed(&result) {
        return Ok(InstallResult {
            succeeded: true,
            already_installed: true,
            exit_code: result.exit_code,
            message: "Already installed.".into(),
        });
    }
    Ok(if result.succeeded() {
        InstallResult { succeeded: true, already_installed: false, exit_code: 0, message: "Installed.".into() }
    } else {
        InstallResult {
            succeeded: false,
            already_installed: false,
            exit_code: result.exit_code,
            message: last_meaningful_line(&result.combined_output())
                .unwrap_or_else(|| format!("winget exited with code {}.", result.exit_code)),
        }
    })
}

/// Finds a winget package whose name matches exactly, for apps the old PC couldn't match itself.
pub fn find_by_name(name: &str, cancel: &CancelToken) -> Result<Option<WingetPackage>> {
    if !is_available() {
        return Ok(None);
    }
    let result = run(
        &format!("search --name \"{}\" --exact --source winget {COMMON_ARGS}", name.replace('"', "")),
        cancel,
        Duration::from_secs(120),
    )?;
    if !result.succeeded() {
        return Ok(None);
    }
    let mut rows = parse_table(&result.stdout);
    Ok(if rows.len() == 1 { rows.pop() } else { None })
}

pub fn uninstall_arguments(id: &str) -> String {
    format!("uninstall --id \"{id}\" --exact --silent {COMMON_ARGS}")
}

fn looks_already_installed(result: &ProcessResult) -> bool {
    let output = result.combined_output().to_lowercase();
    output.contains("already installed")
        || output.contains("no available upgrade found")
        || output.contains("no newer package versions")
}

fn last_meaningful_line(text: &str) -> Option<String> {
    text.split('\n')
        .map(|l| clean_line(l).trim().to_string())
        .rfind(|l| l.chars().count() > 3 && !l.chars().all(|c| matches!(c, '█' | '▒' | ' ' | '-' | '\\' | '|' | '/')))
}

/// Drops the line ending, then any progress-spinner frames winget overwrote with carriage returns.
pub fn clean_line(line: &str) -> &str {
    let line = line.trim_end_matches('\r');
    match line.rfind('\r') {
        Some(i) => &line[i + 1..],
        None => line,
    }
}

/// Parses winget's table output. Column positions come from the header line above the dashed rule, so localized
/// headers work; names truncated with "…" are kept as-is for prefix matching. Positions count characters, as
/// winget lays the table out by character.
pub fn parse_table(output: &str) -> Vec<WingetPackage> {
    let lines: Vec<Vec<char>> = output.split('\n').map(|l| clean_line(l).trim_end().chars().collect()).collect();
    let Some(rule) = lines.iter().position(|l| l.len() > 10 && l.iter().all(|&c| c == '-')) else {
        return Vec::new();
    };
    if rule == 0 {
        return Vec::new();
    }
    let header = &lines[rule - 1];
    let starts: Vec<usize> =
        (0..header.len()).filter(|&i| header[i] != ' ' && (i == 0 || header[i - 1] == ' ')).collect();
    if starts.len() < 3 {
        return Vec::new();
    }

    let mut rows: Vec<Vec<String>> = Vec::new();
    for line in &lines[rule + 1..] {
        if line.len() < starts[1] || line.iter().all(|&c| c == ' ') {
            continue;
        }
        let cells: Vec<String> = (0..starts.len())
            .map(|c| {
                let from = starts[c];
                let to = if c + 1 < starts.len() { starts[c + 1] } else { line.len() };
                if from >= line.len() {
                    String::new()
                } else {
                    line[from..to.min(line.len())].iter().collect::<String>().trim().to_string()
                }
            })
            .collect();
        // A footer like "3 upgrades available." has no Id column.
        if cells[1].is_empty() {
            continue;
        }
        rows.push(cells);
    }

    // Columns: Name, Id, Version, [Available], [Source]. With four columns, the fourth is a source if it holds names.
    let source_column = if starts.len() >= 5 {
        Some(4)
    } else if starts.len() == 4 {
        let values: Vec<&String> = rows.iter().map(|r| &r[3]).filter(|v| !v.is_empty()).collect();
        let lettered = values.iter().filter(|v| v.chars().next().is_some_and(char::is_alphabetic)).count();
        (!values.is_empty() && lettered > values.len() / 2).then_some(3)
    } else {
        None
    };

    rows.into_iter()
        .map(|r| WingetPackage {
            name: r[0].clone(),
            id: r[1].clone(),
            version: r[2].trim_start_matches(['>', '<', ' ']).to_string(),
            source: source_column.map(|c| r[c].clone()).unwrap_or_default(),
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const OUTPUT: &str = concat!(
        "\r   - \r   \\ \r",
        "Name                       Id                          Version      Available    Source\r\n",
        "----------------------------------------------------------------------------------------\r\n",
        "1Password                  AgileBits.1Password         > 8.12.36.40              winget\r\n",
        "Brave                      ARP\\Machine\\X86\\BraveSoftwa… 155.1.97.57\r\n",
        "Adobe Acrobat (64-bit)     Adobe.Acrobat.Pro           26.002.22031 26.003.1     winget\r\n",
        "Some Very Long Program Na… Vendor.SomeVeryLongProgram  1.0                       winget\r\n",
        "WhatsApp                   9NKSQGP7F2NH                2.2.1                     msstore\r\n",
        "\r\n",
        "3 upgrades available.\r\n",
    );

    #[test]
    fn parses_columns_from_the_header_positions() {
        let rows = parse_table(OUTPUT);
        assert_eq!(rows.len(), 5);
        assert_eq!(
            rows[0],
            WingetPackage {
                name: "1Password".into(),
                id: "AgileBits.1Password".into(),
                version: "8.12.36.40".into(),
                source: "winget".into()
            }
        );
        assert_eq!(rows[1].source, "");
        assert_eq!(rows[1].id, r"ARP\Machine\X86\BraveSoftwa…");
        assert_eq!(rows[2].id, "Adobe.Acrobat.Pro");
        assert_eq!(rows[2].version, "26.002.22031");
        assert_eq!(rows[3].name, "Some Very Long Program Na…");
        assert_eq!(rows[4].source, "msstore");
    }

    #[test]
    fn cleans_spinner_frames() {
        assert_eq!(clean_line("  - \r  \\ \rDone\r"), "Done");
        assert_eq!(
            last_meaningful_line("Installing\n██████▒▒▒\n  -  \nInstaller failed with exit code 1603\n"),
            Some("Installer failed with exit code 1603".into())
        );
    }
}
