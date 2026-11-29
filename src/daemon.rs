//! Standalone daemon entry point and process lifecycle.
//!
//! The service starts in this order: parse arguments, block termination
//! signals, resolve store paths, connect to the session bus, load and register
//! the service, then request the well-known name. [`SessionDaemon::start`]
//! loads the store and starts its workers before requesting the name, so a
//! client that can resolve `org.theos.Session1` always sees ready state.
//!
//! `SIGTERM` and `SIGINT` are consumed with `sigwait` on the main thread. On
//! either signal the daemon shuts down, which stops the watchers and performs a
//! final persistence flush before the process exits.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use zbus::Connection;

use crate::dbus::{SERVICE_NAME, SessionDaemon};
use crate::persistence::StorePaths;

/// Usage shown by `theos-sessiond --help`.
pub const USAGE: &str = "\
Usage:
  theos-sessiond [OPTIONS]

Options:
  --system-schema-dir <DIR>    Read shipped schemas from DIR
                               (default: /usr/share/theos/schemas.d)
  -h, --help                   Show this help
  -V, --version                Show version information

Environment:
  DBUS_SESSION_BUS_ADDRESS     Session bus used for org.theos.Session1
  XDG_CONFIG_HOME              Contains theos/config.yaml
  XDG_STATE_HOME               Contains theos/overrides.json and schemas.d
  HOME                         Fallback root for XDG directories

Shutdown:
  SIGTERM or SIGINT performs an orderly stop with a final persistence flush.

Exit codes:
  0  clean shutdown
  1  startup or service failure
  2  usage error
  3  D-Bus name already owned
";

/// Exit code for a command-line syntax error.
pub const EXIT_USAGE: u8 = 2;
/// Exit code for startup and service failures.
pub const EXIT_STARTUP: u8 = 1;
/// Exit code when another process already owns the service name.
pub const EXIT_NAME_TAKEN: u8 = 3;

/// Parsed daemon command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// Action selected on the command line.
    pub command: Command,
}

/// Actions supported by the daemon executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Print usage and exit successfully without touching the bus.
    Help,
    /// Print the package version and exit successfully without touching the bus.
    Version,
    /// Start and serve the session service.
    Serve {
        /// Optional replacement for the shipped schema directory.
        system_schema_dir: Option<PathBuf>,
    },
}

/// A command-line syntax error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    /// An option beginning with `-` was not recognized.
    UnknownOption(String),
    /// A non-option argument was supplied.
    UnexpectedArgument(String),
    /// An option that requires a path was given no value.
    MissingValue(&'static str),
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownOption(option) => write!(formatter, "unknown option `{option}`"),
            Self::UnexpectedArgument(argument) => {
                write!(formatter, "unexpected argument `{argument}`")
            }
            Self::MissingValue(option) => write!(formatter, "option `{option}` requires a value"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Parses arguments without the program name.
///
/// Help and version take precedence over service startup so both remain
/// usable without a bus, store directories, or signal permissions.
pub fn parse<I>(args: I) -> Result<Args, ParseError>
where
    I: IntoIterator,
    I::Item: AsRef<OsStr>,
{
    let mut help = false;
    let mut version = false;
    let mut system_schema_dir = None;
    let mut items = args.into_iter();

    while let Some(item) = items.next() {
        let text = item.as_ref().to_string_lossy().into_owned();
        match text.as_str() {
            "-h" | "--help" => help = true,
            "-V" | "--version" => version = true,
            "--system-schema-dir" => {
                let value = items
                    .next()
                    .ok_or(ParseError::MissingValue("--system-schema-dir"))?;
                system_schema_dir = Some(PathBuf::from(value.as_ref()));
            }
            other if other.starts_with('-') => return Err(ParseError::UnknownOption(text)),
            other => return Err(ParseError::UnexpectedArgument(other.to_string())),
        }
    }

    let command = if help {
        Command::Help
    } else if version {
        Command::Version
    } else {
        Command::Serve { system_schema_dir }
    };
    Ok(Args { command })
}

/// Returns the help text for the daemon executable.
pub fn help_text() -> &'static str {
    USAGE
}

/// Entry point used by the `theos-sessiond` binary.
pub fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args = match parse(args) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("theos-sessiond: {error}");
            eprintln!("{}", help_text());
            return ExitCode::from(EXIT_USAGE);
        }
    };

    match args.command {
        Command::Help => {
            println!("{}", help_text());
            ExitCode::SUCCESS
        }
        Command::Version => {
            println!("theos-sessiond {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Command::Serve { system_schema_dir } => serve(system_schema_dir),
    }
}

fn serve(system_schema_dir: Option<PathBuf>) -> ExitCode {
    let mut paths = match StorePaths::from_environment() {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("theos-sessiond: cannot resolve store paths: {error}");
            return ExitCode::from(EXIT_STARTUP);
        }
    };
    if let Some(directory) = system_schema_dir {
        paths = paths.with_system_schema_dir(directory);
    }

    // Block before starting zbus threads so every thread inherits the mask.
    // Without this, SIGTERM could be delivered to a worker and terminate the
    // process before the final persistence flush.
    let signals = match ShutdownSignals::install() {
        Ok(signals) => signals,
        Err(error) => {
            eprintln!("theos-sessiond: cannot block shutdown signals: {error}");
            return ExitCode::from(EXIT_STARTUP);
        }
    };

    let connection = match zbus::block_on(Connection::session()) {
        Ok(connection) => connection,
        Err(error) => {
            eprintln!("theos-sessiond: cannot connect to the session bus: {error}");
            return ExitCode::from(EXIT_STARTUP);
        }
    };

    let daemon = match SessionDaemon::start(connection, paths) {
        Ok(daemon) => daemon,
        Err(zbus::Error::NameTaken) => {
            eprintln!("theos-sessiond: D-Bus name {SERVICE_NAME} is already owned");
            return ExitCode::from(EXIT_NAME_TAKEN);
        }
        Err(error) => {
            eprintln!("theos-sessiond: cannot start service: {error}");
            return ExitCode::from(EXIT_STARTUP);
        }
    };

    let signal = match signals.wait() {
        Ok(signal) => signal,
        Err(error) => {
            eprintln!("theos-sessiond: cannot wait for shutdown signal: {error}");
            daemon.shutdown();
            return ExitCode::from(EXIT_STARTUP);
        }
    };
    eprintln!("theos-sessiond: received {signal}, shutting down");
    daemon.shutdown();
    ExitCode::SUCCESS
}

/// Termination signals handled by the daemon process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownSignal {
    /// `SIGINT`, normally sent by Ctrl-C.
    Interrupt,
    /// `SIGTERM`, normally sent by systemd or `kill`.
    Terminate,
}

impl std::fmt::Display for ShutdownSignal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Interrupt => write!(formatter, "SIGINT"),
            Self::Terminate => write!(formatter, "SIGTERM"),
        }
    }
}

/// Blocked signal set used by the main thread to wait for shutdown.
struct ShutdownSignals {
    set: libc::sigset_t,
    previous: libc::sigset_t,
}

impl ShutdownSignals {
    fn install() -> Result<Self, String> {
        // SAFETY: `sigemptyset` and `sigaddset` only initialize `set`; no
        // signal is delivered or handled here. The return value is checked.
        unsafe {
            let mut set = std::mem::zeroed::<libc::sigset_t>();
            let mut previous = std::mem::zeroed::<libc::sigset_t>();
            libc_result(libc::sigemptyset(&mut set))?;
            libc_result(libc::sigaddset(&mut set, libc::SIGINT))?;
            libc_result(libc::sigaddset(&mut set, libc::SIGTERM))?;
            // `pthread_sigmask` is required rather than `sigprocmask` because
            // zbus will create threads. Blocking in the main thread before
            // those threads exist makes them inherit the same mask.
            pthread_result(libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut previous))?;
            Ok(Self { set, previous })
        }
    }

    fn wait(&self) -> Result<ShutdownSignal, String> {
        loop {
            let mut signal = 0;
            // SAFETY: `set` was initialized by `install`, and SIGINT and
            // SIGTERM remain blocked until `Drop`. `sigwait` accepts a valid,
            // non-null signal number pointer and never invokes a handler.
            let result = unsafe { libc::sigwait(&self.set, &mut signal) };
            if result == 0 {
                return match signal {
                    libc::SIGINT => Ok(ShutdownSignal::Interrupt),
                    libc::SIGTERM => Ok(ShutdownSignal::Terminate),
                    other => Err(format!("unexpected shutdown signal {other}")),
                };
            }
            let error = io::Error::from_raw_os_error(result);
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error.to_string());
        }
    }
}

impl Drop for ShutdownSignals {
    fn drop(&mut self) {
        // SAFETY: `previous` came from the matching `pthread_sigmask` call and
        // remains valid. Restoring it cannot unblock a signal before shutdown
        // because `Drop` runs after the daemon has stopped.
        unsafe {
            let _ = libc::pthread_sigmask(libc::SIG_SETMASK, &self.previous, std::ptr::null_mut());
        }
    }
}

fn libc_result(code: libc::c_int) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error().to_string())
    }
}

fn pthread_result(code: libc::c_int) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(args: &[&str]) -> Result<Args, ParseError> {
        parse(args.iter().copied())
    }

    #[test]
    fn help_and_version_do_not_start_the_service() {
        assert_eq!(
            parse_str(&["--help"]).expect("help parses").command,
            Command::Help
        );
        assert_eq!(
            parse_str(&["-h"]).expect("short help parses").command,
            Command::Help
        );
        assert_eq!(
            parse_str(&["--version"]).expect("version parses").command,
            Command::Version
        );
        assert_eq!(
            parse_str(&["-V"]).expect("short version parses").command,
            Command::Version
        );
    }

    #[test]
    fn service_arguments_accept_an_explicit_schema_directory() {
        let parsed =
            parse_str(&["--system-schema-dir", "/tmp/schemas"]).expect("schema directory parses");
        assert_eq!(
            parsed.command,
            Command::Serve {
                system_schema_dir: Some(PathBuf::from("/tmp/schemas")),
            }
        );
        assert_eq!(
            parse_str(&[]).expect("no arguments parses").command,
            Command::Serve {
                system_schema_dir: None,
            }
        );
    }

    #[test]
    fn invalid_arguments_are_rejected() {
        assert_eq!(
            parse_str(&["--unknown"]),
            Err(ParseError::UnknownOption("--unknown".to_string()))
        );
        assert_eq!(
            parse_str(&["extra"]),
            Err(ParseError::UnexpectedArgument("extra".to_string()))
        );
        assert_eq!(
            parse_str(&["--system-schema-dir"]),
            Err(ParseError::MissingValue("--system-schema-dir"))
        );
    }

    #[test]
    fn help_text_documents_lifecycle_and_exit_codes() {
        for text in [
            "SIGTERM",
            "SIGINT",
            "DBUS_SESSION_BUS_ADDRESS",
            "usage error",
        ] {
            assert!(help_text().contains(text));
        }
    }
}
