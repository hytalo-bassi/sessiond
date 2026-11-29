//! `theosctl` — command-line client for the Theos Session Manager D-Bus service.
//!
//! Argument parsing, value formatting and exit-code policy live in the library
//! so they can be tested without spawning a process. This binary is only a thin
//! entry point.

fn main() -> std::process::ExitCode {
    theos_sessiond::cli::main()
}
