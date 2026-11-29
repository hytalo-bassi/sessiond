//! `theos-sessiond` — standalone daemon entry point for Theos Session Manager.
//!
//! Argument parsing, signal handling, and lifecycle policy live in the library
//! so they can be tested without spawning a process. This binary is only a thin
//! entry point.

fn main() -> std::process::ExitCode {
    theos_sessiond::daemon::main()
}
