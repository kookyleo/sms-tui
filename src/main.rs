//! Operator Messages TUI client backed by a local SQLite store and ModemManager (`mmcli`).

mod app;
mod modem;
mod store;
mod tui;
mod ui;
mod worker;

use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, PartialEq, Eq)]
enum CliCommand {
    Tui { drain: bool },
    Sync { drain: bool },
    List { drain: bool },
    Check { drain: bool },
    Send {
        number: String,
        text: Option<String>,
        drain: bool,
    },
    Help,
    Version,
}

fn print_usage() {
    println!(
        "\
sms {VERSION} - Operator Messages TUI client for ModemManager

USAGE:
    sms [--no-drain]             Launch interactive TUI (sync + safe modem drain)
    sms sync [--no-drain]        Headless sync from ModemManager into SQLite (+ drain)
    sms --list [--no-drain]      Sync and print flat SMS list from SQLite, newest first
    sms --check [--no-drain]     Sync and notify desktop about new received SMS
    sms --send [--no-drain] <num> [text]
                                 Send an SMS (reads body from stdin if omitted)
    sms -h, --help               Print this help message
    sms -V, --version            Print version information

OPTIONS:
    --no-drain                   Sync into local SQLite without deleting messages from modem"
    );
}

fn parse_cli_args(args: &[String]) -> Result<CliCommand, String> {
    let mut drain = true;
    let mut positional: Vec<&str> = Vec::new();
    for arg in args {
        if arg == "--no-drain" {
            drain = false;
        } else {
            positional.push(arg.as_str());
        }
    }

    match positional.first().copied() {
        None => Ok(CliCommand::Tui { drain }),
        Some("-h" | "--help") => Ok(CliCommand::Help),
        Some("-V" | "--version") => Ok(CliCommand::Version),
        Some("sync") => {
            if positional.len() > 1 {
                return Err(format!("unexpected argument for sync: {}", positional[1]));
            }
            Ok(CliCommand::Sync { drain })
        }
        Some("--check") => {
            if positional.len() > 1 {
                return Err(format!("unexpected argument for --check: {}", positional[1]));
            }
            Ok(CliCommand::Check { drain })
        }
        Some("--list") => {
            if positional.len() > 1 {
                return Err(format!("unexpected argument for --list: {}", positional[1]));
            }
            Ok(CliCommand::List { drain })
        }
        Some("--send") => {
            let Some(&number) = positional.get(1) else {
                return Err("usage: sms --send [--no-drain] <number> [text]".into());
            };
            if positional.len() > 3 {
                return Err(format!("unexpected argument for --send: {}", positional[3]));
            }
            Ok(CliCommand::Send {
                number: number.to_owned(),
                text: positional.get(2).map(|s| (*s).to_owned()),
                drain,
            })
        }
        Some(other) => Err(format!(
            "unknown argument: {other}\nRun 'sms --help' for usage."
        )),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match parse_cli_args(&args) {
        Ok(cmd) => cmd,
        Err(err) => {
            eprintln!("sms: {err}");
            return ExitCode::from(2);
        }
    };

    match cmd {
        CliCommand::Tui { drain } => match tui::run(drain) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("sms: {err}");
                ExitCode::FAILURE
            }
        },
        CliCommand::Help => {
            print_usage();
            ExitCode::SUCCESS
        }
        CliCommand::Version => {
            println!("sms {VERSION}");
            ExitCode::SUCCESS
        }
        CliCommand::Sync { drain } => match modem::cmd_sync(drain) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("sms: {err}");
                ExitCode::FAILURE
            }
        },
        CliCommand::Check { drain } => match modem::cmd_check(drain) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("sms: {err}");
                ExitCode::FAILURE
            }
        },
        CliCommand::List { drain } => match modem::cmd_list(drain) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("sms: {err}");
                ExitCode::FAILURE
            }
        },
        CliCommand::Send {
            number,
            text,
            drain,
        } => match modem::cmd_send(&number, text.as_deref(), drain) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("sms: {err}");
                ExitCode::FAILURE
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| (*i).to_owned()).collect()
    }

    #[test]
    fn parses_cli_commands_and_no_drain_flag() {
        assert_eq!(parse_cli_args(&s(&[])).unwrap(), CliCommand::Tui { drain: true });
        assert_eq!(
            parse_cli_args(&s(&["--no-drain"])).unwrap(),
            CliCommand::Tui { drain: false }
        );
        assert_eq!(parse_cli_args(&s(&["sync"])).unwrap(), CliCommand::Sync { drain: true });
        assert_eq!(
            parse_cli_args(&s(&["sync", "--no-drain"])).unwrap(),
            CliCommand::Sync { drain: false }
        );
        assert_eq!(
            parse_cli_args(&s(&["--no-drain", "sync"])).unwrap(),
            CliCommand::Sync { drain: false }
        );
        assert_eq!(
            parse_cli_args(&s(&["--list"])).unwrap(),
            CliCommand::List { drain: true }
        );
        assert_eq!(
            parse_cli_args(&s(&["--list", "--no-drain"])).unwrap(),
            CliCommand::List { drain: false }
        );
        assert_eq!(
            parse_cli_args(&s(&["--check", "--no-drain"])).unwrap(),
            CliCommand::Check { drain: false }
        );
        assert_eq!(
            parse_cli_args(&s(&["--send", "+8610086", "hi"])).unwrap(),
            CliCommand::Send {
                number: "+8610086".into(),
                text: Some("hi".into()),
                drain: true,
            }
        );
        assert_eq!(
            parse_cli_args(&s(&["--send", "--no-drain", "+8610086"])).unwrap(),
            CliCommand::Send {
                number: "+8610086".into(),
                text: None,
                drain: false,
            }
        );
        assert_eq!(parse_cli_args(&s(&["--help"])).unwrap(), CliCommand::Help);
        assert_eq!(parse_cli_args(&s(&["-V"])).unwrap(), CliCommand::Version);
        assert!(parse_cli_args(&s(&["--bogus"])).is_err());
        assert!(parse_cli_args(&s(&["sync", "extra"])).is_err());
        assert!(parse_cli_args(&s(&["--send"])).is_err());
    }
}
