//! The only boundary for constructing child processes in `minutes-core`.
//!
//! Keeping process construction here makes Clippy's `disallowed-methods`
//! policy mechanically enforceable. Callers may configure the returned
//! [`Command`], while timeout-sensitive engines should use
//! [`output_with_timeout`] so pipes are drained and timed-out children are
//! killed and reaped.

use std::ffi::OsStr;
#[cfg(test)]
use std::io::{self, Read};
use std::process::Command;
#[cfg(test)]
use std::process::{Output, Stdio};
#[cfg(test)]
use std::time::{Duration, Instant};

/// Construct a child process through the repository's audited boundary.
#[allow(clippy::disallowed_methods)]
pub(crate) fn command<S: AsRef<OsStr>>(program: S) -> Command {
    Command::new(program)
}

/// Candidate directories containing the running executable, preferring the
/// canonical (symlink-resolved) target directory and falling back to the raw
/// invocation directory (#1493).
///
/// On macOS, `std::env::current_exe()` preserves the symlink path when the CLI
/// is invoked via a symlink (for example `~/.local/bin/minutes` pointing into
/// `/Applications/Minutes.app/Contents/MacOS/minutes`). Checking the canonical
/// directory first lets sibling helpers and plugins resolve inside the app bundle.
pub(crate) fn exe_candidate_dirs() -> Vec<std::path::PathBuf> {
    let Ok(exe) = std::env::current_exe() else {
        return Vec::new();
    };
    exe_candidate_dirs_for(&exe)
}

pub(crate) fn exe_candidate_dirs_for(exe: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(canonical) = std::fs::canonicalize(exe) {
        if let Some(dir) = canonical.parent() {
            dirs.push(dir.to_path_buf());
        }
    }
    if let Some(dir) = exe.parent() {
        let dir = dir.to_path_buf();
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

#[cfg(target_os = "macos")]
fn pbcopy_command() -> Command {
    // Launchd-started GUI apps have no LANG or LC_CTYPE, causing pbcopy to
    // decode stdin as Mac Roman and produce mojibake for non-ASCII text (#1498).
    let mut cmd = command("pbcopy");
    cmd.env("LANG", "en_US.UTF-8").env("LC_CTYPE", "UTF-8");
    cmd
}

/// Write UTF-8 text to the macOS clipboard via `pbcopy` with an explicit UTF-8
/// locale so non-ASCII text is preserved even when `LANG` is unset (#1498).
#[cfg(target_os = "macos")]
pub fn write_macos_clipboard(text: &str) -> Result<(), String> {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = pbcopy_command()
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not start pbcopy: {e}"))?;

    let write_result = if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())
    } else {
        Ok(())
    };

    // Always reap the child even if writing stdin failed.
    let status = child
        .wait()
        .map_err(|e| format!("Could not finish clipboard write: {e}"))?;

    write_result.map_err(|e| format!("Could not write to clipboard: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("pbcopy failed to update the clipboard.".into())
    }
}

/// Run a command to completion, killing and reaping it after `timeout`.
///
/// Stdout and stderr are drained concurrently so output larger than the OS
/// pipe buffer cannot deadlock the child. The boolean is true only when the
/// timeout path killed the process. Its returned status is obtained from
/// `Child::wait`, which is also the guarantee that the child was reaped.
#[cfg(test)]
pub(crate) fn output_with_timeout(
    command: Command,
    timeout: Duration,
) -> io::Result<(Output, bool)> {
    let (output, timed_out, _) = output_with_timeout_impl(command, timeout)?;
    Ok((output, timed_out))
}

#[cfg(test)]
fn output_with_timeout_impl(
    mut command: Command,
    timeout: Duration,
) -> io::Result<(Output, bool, u32)> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let child_id = child.id();

    let mut stdout_pipe = child.stdout.take();
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let mut stderr_pipe = child.stderr.take();
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                // `wait` is mandatory after `kill`: returning its status proves
                // the child was reaped instead of leaving a zombie behind.
                let status = child.wait()?;

                // Descendants can inherit these descriptors. Do not let an
                // unrelated descendant defeat the timeout after the direct
                // child has been killed and reaped.
                drop(stdout_handle);
                drop(stderr_handle);
                return Ok((
                    Output {
                        status,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    },
                    true,
                    child_id,
                ));
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok((
        Output {
            status,
            stdout,
            stderr,
        },
        false,
        child_id,
    ))
}

#[cfg(test)]
const CHILD_MODE_ENV: &str = "MINUTES_ENGINE_PROCESS_TEST_CHILD";

#[cfg(test)]
fn fixture_command(mode: &str) -> Command {
    let mut child = command(std::env::current_exe().expect("current test executable"));
    child
        .args(["subprocess_fixture", "--nocapture"])
        .env(CHILD_MODE_ENV, mode);
    child
}

#[cfg(test)]
pub(crate) fn aborted_fixture_command() -> Command {
    fixture_command("abort")
}

#[cfg(test)]
pub(crate) fn blocked_fixture_command() -> Command {
    fixture_command("block")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn subprocess_fixture() {
        match std::env::var(CHILD_MODE_ENV).as_deref() {
            Ok("block") => loop {
                std::thread::park();
            },
            Ok("abort") => std::process::abort(),
            Ok("delay") => std::thread::sleep(Duration::from_secs(4)),
            Ok("oversized") => {
                let bytes = vec![b'x'; 2 * 1024 * 1024];
                std::io::stdout().write_all(&bytes).unwrap();
                std::io::stderr().write_all(&bytes).unwrap();
            }
            _ => {}
        }
    }

    #[cfg(unix)]
    #[test]
    fn helper_reaper_does_not_wait_for_slow_helpers_before_reaping_exited_ones() {
        use crate::spawn_reaped;

        let absent = tempfile::tempdir().unwrap();
        let error = spawn_reaped(&mut command(absent.path().join("missing-helper"))).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        let slow = spawn_reaped(&mut fixture_command("delay")).unwrap();
        let quick: Vec<_> = (0..8)
            .map(|_| spawn_reaped(&mut fixture_command("exit")).unwrap())
            .collect();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            // SAFETY: signal zero only checks existence of our fixture PIDs.
            let all_reaped = quick
                .iter()
                .all(|pid| unsafe { libc::kill(*pid as i32, 0) } == -1);
            if all_reaped {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "quick helpers remain behind slow helper"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        // SAFETY: signal zero does not alter this synthetic child.
        assert_eq!(unsafe { libc::kill(slow as i32, 0) }, 0);
        let deadline = Instant::now() + Duration::from_secs(6);
        // SAFETY: signal zero does not alter this synthetic child.
        while unsafe { libc::kill(slow as i32, 0) } == 0 {
            assert!(
                Instant::now() < deadline,
                "slow helper was not reaped after exit"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn timeout_kills_and_reaps_child() {
        let started = Instant::now();
        let (output, timed_out, child_id) =
            output_with_timeout_impl(fixture_command("block"), Duration::from_millis(150)).unwrap();

        assert!(timed_out);
        assert!(!output.status.success());
        assert_ne!(child_id, 0);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "timeout wrapper exceeded its hard test deadline"
        );
        #[cfg(unix)]
        {
            unsafe extern "C" {
                fn waitpid(pid: i32, status: *mut i32, options: i32) -> i32;
            }
            const WNOHANG: i32 = 1;
            let mut status = 0;
            // SAFETY: `child_id` came from the direct child just returned by
            // the wrapper. `waitpid(WNOHANG)` does not dereference pointers
            // other than this valid local status slot.
            let wait_result = unsafe { waitpid(child_id as i32, &mut status, WNOHANG) };
            assert_eq!(wait_result, -1, "timed-out child was still waitable");
        }
    }

    #[test]
    fn oversized_stdout_and_stderr_are_drained_without_deadlock() {
        let (output, timed_out) =
            output_with_timeout(fixture_command("oversized"), Duration::from_secs(3)).unwrap();

        assert!(!timed_out);
        assert!(output.status.success());
        assert!(output.stdout.len() >= 2 * 1024 * 1024);
        assert!(output.stderr.len() >= 2 * 1024 * 1024);
    }

    #[cfg(unix)]
    #[test]
    fn exe_candidate_dirs_prefers_canonical_symlink_target_dir() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let real_dir = root.path().join("bundle");
        let link_dir = root.path().join("bin");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::create_dir_all(&link_dir).unwrap();

        let real_bin = real_dir.join("minutes");
        let helper = real_dir.join("calendar-events");
        std::fs::write(&real_bin, b"").unwrap();
        std::fs::write(&helper, b"").unwrap();

        let link_bin = link_dir.join("minutes");
        symlink(&real_bin, &link_bin).unwrap();

        let dirs = exe_candidate_dirs_for(&link_bin);
        let expected_real_dir = std::fs::canonicalize(&real_dir).unwrap();
        assert_eq!(dirs.first(), Some(&expected_real_dir));
        assert!(dirs.iter().any(|dir| dir.join("calendar-events").is_file()));
        assert!(dirs.contains(&link_dir));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn pbcopy_command_sets_utf8_locale_env() {
        let cmd = pbcopy_command();
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?, v?.to_str()?)))
            .collect();
        assert_eq!(envs.get("LANG"), Some(&"en_US.UTF-8"));
        assert_eq!(envs.get("LC_CTYPE"), Some(&"UTF-8"));
    }
}
