//! Desktop chores of the windowed mode: one instance, a home folder, start at login.
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Set on a restart the person asked for from the window: the new process opens it again.
pub const SHOW_WINDOW: &str = "ROOMSCLIENT_SHOW_WINDOW";
pub const RESTARTED: &str = "ROOMSCLIENT_RESTARTED";

static EXE: OnceLock<PathBuf> = OnceLock::new();

/// This program's path as it was at start: once an update replaces the file, Linux names the running one
/// "RoomsClient (deleted)". Called first thing in main.
pub fn exe() -> &'static Path {
    EXE.get_or_init(|| std::env::current_exe().unwrap_or_else(|_| PathBuf::from("RoomsClient")))
}

/// Where state, queue and logs live: started at login the working directory is not ours.
pub fn home() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    };
    base.unwrap_or_else(std::env::temp_dir).join("RoomsClient")
}

/// Moves into the home folder, bringing a config that sat next to the program.
pub fn enter_home() -> std::io::Result<()> {
    let home = home();
    std::fs::create_dir_all(&home)?;
    // The token and passport images live here: closed to other accounts of this computer.
    #[cfg(unix)]
    std::fs::set_permissions(&home, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    if let Some(dir) = exe().parent() {
        let side = dir.join("RoomsClient.toml");
        let ours = home.join("RoomsClient.toml");
        if side.exists() && !ours.exists() {
            let _ = std::fs::copy(side, ours);
        }
    }
    std::env::set_current_dir(home)
}

/// Held for the life of the process; the OS lets go of it however the process ends.
static LOCK: OnceLock<std::fs::File> = OnceLock::new();

/// Some(listener) for the one running copy of this user; None when another copy is up and has shown itself.
/// An error means another copy holds the data folder and does not answer.
pub fn single_instance() -> anyhow::Result<Option<TcpListener>> {
    std::fs::create_dir_all(home())?;
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(home().join("instance.lock"))?;
    // Right after a restart the old process may still be leaving; a copy just started may not listen yet.
    let wait = if std::env::var_os(RESTARTED).is_some() {
        10
    } else {
        3
    };
    let until = Instant::now() + Duration::from_secs(wait);
    while let Err(e) = lock.try_lock() {
        if crate::ipc::call(crate::ipc::Request::Show).is_ok() {
            return Ok(None);
        }
        if Instant::now() >= until {
            anyhow::bail!("another copy is running and does not answer: {e}");
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let _ = LOCK.set(lock);
    loop {
        if let Ok(l) = TcpListener::bind(("127.0.0.1", crate::ipc::PORT)) {
            return Ok(Some(l));
        }
        // Versions before the lock file are told apart only by the port and the token.
        if crate::ipc::call(crate::ipc::Request::Show).is_ok() {
            return Ok(None);
        }
        if Instant::now() >= until {
            // Another user's copy or another program has the port: any free one will do.
            return Ok(Some(TcpListener::bind(("127.0.0.1", 0))?));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// A system message for when there is no window to say it in.
pub fn alert(text: &str) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONWARNING, MB_OK, MB_SETFOREGROUND, MessageBoxW,
        };
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let (text, title) = (wide(text), wide("RoomsClient"));
        // SAFETY: both strings are zero-terminated and outlive the call.
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                title.as_ptr(),
                MB_OK | MB_ICONWARNING | MB_SETFOREGROUND,
            );
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "display alert \"RoomsClient\" message (item 1 of argv)",
                "-e",
                "end run",
                text,
            ])
            .output();
    }
    #[cfg(target_os = "linux")]
    {
        let shown = std::process::Command::new("zenity")
            .args([
                "--error",
                "--no-markup",
                "--title=RoomsClient",
                "--text",
                text,
            ])
            .output();
        if shown.is_err() {
            let _ = std::process::Command::new("notify-send")
                .args(["RoomsClient", text])
                .output();
        }
    }
}

/// Starts at login for the signed-in person: Run key on Windows, a LaunchAgent on macOS, XDG autostart on Linux.
/// Rewritten on every start, so a program moved to another folder is still the one that starts.
pub fn autostart() {
    let exe = exe();
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    if let Some(home) = &home {
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>kg.rooms.RoomsClient</string>
  <key>ProgramArguments</key><array><string>{}</string></array>
  <key>RunAtLoad</key><true/>
  <key>AbandonProcessGroup</key><true/>
  <key>ProcessType</key><string>Interactive</string>
</dict>
</plist>
"#,
            xml_escape(&exe.display().to_string())
        );
        write_if_changed(
            &home.join("Library/LaunchAgents/kg.rooms.RoomsClient.plist"),
            &plist,
        );
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Some(home) = &home {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=RoomsClient\nExec=\"{}\"\nX-GNOME-Autostart-enabled=true\n",
            exe.display()
        );
        write_if_changed(&base.join("autostart/RoomsClient.desktop"), &entry);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let value = format!("\"{}\"", exe.display());
        let res = std::process::Command::new("reg")
            .args([
                "add",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                "RoomsClient",
                "/t",
                "REG_SZ",
                "/d",
                &value,
                "/f",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if let Err(e) = res {
            tracing::warn!("cannot register autostart: {e}");
        }
    }
}

/// A GUI-subsystem exe has no console; borrow the parent's so CLI commands still print.
pub fn attach_console() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn write_if_changed(path: &Path, text: &str) {
    if std::fs::read_to_string(path).is_ok_and(|old| old == text) {
        return;
    }
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, text));
    if let Err(e) = written {
        tracing::warn!("cannot register autostart at {}: {e}", path.display());
    }
}

#[cfg(target_os = "macos")]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
