//! Tiny launcher for the RDP server.
//!
//! The compositor grants computer control to the *parent* executable of the
//! process that requests it (see `remembered_apps.cpp::applicationOf` in the
//! compositor: it reads `/proc/<parent>/exe`). So the session starts this
//! stable binary, which forks/execs the real server and waits for it. All
//! command-line arguments are forwarded verbatim.
//!
//! This used to be a small C program; it is pure Rust so the whole project
//! builds with one toolchain. The behavior is intentionally minimal: no
//! signal handling, no re-exec — just spawn, wait, and propagate the exit
//! status, exactly like the C launcher did.

use std::env;
use std::process::Command;

const SERVER: &str = "/usr/bin/cutefish-rdp-server";

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();

    let status = Command::new(SERVER).args(&args).status();

    match status {
        Ok(status) => {
            // Mirror the C launcher: propagate the child's exit code, and
            // map a signal death to 128+signal.
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                std::process::exit(
                    status
                        .code()
                        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
                );
            }
            #[cfg(not(unix))]
            std::process::exit(status.code().unwrap_or(1));
        }
        Err(err) => {
            eprintln!("cannot exec {SERVER}: {err}");
            std::process::exit(127);
        }
    }
}
