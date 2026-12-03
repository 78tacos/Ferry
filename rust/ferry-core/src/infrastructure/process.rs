//! Running Windows tools (reg, netsh, winget, PowerShell) with captured output, a timeout and cancellation.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use windows::Win32::Globalization::{CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS, MultiByteToWideChar};

use crate::error::{CancelToken, Error, Result};
use crate::infrastructure::log;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Debug, Default)]
pub struct ProcessResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl ProcessResult {
    pub fn succeeded(&self) -> bool {
        self.exit_code == 0
    }

    pub fn combined_output(&self) -> String {
        if self.stderr.trim().is_empty() { self.stdout.clone() } else { format!("{}\r\n{}", self.stdout, self.stderr) }
    }
}

/// How a tool encodes its redirected output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputEncoding {
    /// Console tools such as netsh and reg write in the OEM code page when redirected.
    Oem,
    Utf8,
}

/// Full path of a tool in System32, so we never pick up a same-named program from the current directory.
pub fn system32(exe: &str) -> PathBuf {
    PathBuf::from(super::known_folders::system_dir()).join(exe)
}

/// True when `value` can sit inside a tool's own double quotes (`name="…"`, `/n"…"`) without breaking out of them
/// or being read as a new switch.
pub fn is_safe_quoted_value(value: Option<&str>) -> bool {
    match value {
        None | Some("") => true,
        Some(v) => !v.starts_with('-') && !v.contains(['"', '\r', '\n']),
    }
}

/// The command-line text Windows programs parse back into `arguments` (the same quoting .NET's
/// `ProcessStartInfo.ArgumentList` and Rust's `Command::args` use). Undo stores that text and runs it later with
/// [`run_raw`].
pub fn format_arguments<S: AsRef<str>>(arguments: &[S]) -> String {
    let mut out = String::new();
    for argument in arguments {
        let argument = argument.as_ref();
        if !out.is_empty() {
            out.push(' ');
        }
        if !argument.is_empty() && !argument.chars().any(|c| c.is_whitespace() || c == '"') {
            out.push_str(argument);
            continue;
        }
        out.push('"');
        let chars: Vec<char> = argument.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            i += 1;
            if c == '\\' {
                let mut slashes = 1;
                while i < chars.len() && chars[i] == '\\' {
                    i += 1;
                    slashes += 1;
                }
                if i == chars.len() {
                    out.extend(std::iter::repeat_n('\\', slashes * 2));
                } else if chars[i] == '"' {
                    out.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                    out.push('"');
                    i += 1;
                } else {
                    out.extend(std::iter::repeat_n('\\', slashes));
                }
                continue;
            }
            if c == '"' {
                out.push_str("\\\"");
                continue;
            }
            out.push(c);
        }
        out.push('"');
    }
    out
}

/// Runs a program with each argument quoted for it.
pub fn run(
    file: impl Into<PathBuf>,
    args: &[&str],
    cancel: &CancelToken,
    timeout: Option<Duration>,
) -> Result<ProcessResult> {
    run_with(file, args, cancel, timeout, OutputEncoding::Oem)
}

pub fn run_with(
    file: impl Into<PathBuf>,
    args: &[&str],
    cancel: &CancelToken,
    timeout: Option<Duration>,
    encoding: OutputEncoding,
) -> Result<ProcessResult> {
    let file = file.into();
    let mut command = Command::new(&file);
    command.args(args);
    let shown =
        args.iter().map(|a| if a.contains(' ') { format!("\"{a}\"") } else { a.to_string() }).collect::<Vec<_>>();
    execute(command, &file, &shown.join(" "), cancel, timeout, encoding)
}

/// Runs a program with a pre-built command line, for tools like netsh that parse their own quoting.
pub fn run_raw(
    file: impl Into<PathBuf>,
    arguments: &str,
    cancel: &CancelToken,
    timeout: Option<Duration>,
    encoding: OutputEncoding,
) -> Result<ProcessResult> {
    let file = file.into();
    let mut command = Command::new(&file);
    command.raw_arg(arguments);
    execute(command, &file, arguments, cancel, timeout, encoding)
}

fn execute(
    mut command: Command,
    file: &Path,
    shown: &str,
    cancel: &CancelToken,
    timeout: Option<Duration>,
    encoding: OutputEncoding,
) -> Result<ProcessResult> {
    log::debug(format!("Running: {} {shown}", file.display()));
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).creation_flags(CREATE_NO_WINDOW);
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Ok(ProcessResult {
                exit_code: -1,
                stdout: String::new(),
                stderr: format!("Could not start {}: {}", file.display(), crate::error::io_message(&e)),
            });
        }
    };
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let out_thread = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out.read_to_end(&mut v);
        v
    });
    let err_thread = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = err.read_to_end(&mut v);
        v
    });

    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        let timed_out = timeout.is_some_and(|t| started.elapsed() >= t);
        if cancel.is_cancelled() || timed_out {
            kill_tree(child.id());
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(if started.elapsed() < Duration::from_secs(1) { 5 } else { 50 }));
    };
    let stdout = decode(&out_thread.join().unwrap_or_default(), encoding);
    let stderr = decode(&err_thread.join().unwrap_or_default(), encoding);
    let Some(status) = status else {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        return Ok(ProcessResult {
            exit_code: -2,
            stdout,
            stderr: format!("{} timed out after {:?}.", file.display(), timeout.unwrap_or_default()),
        });
    };
    let result = ProcessResult { exit_code: status.code().unwrap_or(-1), stdout, stderr };
    if !result.succeeded() {
        let name = file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        log::debug(format!("{name} exited {}: {}", result.exit_code, truncate(&result.combined_output(), 2000)));
    }
    Ok(result)
}

fn kill_tree(pid: u32) {
    let _ = Command::new(system32("taskkill.exe"))
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

pub fn decode(bytes: &[u8], encoding: OutputEncoding) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if encoding == OutputEncoding::Utf8 || std::str::from_utf8(bytes).is_ok() {
        let s = String::from_utf8_lossy(bytes);
        return s.strip_prefix('\u{feff}').unwrap_or(&s).to_string();
    }
    unsafe {
        let n = MultiByteToWideChar(CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, None);
        if n <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut wide = vec![0u16; n as usize];
        MultiByteToWideChar(CP_OEMCP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0), bytes, Some(&mut wide));
        String::from_utf16_lossy(&wide)
    }
}

pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max).collect::<String>())
    }
}

/// Runs short Windows PowerShell 5.1 scripts for things with no good API (printers, shadow copies, restore
/// points). Always present on Windows 10/11.
pub mod powershell {
    use super::*;

    const PREAMBLE: &str = "$ErrorActionPreference='Stop';$ProgressPreference='SilentlyContinue';\
                            [Console]::OutputEncoding=[Text.Encoding]::UTF8;";

    fn exe() -> PathBuf {
        system32(r"WindowsPowerShell\v1.0\powershell.exe")
    }

    pub fn run(script: &str, cancel: &CancelToken, timeout: Option<Duration>) -> Result<ProcessResult> {
        let utf16: Vec<u8> = format!("{PREAMBLE}{script}").encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        super::run_with(
            exe(),
            &["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &encoded],
            cancel,
            Some(timeout.unwrap_or(Duration::from_secs(300))),
            OutputEncoding::Utf8,
        )
    }

    /// Runs a script whose pipeline output is converted to a JSON array. The script should emit objects
    /// (e.g. Select-Object with the needed properties); read them with [`get`] / [`get_str`].
    pub fn query(script: &str, cancel: &CancelToken, timeout: Option<Duration>) -> Result<Vec<serde_json::Value>> {
        let result =
            run(&format!("$r=@({script});ConvertTo-Json -InputObject $r -Depth 4 -Compress"), cancel, timeout)?;
        if !result.succeeded() {
            let first = result.stderr.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_string);
            return Err(Error::msg(
                first.unwrap_or_else(|| format!("PowerShell exited with code {}.", result.exit_code)),
            ));
        }
        let json = result.stdout.trim();
        if json.is_empty() {
            return Ok(Vec::new());
        }
        match serde_json::from_str::<serde_json::Value>(json)? {
            serde_json::Value::Array(items) => Ok(items),
            serde_json::Value::Null => Ok(Vec::new()),
            other => Ok(vec![other]),
        }
    }

    /// A property of a PowerShell object, matched without regard to case.
    pub fn get<'a>(value: &'a serde_json::Value, name: &str) -> Option<&'a serde_json::Value> {
        value.as_object()?.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v).filter(|v| !v.is_null())
    }

    pub fn get_str(value: &serde_json::Value, name: &str) -> Option<String> {
        match get(value, name)? {
            serde_json::Value::String(s) => Some(s.clone()),
            other => Some(other.to_string()),
        }
    }

    pub fn get_bool(value: &serde_json::Value, name: &str) -> bool {
        get(value, name).and_then(serde_json::Value::as_bool).unwrap_or(false)
    }

    pub fn get_i64(value: &serde_json::Value, name: &str) -> Option<i64> {
        get(value, name).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
    }

    /// Quotes a value as a PowerShell single-quoted string literal. PowerShell also ends such a literal at the
    /// curly single quotes (U+2018 to U+201B), so every one of them is doubled, as its own escaping does.
    pub fn quote(value: &str) -> String {
        let mut out = String::with_capacity(value.len() + 2);
        out.push('\'');
        for c in value.chars() {
            if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
                out.push(c);
            }
            out.push(c);
        }
        out.push('\'');
        out
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Ported from Ferry 1.0's CommandArgumentTests.
    #[test]
    fn quoted_values_reject_breakout_characters() {
        for (value, safe) in [
            (Some("Cafe WiFi"), true),
            (Some("it's fine"), true),
            (Some("My-Network"), true),
            (Some("カフェ"), true),
            (Some(""), true),
            (None, true),
            (Some(" -still a name"), true),
            (Some("a\"b"), false),
            (Some("a\nb"), false),
            (Some("a\rb"), false),
            (Some("a\r\nb"), false),
            (Some("-flag"), false),
            (Some("-"), false),
        ] {
            assert_eq!(is_safe_quoted_value(value), safe, "{value:?}");
        }
    }

    /// Splits a command line the way the Microsoft C runtime does, to check formatted arguments round-trip.
    pub(crate) fn parse_windows_arguments(line: &str) -> Vec<String> {
        let chars: Vec<char> = line.chars().collect();
        let mut args = Vec::new();
        let mut i = 0;
        loop {
            while i < chars.len() && (chars[i] == ' ' || chars[i] == '\t') {
                i += 1;
            }
            if i >= chars.len() {
                return args;
            }
            let mut current = String::new();
            let mut quoted = false;
            while i < chars.len() && (quoted || (chars[i] != ' ' && chars[i] != '\t')) {
                if chars[i] == '\\' {
                    let mut slashes = 0;
                    while i < chars.len() && chars[i] == '\\' {
                        slashes += 1;
                        i += 1;
                    }
                    if i < chars.len() && chars[i] == '"' {
                        current.extend(std::iter::repeat_n('\\', slashes / 2));
                        if slashes % 2 == 1 {
                            current.push('"');
                            i += 1;
                        }
                    } else {
                        current.extend(std::iter::repeat_n('\\', slashes));
                    }
                    continue;
                }
                if chars[i] == '"' {
                    if quoted && i + 1 < chars.len() && chars[i + 1] == '"' {
                        current.push('"');
                        i += 2;
                        continue;
                    }
                    quoted = !quoted;
                    i += 1;
                    continue;
                }
                current.push(chars[i]);
                i += 1;
            }
            args.push(current);
        }
    }

    #[test]
    fn formatted_arguments_parse_back_to_the_same_list() {
        let cases: Vec<Vec<&str>> = vec![
            vec!["create", "FerrySvc", "binPath=", r"C:\Program Files\Ferry\svc.exe", "start=", "auto"],
            vec!["create", "My-Service", "DisplayName=", "Widget \"Pro\""],
            vec!["delete", "-dash"],
            vec!["", "a b", r"ends\", r"ends with space\ ", r#"quote\"inside"#, r"C:\dir\\"],
            vec!["tab\there", "new\nline"],
            vec!["x", r"C:\Program Files\App\", "tail"],
            vec![r#"a\\"b"#, "", "\t", r"\\server\share\"],
            // A service name trying to smuggle its own sc arguments stays one argument.
            vec!["ok\" binPath= C:\\Windows\\System32\\cmd.exe", "Display\" start= auto"],
        ];
        for args in cases {
            let line = format_arguments(&args);
            assert_eq!(parse_windows_arguments(&line), args, "{line}");
        }
        assert_eq!(
            format_arguments(&["create", "x", "binPath=", "C:\\a b\\s.exe"]),
            "create x binPath= \"C:\\a b\\s.exe\""
        );
        assert_eq!(format_arguments(&["delete", "Ferry Svc"]), "delete \"Ferry Svc\"");
        assert_eq!(format_arguments(&["delete", "Spooler"]), "delete Spooler");
        assert_eq!(format_arguments(&["delete", "foo\"bar"]), r#"delete "foo\"bar""#);
        assert_eq!(format_arguments(&["delete", ""]), r#"delete """#);
        assert_eq!(format_arguments(&[r"C:\Program Files\"]), r#""C:\Program Files\\""#);
        assert_eq!(format_arguments(&[r#"a\"b c"#]), r#""a\\\"b c""#);
    }

    const TRICKY: [&str; 5] =
        ["it's", "a\u{2019}b", "\u{2018}\u{2019}\u{201A}\u{201B}'", "x\u{2019}; exit 7; \u{2019}", ""];

    #[test]
    fn powershell_quoting_doubles_every_kind_of_single_quote() {
        assert_eq!(powershell::quote("it's"), "'it''s'");
        assert_eq!(powershell::quote("a\u{2019}b"), "'a\u{2019}\u{2019}b'");
        assert_eq!(powershell::quote("plain"), "'plain'");
    }

    /// PowerShell itself reads each quoted value back unchanged (printed as UTF-16 code units, so the console's
    /// code page doesn't matter).
    #[test]
    fn powershell_reads_quoted_values_back_unchanged() {
        use base64::Engine;

        let script = TRICKY
            .iter()
            .map(|v| format!("(({}).ToCharArray() | ForEach-Object {{ [int]$_ }}) -join ','", powershell::quote(v)))
            .collect::<Vec<_>>()
            .join("; ");
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        let exe = system32(r"WindowsPowerShell\v1.0\powershell.exe");
        let output = std::process::Command::new(exe)
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let lines: Vec<String> = String::from_utf8_lossy(&output.stdout).lines().map(str::to_string).collect();
        let expected: Vec<String> =
            TRICKY.iter().map(|v| v.encode_utf16().map(|u| u.to_string()).collect::<Vec<_>>().join(",")).collect();
        assert_eq!(lines, expected);
    }
}
