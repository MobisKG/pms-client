//! What the window shows about the connection, written by the agent threads.
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Server {
    #[default]
    Connecting,
    Online,
    Offline(String),
    /// The server no longer accepts this agent: it was replaced or removed in the hotel.
    Revoked,
}

/// How the latest scan went, for the person at the desk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastScan {
    pub at: DateTime<Utc>,
    #[serde(default)]
    pub scan_id: String,
    pub state: ScanState,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanState {
    Waiting,
    Sent,
    /// The server will not take it, however often it is sent.
    Rejected,
    Failed,
}

#[derive(Debug, Clone, Default)]
pub struct Link {
    pub server: Server,
    pub camera: String,
    pub queue: usize,
    pub last_scan: Option<LastScan>,
}

static LINK: Mutex<Option<Link>> = Mutex::new(None);

pub fn get() -> Link {
    LINK.lock().ok().and_then(|l| l.clone()).unwrap_or_default()
}

pub fn update(f: impl FnOnce(&mut Link)) {
    if let Ok(mut l) = LINK.lock() {
        f(l.get_or_insert_with(Link::default));
    }
}

static ON_REVOKED: OnceLock<fn()> = OnceLock::new();

/// Called once each time the server turns this agent away.
pub fn on_revoked(f: fn()) {
    let _ = ON_REVOKED.set(f);
}

/// Returns true when the connection has just come back. Losing the network does not undo a revocation.
pub fn server(s: Server) -> bool {
    let (mut came, mut revoked) = (false, false);
    update(|l| {
        if l.server == Server::Revoked && matches!(s, Server::Offline(_)) {
            return;
        }
        came = s == Server::Online && l.server != Server::Online;
        revoked = s == Server::Revoked && l.server != Server::Revoked;
        l.server = s;
    });
    if revoked && let Some(f) = ON_REVOKED.get() {
        f();
    }
    came
}

pub fn revoked() -> bool {
    get().server == Server::Revoked
}

/// The scan is over, or moved on; news about an older scan does not hide the latest one.
pub fn scan_state(scan_id: &str, state: ScanState) {
    update(|l| {
        if let Some(s) = l.last_scan.as_mut().filter(|s| s.scan_id == scan_id) {
            s.state = state;
        }
    });
}

/// How far the server's clock is ahead of this computer's, in milliseconds.
static CLOCK: AtomicI64 = AtomicI64::new(0);

pub fn server_time(at: DateTime<Utc>) {
    let ahead = at - Utc::now();
    let was_off = clock_off();
    CLOCK.store(ahead.num_milliseconds(), Ordering::Relaxed);
    if clock_off() && !was_off {
        tracing::warn!(
            ahead_s = ahead.num_seconds(),
            "this computer's clock is wrong"
        );
    }
}

/// The time as the server sees it: a desk PC with a dead battery may be years off.
pub fn now() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::milliseconds(CLOCK.load(Ordering::Relaxed))
}

pub fn clock_off() -> bool {
    CLOCK.load(Ordering::Relaxed).abs() > 60_000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_revoked_agent_stays_revoked_without_network() {
        server(Server::Online);
        server(Server::Revoked);
        server(Server::Offline("no network".into()));
        assert!(revoked());
        assert!(server(Server::Online));
        assert!(!server(Server::Online));
    }
}
