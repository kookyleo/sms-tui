//! Operator Messages TUI client backed by ModemManager (`mmcli`).

mod app;
mod modem;
mod tui;
mod ui;
mod worker;

use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_usage() {
    println!(
        "\
sms {VERSION} - Operator Messages TUI client for ModemManager

USAGE:
    sms                       Launch interactive TUI
    sms --list                Print flat SMS list, newest first
    sms --check               Notify desktop about new received SMS
    sms --send <num> [text]   Send an SMS (reads body from stdin if omitted)
    sms -h, --help            Print this help message
    sms -V, --version         Print version information"
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => match tui::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("sms: {err}");
                ExitCode::FAILURE
            }
        },
        Some("-h" | "--help") => {
            print_usage();
            ExitCode::SUCCESS
        }
        Some("-V" | "--version") => {
            println!("sms {VERSION}");
            ExitCode::SUCCESS
        }
        Some("--check") => match modem::cmd_check() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("sms: {err}");
                ExitCode::FAILURE
            }
        },
        Some("--list") => match modem::cmd_list() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("sms: {err}");
                ExitCode::FAILURE
            }
        },
        Some("--send") => {
            let Some(number) = args.get(1) else {
                eprintln!("usage: sms --send <number> [text]");
                return ExitCode::from(2);
            };
            match modem::cmd_send(number, args.get(2).map(String::as_str)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("sms: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(other) => {
            eprintln!("sms: unknown argument: {other}\nRun 'sms --help' for usage.");
            ExitCode::from(2)
        }
    }
}
