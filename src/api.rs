use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// What pairing leaves on disk: enough to sign in without the cabinet again.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentState {
    pub agent_id: u64,
    pub property_id: u64,
    pub name: String,
    pub token: String,
    #[serde(default)]
    pub property_name: Option<String>,
    /// False while the person at this desk has not agreed to the property that scanned the QR.
    #[serde(default = "yes")]
    pub confirmed: bool,
}

fn yes() -> bool {
    true
}

impl AgentState {
    pub fn forget(path: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    pub fn load(path: &Path) -> anyhow::Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let text = std::fs::read_to_string(path)?;
        Ok(Some(serde_json::from_str(&text)?))
    }

    /// Written owner-only: the token is the agent's whole identity.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        let text = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// Network trouble or a 5xx: worth retrying later.
    #[error("temporary failure: {0}")]
    Temporary(String),
    /// 429: the server says when to come back.
    #[error("too many requests, retry in {0:?}")]
    Busy(Duration),
    /// The token is no longer accepted: the agent must be paired again.
    #[error("agent is not authorized (revoked or re-paired)")]
    Unauthorized,
    /// Any other 4xx: retrying the same request will not help.
    #[error("rejected ({status}): {body}")]
    Rejected { status: u16, body: String },
}

impl From<reqwest::Error> for ApiError {
    fn from(e: reqwest::Error) -> Self {
        ApiError::Temporary(e.to_string())
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Command {
    pub id: u64,
    pub name: String,
    #[serde(default)]
    pub payload: serde_json::Value,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Deserialize)]
pub struct StreamTicket {
    pub url: String,
    pub ticket: String,
}

#[derive(Debug, Deserialize)]
struct Paired {
    agent_id: u64,
    property_id: u64,
    name: String,
    token: String,
}

#[derive(Debug, Deserialize)]
struct Heartbeat {
    #[serde(default)]
    commands: Vec<Command>,
    #[serde(default)]
    server_time: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Deserialize)]
struct CommandList {
    #[serde(default)]
    data: Vec<Command>,
}

pub struct ScanUpload<'a> {
    pub scan_id: &'a str,
    pub taken_at: &'a str,
    pub trigger: &'a str,
    pub command_id: Option<u64>,
    pub file_name: &'a str,
    pub bytes: Vec<u8>,
    pub mime: &'a str,
}

#[derive(Clone)]
pub struct Api {
    base: String,
    token: String,
    http: reqwest::blocking::Client,
}

fn user_agent() -> String {
    format!(
        "RoomsClient/{} ({})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS
    )
}

fn client(timeout: Option<Duration>) -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .user_agent(user_agent())
        .connect_timeout(Duration::from_secs(15))
        .timeout(timeout)
        .build()
        .unwrap_or_else(|_| reqwest::blocking::Client::new())
}

fn check(res: reqwest::blocking::Response) -> Result<reqwest::blocking::Response, ApiError> {
    let status = res.status();
    if status.is_success() {
        return Ok(res);
    }
    if status.as_u16() == 401 {
        return Err(ApiError::Unauthorized);
    }
    if status.as_u16() == 429 {
        let wait = res
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()?.parse().ok())
            .unwrap_or(30u64);
        return Err(ApiError::Busy(Duration::from_secs(wait.clamp(1, 600))));
    }
    let body: String = res.text().unwrap_or_default().chars().take(500).collect();
    if status.is_server_error() {
        return Err(ApiError::Temporary(format!("{status}: {body}")));
    }
    Err(ApiError::Rejected {
        status: status.as_u16(),
        body,
    })
}

/// Trades the code from the cabinet for this agent's token.
pub fn pair(base: &str, code: &str) -> Result<AgentState, ApiError> {
    let res = client(Some(Duration::from_secs(30)))
        .post(format!("{}/agent/pair", base.trim_end_matches('/')))
        .json(&serde_json::json!({
            "code": code,
            "version": env!("CARGO_PKG_VERSION"),
            "platform": std::env::consts::OS,
        }))
        .send()?;
    let p: Paired = check(res)?.json()?;
    Ok(AgentState {
        agent_id: p.agent_id,
        property_id: p.property_id,
        name: p.name,
        token: p.token,
        property_name: None,
        // The code was typed at this very computer.
        confirmed: true,
    })
}

/// A pairing this computer offers through the QR on its screen.
#[derive(Debug, Clone, Deserialize)]
pub struct PairingOffer {
    pub pairing_id: u64,
    pub code: String,
    pub qr: String,
    pub poll_secret: String,
}

pub enum PairingState {
    Pending,
    Expired,
    Paired(AgentState),
}

/// The hotel tells its desks apart by this name, and a new desk with a taken name replaces the old one.
fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(system_name)
        .map(|h| {
            h.trim()
                .trim_end_matches(".local")
                .chars()
                .take(100)
                .collect::<String>()
        })
        .filter(|h| !h.is_empty() && !h.eq_ignore_ascii_case("localhost"))
        .unwrap_or_else(|| {
            let id = uuid::Uuid::new_v4().simple().to_string();
            format!("RoomsClient-{}", &id[..6])
        })
}

#[cfg(unix)]
fn system_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the length leaves room for the closing zero.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) };
    (r == 0).then(|| {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(0);
        String::from_utf8_lossy(&buf[..end]).into_owned()
    })
}

#[cfg(not(unix))]
fn system_name() -> Option<String> {
    None
}

pub fn start_pairing(base: &str) -> Result<PairingOffer, ApiError> {
    let res = client(Some(Duration::from_secs(30)))
        .post(format!("{}/agent/pairing", base.trim_end_matches('/')))
        .json(&serde_json::json!({
            "name": hostname(),
            "version": env!("CARGO_PKG_VERSION"),
            "platform": std::env::consts::OS,
        }))
        .send()?;
    Ok(check(res)?.json()?)
}

#[derive(Debug, Deserialize)]
struct PollAnswer {
    status: String,
    agent_id: Option<u64>,
    property_id: Option<u64>,
    property_name: Option<String>,
    name: Option<String>,
    token: Option<String>,
}

pub fn poll_pairing(base: &str, offer: &PairingOffer) -> Result<PairingState, ApiError> {
    let res = client(Some(Duration::from_secs(30)))
        .get(format!(
            "{}/agent/pairing/{}",
            base.trim_end_matches('/'),
            offer.pairing_id
        ))
        .header("X-Poll-Secret", &offer.poll_secret)
        .send()?;
    if matches!(res.status().as_u16(), 404 | 410) {
        return Ok(PairingState::Expired);
    }
    let a: PollAnswer = check(res)?.json()?;
    match (a.status.as_str(), a.agent_id, a.property_id, a.token) {
        ("paired", Some(agent_id), Some(property_id), Some(token)) => {
            Ok(PairingState::Paired(AgentState {
                agent_id,
                property_id,
                name: a.name.unwrap_or_default(),
                token,
                property_name: a.property_name,
                confirmed: false,
            }))
        }
        ("pending", ..) => Ok(PairingState::Pending),
        _ => Ok(PairingState::Expired),
    }
}

impl Api {
    pub fn new(base: &str, token: &str) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            http: client(Some(Duration::from_secs(60))),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    /// "Sign out": the hotel forgets this scanner; a 401 means it already had.
    pub fn unpair(&self) -> Result<(), ApiError> {
        let res = self
            .http
            .post(self.url("/agent/unpair"))
            .bearer_auth(&self.token)
            .send()?;
        match check(res) {
            Ok(_) | Err(ApiError::Unauthorized) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// The gateway's paired devices and how each is doing; the server keeps exactly this set.
    pub fn devices(&self, devices: &[crate::devices::DeviceView]) -> Result<(), ApiError> {
        let res = self
            .http
            .post(self.url("/agent/devices"))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "devices": devices }))
            .send()?;
        check(res).map(|_| ())
    }

    pub fn logs(&self, lines: &[crate::remote_log::Line]) -> Result<(), ApiError> {
        let res = self
            .http
            .post(self.url("/agent/logs"))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({ "lines": lines }))
            .send()?;
        check(res).map(|_| ())
    }

    pub fn heartbeat(&self, status: &serde_json::Value) -> Result<Vec<Command>, ApiError> {
        let res = self
            .http
            .post(self.url("/agent/heartbeat"))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "platform": std::env::consts::OS,
                "status": status,
            }))
            .send()?;
        let hb: Heartbeat = check(res)?.json()?;
        if let Some(at) = hb.server_time {
            crate::link::server_time(at);
        }
        Ok(hb.commands)
    }

    pub fn commands(&self) -> Result<Vec<Command>, ApiError> {
        let res = self
            .http
            .get(self.url("/agent/commands"))
            .bearer_auth(&self.token)
            .send()?;
        let list: CommandList = check(res)?.json()?;
        Ok(list.data)
    }

    pub fn stream_ticket(&self) -> Result<StreamTicket, ApiError> {
        let res = self
            .http
            .post(self.url("/agent/stream"))
            .bearer_auth(&self.token)
            .send()?;
        Ok(check(res)?.json()?)
    }

    /// Opens the SSE stream with no overall timeout: it is meant to stay open.
    pub fn open_stream(
        &self,
        ticket: &StreamTicket,
    ) -> Result<reqwest::blocking::Response, ApiError> {
        let res = client(None)
            .get(&ticket.url)
            .bearer_auth(&ticket.ticket)
            .header("Accept", "text/event-stream")
            .send()?;
        check(res)
    }

    pub fn result(&self, id: u64, ok: bool, result: &serde_json::Value) -> Result<(), ApiError> {
        let res = self
            .http
            .post(self.url(&format!("/agent/commands/{id}/result")))
            .bearer_auth(&self.token)
            .json(&serde_json::json!({
                "status": if ok { "done" } else { "failed" },
                "result": result,
            }))
            .send()?;
        check(res).map(|_| ())
    }

    pub fn upload_scan(&self, scan: ScanUpload<'_>) -> Result<(), ApiError> {
        let part = reqwest::blocking::multipart::Part::bytes(scan.bytes)
            .file_name(scan.file_name.to_string())
            .mime_str(scan.mime)
            .map_err(|e| ApiError::Temporary(e.to_string()))?;
        let mut form = reqwest::blocking::multipart::Form::new()
            .part("file", part)
            .text("scan_id", scan.scan_id.to_string())
            .text("taken_at", scan.taken_at.to_string())
            .text("trigger", scan.trigger.to_string());
        if let Some(id) = scan.command_id {
            form = form.text("command_id", id.to_string());
        }
        let res = self
            .http
            .post(self.url("/agent/scans"))
            .bearer_auth(&self.token)
            .header("Accept", "application/json")
            .multipart(form)
            .send()?;
        check(res).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// Answers one upload with `head` and returns what the client made of it.
    fn upload(head: &'static str) -> anyhow::Result<Result<(), ApiError>> {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let base = format!("http://{}", listener.local_addr()?);
        let server = std::thread::spawn(move || -> std::io::Result<()> {
            let (mut s, _) = listener.accept()?;
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            // The closing multipart boundary ends the request.
            while !got.ends_with(b"--\r\n") {
                let n = s.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            write!(
                s,
                "HTTP/1.1 {head}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
        });
        let answer = Api::new(&base, "token").upload_scan(ScanUpload {
            scan_id: "a",
            taken_at: "2026-12-12T10:00:00+00:00",
            trigger: "lid",
            command_id: None,
            file_name: "a.jpg",
            bytes: b"image".to_vec(),
            mime: "image/jpeg",
        });
        server
            .join()
            .map_err(|_| anyhow::anyhow!("server died"))??;
        Ok(answer)
    }

    #[test]
    fn answers_are_told_apart() -> anyhow::Result<()> {
        assert!(upload("201 Created")?.is_ok());
        assert!(matches!(
            upload("401 Unauthorized")?,
            Err(ApiError::Unauthorized)
        ));
        assert!(matches!(
            upload("503 Service Unavailable")?,
            Err(ApiError::Temporary(_))
        ));
        assert!(matches!(
            upload("422 Unprocessable Content")?,
            Err(ApiError::Rejected { status: 422, .. })
        ));
        assert!(matches!(
            upload("429 Too Many Requests\r\nRetry-After: 7")?,
            Err(ApiError::Busy(d)) if d.as_secs() == 7
        ));
        Ok(())
    }

    #[test]
    fn an_identity_saved_before_the_question_counts_as_agreed() -> anyhow::Result<()> {
        let s: AgentState =
            serde_json::from_str(r#"{"agent_id":1,"property_id":2,"name":"a","token":"t"}"#)?;
        assert!(s.confirmed);
        Ok(())
    }

    #[test]
    fn the_computer_has_a_name_of_its_own() {
        assert_ne!(hostname(), "RoomsClient");
        assert!(!hostname().is_empty());
    }
}
