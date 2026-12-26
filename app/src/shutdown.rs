//! Making sure a quit really ends the process. iced's shutdown can stall after the window is gone
//! (seen on Windows: no window, "not responding", the process never leaves), and a copy left like
//! that keeps its mpv players, its Discord connection and its files. Every quit path arms
//! [`watchdog`] after saving; if the process is still there when it fires, it is ended.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How long a normal quit may take once the window is closing. Saving happens before, so this
/// only has to cover dropping the app (analysis flush, players, sockets).
pub const QUIT_GRACE: Duration = Duration::from_secs(5);

/// What the watchdog ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leave {
    /// This process and everything it started (the mpv players): a plain quit.
    WithChildren,
    /// Only this process: something it started must outlive it (a relaunched Listen, the installer).
    ProcessOnly,
}

static ARMED: AtomicBool = AtomicBool::new(false);

/// Whether this process is on its way out.
pub fn leaving() -> bool {
    ARMED.load(Ordering::SeqCst)
}

/// Ends the process after `after` unless it has left by then. Only the first call counts.
pub fn watchdog(after: Duration, how: Leave, why: &'static str) {
    if ARMED.swap(true, Ordering::SeqCst) {
        return;
    }
    let started = std::thread::Builder::new().name("exit-watchdog".into()).spawn(move || {
        std::thread::sleep(after);
        tracing::warn!("{why}: shutting down took longer than {} s; ending the process", after.as_secs());
        if how == Leave::WithChildren {
            end_children();
        }
        std::process::exit(0);
    });
    if let Err(e) = started {
        tracing::warn!("{why}: no exit watchdog ({e})");
    }
}

/// Ends the processes this one started. `std::process::exit` runs no destructors, so the players'
/// kill-on-drop never fires and they would keep playing with no window left to stop them.
fn end_children() {
    let pid = std::process::id().to_string();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // `/T` walks the whole tree, this process included.
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid])
            .creation_flags(listen_core::platform::CREATE_NO_WINDOW)
            .status();
    }
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("pkill").args(["-KILL", "-P", &pid]).status();
    }
}

/// Ends another process and the processes it started (a Listen that stopped answering).
pub fn end_tree(pid: u32) -> bool {
    let id = pid.to_string();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &id])
            .creation_flags(listen_core::platform::CREATE_NO_WINDOW)
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(unix)]
    {
        let _ = std::process::Command::new("pkill").args(["-KILL", "-P", &id]).status();
        std::process::Command::new("kill").args(["-KILL", &id]).status().is_ok_and(|s| s.success())
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = id;
        false
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn end_tree_ends_a_process_and_its_children() {
        let mut parent =
            std::process::Command::new("sh").args(["-c", "sleep 60 & sleep 60; wait"]).spawn().unwrap();
        let pid = parent.id();
        let children = || {
            let out = std::process::Command::new("pgrep").args(["-P", &pid.to_string()]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect::<Vec<_>>()
        };
        assert!(comes_true(|| children().len() == 2), "both children run");
        let kids = children();
        assert!(end_tree(pid));
        let _ = parent.wait();
        for k in kids {
            let gone = || !std::path::Path::new(&format!("/proc/{k}")).exists();
            assert!(comes_true(gone), "child {k} still runs");
        }
    }

    /// Waits for it, on a busy computer too, but not until the children (60 s) end by themselves.
    fn comes_true(what: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if what() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        what()
    }
}
