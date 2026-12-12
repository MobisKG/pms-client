//! The window is a separate, short-lived process; it talks to the background service over loopback.
//! A token in a file only this user can read keeps other local programs from driving the service.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::devices::Status;

/// Tried first; when someone else has it the service takes a free one and writes it next to the token.
pub const PORT: u16 = 47613;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum View {
    #[default]
    Starting,
    Qr {
        qr: String,
        code: String,
    },
    NoServer {
        error: String,
    },
    /// Someone scanned the QR: the person at this desk says whether the property is theirs.
    Confirm {
        property: String,
    },
    /// Paired, but the agent did not start.
    Broken {
        error: String,
    },
    Paired {
        property: String,
        computer: String,
    },
    SigningOut,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Device {
    pub uid: String,
    pub kind: String,
    pub model: String,
    pub name: String,
    pub status: Status,
    pub error: Option<String>,
    #[serde(default)]
    pub busy_with: Option<String>,
    #[serde(default)]
    pub ready: bool,
    pub paired: bool,
    pub download: Option<String>,
    pub key: String,
}

/// Everything the window draws, polled from the service.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    pub view: View,
    /// connecting | online | offline | revoked
    pub server: String,
    pub queue: usize,
    #[serde(default)]
    pub last_scan: Option<crate::link::LastScan>,
    /// This computer's clock is far from the server's.
    #[serde(default)]
    pub clock_off: bool,
    pub devices: Vec<Device>,
    pub update: crate::updater::Status,
    /// Grows each time someone asks to see the window (tray click, second launch): the window comes forward.
    pub focus: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub enum Request {
    State,
    Show,
    PairDevice {
        model: String,
        key: String,
    },
    Forget {
        uid: String,
    },
    /// Unpair from the hotel and show a new QR.
    SignOut,
    /// The answer to `View::Confirm`.
    ConfirmPairing {
        yes: bool,
    },
    /// The identity on disk changed (`pair <code>`): start over with it.
    Reload,
    /// Install the downloaded update and restart.
    ApplyUpdate,
    /// The server already dropped this agent: forget it locally and show a new QR.
    Reset,
    Quit,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    token: String,
    request: Request,
}

fn token_file() -> PathBuf {
    crate::desktop::home().join("ipc.token")
}

/// A fresh secret for this run of the service, readable by this user only.
pub fn issue_token(port: u16) -> anyhow::Result<String> {
    let token = uuid::Uuid::new_v4().simple().to_string();
    let file = token_file();
    std::fs::write(&file, format!("{token}\n{port}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(token)
}

/// Serves requests until the process ends; `handle` answers each one.
pub fn serve(
    listener: TcpListener,
    token: String,
    handle: impl Fn(Request) -> serde_json::Value + Send + Sync + 'static,
) {
    let started = std::thread::Builder::new()
        .name("ipc".into())
        .spawn(move || {
            let shared = std::sync::Arc::new((token, handle));
            for stream in listener.incoming().flatten() {
                // Each client on its own thread: a silent connection must not hold up the window's polls.
                let shared = shared.clone();
                std::thread::spawn(move || {
                    let (token, handle) = &*shared;
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut reader = BufReader::new((&stream).take(64 * 1024));
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        return;
                    }
                    let answer = match serde_json::from_str::<Envelope>(&line) {
                        Ok(e) if e.token == *token => handle(e.request),
                        _ => serde_json::json!({ "error": "unauthorized" }),
                    };
                    let mut out = &stream;
                    let _ = writeln!(out, "{answer}");
                });
            }
        });
    if let Err(e) = started {
        tracing::error!("cannot serve the window: {e}");
    }
}

/// One request to the running service.
pub fn call(request: Request) -> anyhow::Result<serde_json::Value> {
    let file = std::fs::read_to_string(token_file())?;
    let mut lines = file.lines();
    let token = lines.next().unwrap_or_default();
    let port = lines.next().and_then(|p| p.parse().ok()).unwrap_or(PORT);
    send(token, port, request)
}

fn send(token: &str, port: u16, request: Request) -> anyhow::Result<serde_json::Value> {
    let mut stream =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(1))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let line = serde_json::to_string(&Envelope {
        token: token.trim().to_string(),
        request,
    })?;
    writeln!(stream, "{line}")?;
    let mut answer = String::new();
    BufReader::new(&stream).read_line(&mut answer)?;
    let answer: serde_json::Value = serde_json::from_str(&answer)?;
    if let Some(e) = answer.get("error").and_then(|e| e.as_str()) {
        anyhow::bail!("refused: {e}");
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_right_token_is_served() -> anyhow::Result<()> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        serve(
            listener,
            "secret".into(),
            |_| serde_json::json!({ "ok": true }),
        );
        assert!(send("secret", port, Request::State).is_ok());
        assert!(send("guess", port, Request::State).is_err());
        Ok(())
    }
}
