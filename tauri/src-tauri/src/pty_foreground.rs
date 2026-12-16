//! Terminal foreground identity shared with a failure-bounded integration test.
pub(crate) fn shell_is_foreground(
    master: &dyn portable_pty::MasterPty,
    child: &dyn portable_pty::Child,
) -> bool {
    #[cfg(unix)]
    {
        master
            .process_group_leader()
            .and_then(|pid| u32::try_from(pid).ok())
            .zip(child.process_id())
            .is_some_and(|(foreground, shell)| foreground == shell)
    }
    #[cfg(not(unix))]
    {
        let _ = (master, child);
        false
    }
}

/// Best-effort executable path or process name for a child process owning the
/// PTY foreground when the original shell is no longer foreground.
pub(crate) fn foreground_process_command(
    master: &dyn portable_pty::MasterPty,
    child: &dyn portable_pty::Child,
) -> Option<String> {
    #[cfg(unix)]
    {
        let foreground = master
            .process_group_leader()
            .and_then(|pid| u32::try_from(pid).ok())?;
        if child.process_id() == Some(foreground) {
            return None;
        }
        process_command_for_pid(foreground)
    }
    #[cfg(not(unix))]
    {
        let _ = (master, child);
        None
    }
}

#[cfg(target_os = "macos")]
fn process_command_for_pid(pid: u32) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length =
        unsafe { libc::proc_pidpath(pid as i32, path.as_mut_ptr().cast(), path.len() as u32) };
    if length <= 0 {
        return None;
    }
    let end = path.iter().position(|byte| *byte == 0)?;
    Some(
        std::ffi::OsStr::from_bytes(&path[..end])
            .to_string_lossy()
            .into_owned(),
    )
}

#[cfg(all(unix, not(target_os = "macos")))]
fn process_command_for_pid(pid: u32) -> Option<String> {
    if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
        return Some(exe.to_string_lossy().into_owned());
    }
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}
