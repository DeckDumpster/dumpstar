//! `RUSTC_WRAPPER` under `DUMPSTAR_RUST_CACHE=required` (sp-enowon.1.1): refuse
//! to compile once the sccache server that `dumpstar_rust_cache_enable` started
//! has exited, else become the pinned sccache. sccache itself would compile
//! uncached, or start a server nothing watches.
//!
//! `deploy/rust-cache.sh` builds this file with plain `rustc`, before cargo runs:
//! std only, one file. Its name is `sccache` because cc-rs sends C compiles
//! through the wrapper only under that file stem.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

fn var(name: &str) -> Result<OsString, String> {
    env::var_os(name).ok_or_else(|| format!("==> rust cache: sccache guard: {name} is not set"))
}

/// Whether the text of `/proc/<pid>/stat` (`None`: no such file) is a running
/// process. The state follows the last `)`: the command name may hold one.
fn server_alive(stat: Option<&str>) -> bool {
    stat.and_then(|stat| stat.rsplit_once(')'))
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|state| state != "Z" && state != "X")
}

/// Returns only when the compile is refused or the pinned sccache cannot start.
fn run() -> Result<(), String> {
    let pid = var("DUMPSTAR_SCCACHE_SERVER_PID")?;
    let real = var("DUMPSTAR_SCCACHE_REAL")?;
    let log = var("DUMPSTAR_SCCACHE_SERVER_LOG")?;
    let pid = pid.to_string_lossy();
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok();
    if !server_alive(stat.as_deref()) {
        let said = match fs::read(&log) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) => format!("(cannot read the server log {}: {e})", log.display()),
        };
        return Err(format!(
            "==> rust cache: sccache server (pid {pid}) exited since enable — refusing to \
             compile uncached (DUMPSTAR_RUST_CACHE=required)\n{said}"
        ));
    }
    let error = Command::new(&real).args(env::args_os().skip(1)).exec();
    Err(format!(
        "==> rust cache: sccache guard: cannot run {}: {error}",
        real.display()
    ))
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            // One write, so parallel compiles do not interleave their refusals.
            let _ = std::io::stderr().write_all(format!("{message}\n").as_bytes());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::server_alive;
    use spira_test_id::test_id;

    #[test_id(tc17msu)]
    #[test]
    fn a_running_or_sleeping_server_is_alive() {
        assert!(server_alive(Some("42 (sccache) S 1 42 42 0")));
        assert!(server_alive(Some("42 (sccache) R 1 42 42 0")));
        // A command name holding `) Z` does not read as a zombie.
        assert!(server_alive(Some("42 (a) Z (b) S 1 42")));
    }

    #[test_id(tlwhfgb)]
    #[test]
    fn a_zombie_server_is_gone() {
        assert!(!server_alive(Some("42 (sccache) Z 1 42 42 0")));
    }

    #[test_id(tx1bzkr)]
    #[test]
    fn a_dead_server_is_gone() {
        assert!(!server_alive(Some("42 (sccache) X 1 42 42 0")));
    }

    #[test_id(t45lfk1)]
    #[test]
    fn a_server_with_no_stat_file_is_gone() {
        assert!(!server_alive(None));
    }
}
