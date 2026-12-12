//! The process a person starts: it runs the service as a child, brings it back after a crash and starts the
//! new version after an update. It does nothing else, so it has nothing to crash on.
use std::ffi::OsString;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::desktop::{self, RESTARTED, SHOW_WINDOW};

/// Exit codes the service answers with; anything else but 0 is a crash.
const RESTART: i32 = 75;
const RESTART_SHOWING: i32 = 76;
/// It cannot start at all and has told the person why: trying again would only repeat the message.
pub const FATAL: i32 = 78;
pub const CRASHED: i32 = 70;

const SUPERVISED: &str = "ROOMSCLIENT_SUPERVISED";
/// How the previous run ended, for the log of the next one.
pub const LAST_EXIT: &str = "ROOMSCLIENT_LAST_EXIT";

/// Long enough for an uninstaller that stops every copy to reach this one too.
const PAUSE: Duration = Duration::from_secs(3);
const LONG_PAUSE: Duration = Duration::from_secs(5 * 60);
const WINDOW: Duration = Duration::from_secs(10 * 60);
const TOO_MANY: usize = 5;

#[derive(Debug, PartialEq)]
enum Next {
    Stop(i32),
    Relaunch { show: bool },
    Revive,
}

fn next(code: Option<i32>) -> Next {
    match code {
        Some(0) => Next::Stop(0),
        Some(FATAL) => Next::Stop(1),
        Some(RESTART) => Next::Relaunch { show: false },
        Some(RESTART_SHOWING) => Next::Relaunch { show: true },
        _ => Next::Revive,
    }
}

fn pause_after(crashes: usize) -> Duration {
    if crashes >= TOO_MANY {
        LONG_PAUSE
    } else {
        PAUSE
    }
}

/// `args`: the options this program was started with, their paths made absolute.
pub fn run(args: Vec<OsString>) -> anyhow::Result<()> {
    let mut show = std::env::var_os(SHOW_WINDOW).is_some();
    let mut last = None;
    let mut crashes: Vec<Instant> = Vec::new();
    loop {
        let mut cmd = Command::new(desktop::exe());
        cmd.args(&args)
            .arg("service")
            .env(SUPERVISED, "1")
            .env_remove(SHOW_WINDOW)
            .env_remove(LAST_EXIT);
        if std::mem::take(&mut show) {
            cmd.env(SHOW_WINDOW, "1");
        }
        if let Some(code) = last.take() {
            cmd.env(LAST_EXIT, code);
        }
        let status = cmd.status();
        match next(status.as_ref().ok().and_then(|s| s.code())) {
            Next::Stop(code) => std::process::exit(code),
            Next::Relaunch { show: again } => {
                let e = relaunch(&args, again);
                tracing::error!(
                    "cannot start the new copy, running the service from this one: {e}"
                );
                show = again;
                std::thread::sleep(PAUSE);
            }
            Next::Revive => {
                let how = match status {
                    Ok(s) => s.to_string(),
                    Err(e) => format!("did not start: {e}"),
                };
                crashes.retain(|at| at.elapsed() < WINDOW);
                crashes.push(Instant::now());
                let pause = pause_after(crashes.len());
                tracing::error!(
                    crashes = crashes.len(),
                    pause_s = pause.as_secs(),
                    "service ended: {how}"
                );
                last = Some(how);
                std::thread::sleep(pause);
            }
        }
    }
}

fn fresh(args: &[OsString], show: bool) -> Command {
    let mut cmd = Command::new(desktop::exe());
    cmd.args(args)
        .env(RESTARTED, "1")
        .env_remove(SUPERVISED)
        .env_remove(SHOW_WINDOW);
    if show {
        cmd.env(SHOW_WINDOW, "1");
    }
    cmd
}

/// Turns this process into the program now on disk; returns only when that failed.
fn relaunch(args: &[OsString], show: bool) -> std::io::Error {
    // In place, so the login manager that started this process keeps seeing the same one.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        fresh(args, show).exec()
    }
    #[cfg(not(unix))]
    match fresh(args, show).spawn() {
        Ok(_) => std::process::exit(0),
        Err(e) => e,
    }
}

/// Ends this process and starts the program now on disk. Returns only when the new copy did not start:
/// the old one then keeps working.
pub fn restart(reason: &str, show_window: bool) {
    tracing::info!(reason, "restarting");
    crate::agent::stop_camera();
    crate::service::close_window();
    if std::env::var_os(SUPERVISED).is_some() {
        leave(if show_window {
            RESTART_SHOWING
        } else {
            RESTART
        });
    }
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match fresh(&args, show_window).spawn() {
        Ok(_) => leave(0),
        Err(e) => {
            tracing::error!("cannot restart: {e}");
            crate::agent::resume_camera();
        }
    }
}

/// Something is broken beyond repair in this process: a fresh one takes over, more and more slowly if it repeats.
pub fn fail(reason: &str) {
    tracing::error!(reason, "the service cannot go on, starting over");
    if std::env::var_os(SUPERVISED).is_some() {
        crate::service::close_window();
        leave(CRASHED);
    }
    std::thread::sleep(Duration::from_secs(30));
    restart(reason, false);
}

fn leave(code: i32) -> ! {
    // The log is written by its own thread: let it finish the last lines.
    std::thread::sleep(Duration::from_millis(300));
    std::process::exit(code)
}

/// A thread the service cannot do without: a panic in it starts the service over.
pub fn worker(name: &str, f: impl FnOnce() + Send + 'static) -> std::io::Result<()> {
    let title = name.to_string();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
                fail(&format!("thread {title} panicked"));
            }
        })
        .map(|_| ())
}

/// Panics go to the log: a windowed program has no console to print them to.
pub fn log_panics() {
    let before = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        tracing::error!(thread = thread.name().unwrap_or("unnamed"), "panic: {info}");
        before(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_crash_is_revived() {
        assert_eq!(next(Some(0)), Next::Stop(0));
        assert_eq!(next(Some(FATAL)), Next::Stop(1));
        assert_eq!(next(Some(RESTART)), Next::Relaunch { show: false });
        assert_eq!(next(Some(RESTART_SHOWING)), Next::Relaunch { show: true });
        assert_eq!(next(Some(CRASHED)), Next::Revive);
        assert_eq!(next(Some(101)), Next::Revive);
        assert_eq!(next(None), Next::Revive);
    }

    #[test]
    fn repeated_crashes_slow_down() {
        assert_eq!(pause_after(1), PAUSE);
        assert_eq!(pause_after(TOO_MANY), LONG_PAUSE);
    }
}
