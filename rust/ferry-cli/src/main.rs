//! ferry-cli: scripted and silent migrations, with the same commands, options and exit codes as Ferry 1.0.

mod args;
mod commands;
mod console;

use std::process::ExitCode;

use args::{CliArgs, UsageError};
use console::ui;
use ferry_core::infrastructure::{log, system_info};
use ferry_core::model::MessageLevel;
use ferry_core::{CancelToken, Error};

pub const EXIT_OK: u8 = 0;
pub const EXIT_ITEMS_FAILED: u8 = 2;
pub const EXIT_STOPPED: u8 = 3;
pub const EXIT_CANCELLED: u8 = 4;
pub const EXIT_PASSWORD: u8 = 5;
pub const EXIT_USAGE: u8 = 64;

const COMMON_OPTIONS: &[&str] = &["quiet", "verbose", "help", "h", "?"];
const PLAN_OPTIONS: &[&str] = &[
    "plan",
    "user",
    "folder",
    "exclude",
    "include",
    "skip",
    "apps",
    "no-winget",
    "conflicts",
    "close-apps",
    "no-restore-point",
    "map",
    "map-folder",
];
const PASSWORD_OPTIONS: &[&str] = &["password", "password-env", "password-file"];

/// The options each command reads. Anything else is refused: an ignored typo in a silent deployment
/// ("--skp Downloads") would quietly move something the admin meant to leave behind.
fn known_options(command: &str) -> Option<Vec<&'static str>> {
    let only = |extra: &[&'static str]| extra.to_vec();
    let with = |groups: &[&[&'static str]], extra: &[&'static str]| {
        groups.iter().flat_map(|g| g.iter().copied()).chain(extra.iter().copied()).collect()
    };
    Some(match command {
        "scan" => with(&[PLAN_OPTIONS], &["all", "details", "json"]),
        "capture" => with(&[PLAN_OPTIONS, PASSWORD_OPTIONS], &["out", "split", "no-shadow"]),
        "restore" => with(&[PLAN_OPTIONS, PASSWORD_OPTIONS], &["in", "dry-run", "sandbox"]),
        "send" => with(&[PLAN_OPTIONS], &["to", "code"]),
        "receive" => with(&[PLAN_OPTIONS], &["code", "timeout", "listen", "port", "dry-run", "sandbox"]),
        "undo" => only(&["list", "discard", "yes"]),
        "info" => with(&[PASSWORD_OPTIONS], &["in", "details"]),
        "plan" => only(&["out", "from-scan", "no-winget"]),
        _ => return None,
    })
}

/// Why a command stopped early.
pub enum Failure {
    Usage(UsageError),
    Core(Error),
}

impl From<UsageError> for Failure {
    fn from(e: UsageError) -> Self {
        Failure::Usage(e)
    }
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Failure::Core(e)
    }
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Failure::Core(Error::Io(e))
    }
}

pub type CommandResult = Result<u8, Failure>;

pub fn usage(text: impl Into<String>) -> Failure {
    Failure::Usage(UsageError(text.into()))
}

fn main() -> ExitCode {
    ExitCode::from(run(CliArgs::parse(std::env::args().skip(1))))
}

fn run(args: CliArgs) -> u8 {
    let help = args.has("help") || args.has("h") || args.has("?");
    if matches!(args.command.as_deref(), None | Some("help")) || help {
        let topic = args.positionals.first().map(String::as_str).or(match args.command.as_deref() {
            None | Some("help") => None,
            Some(other) => Some(other),
        });
        commands::print_help(topic);
        return if args.command.is_none() { EXIT_USAGE } else { EXIT_OK };
    }
    let command = match args.command.as_deref().unwrap_or_default() {
        "save" => "capture",
        "apply" => "restore",
        other => other,
    }
    .to_string();
    if command == "version" {
        println!("Ferry {}", system_info::app_version());
        return EXIT_OK;
    }
    if let Some(known) = known_options(&command) {
        let known: Vec<&str> = known.into_iter().chain(COMMON_OPTIONS.iter().copied()).collect();
        if let Some(unknown) = args.unknown(&known).next() {
            ui().error(format!(
                "\"{command}\" has no option --{unknown}. Run \"ferry-cli help {command}\" to see its options."
            ));
            return EXIT_USAGE;
        }
    }

    let cancel = CancelToken::new();
    console::init(args.has("quiet"), cancel.clone());
    log::initialize("cli");
    let verbose = args.has("verbose");
    log::set_verbose(verbose);
    // Problems end up in the report and summary; the console only echoes the log with --verbose.
    log::add_listener(move |level, text| {
        if !verbose {
            return;
        }
        match level {
            MessageLevel::Error => ui().error(text),
            MessageLevel::Warning => ui().warn(text),
            MessageLevel::Info => ui().line(text),
        }
    });

    let result = match command.as_str() {
        "scan" => commands::scan(&args, &cancel),
        "capture" => commands::capture(&args, &cancel),
        "restore" => commands::restore(&args, &cancel),
        "send" => commands::send(&args, &cancel),
        "receive" => commands::receive(&args, &cancel),
        "undo" => commands::undo(&args, &cancel),
        "info" => commands::info(&args),
        "plan" => commands::plan(&args, &cancel),
        _ => Err(usage(format!(
            "Unknown command \"{}\". Run \"ferry-cli help\" for the list.",
            args.command.as_deref().unwrap_or_default()
        ))),
    };
    match result {
        Ok(code) => code,
        Err(Failure::Usage(e)) => {
            ui().error(e.0);
            EXIT_USAGE
        }
        Err(Failure::Core(e @ (Error::WrongPassword | Error::PasswordRequired))) => {
            ui().error(e.to_string());
            EXIT_PASSWORD
        }
        Err(Failure::Core(Error::Cancelled)) => {
            ui().warn("Cancelled.");
            EXIT_CANCELLED
        }
        Err(Failure::Core(e)) => {
            ui().error(e.to_string());
            log::error_with("Command failed", &e);
            EXIT_STOPPED
        }
    }
}
