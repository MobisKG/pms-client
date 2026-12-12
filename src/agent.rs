use std::collections::VecDeque;
use std::io::BufRead;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;

use crate::api::{Api, ApiError, Command, ScanUpload};
use crate::capture::{DeviceSource, FakeSource, FrameSource};
use crate::config::Config;
use crate::imaging;
use crate::queue::{Pending, Queue};
use crate::updater;

/// The trigger of a request that only proves the scanner works: nothing is scanned or sent.
const CHECK: &str = "check";

/// A scan asked of the camera thread; the reply carries the queued scan id.
struct ScanRequest {
    trigger: &'static str,
    command_id: Option<u64>,
    reply: Sender<Result<String, String>>,
}

#[derive(Default)]
struct Health {
    camera: String,
    last_scan_at: Option<String>,
}

/// The running agent: one thread per job, joined by channels so the camera has a single owner.
pub struct Agent {
    cfg: Config,
    api: Api,
    queue: Arc<Queue>,
    started: Instant,
    health: Arc<Mutex<Health>>,
    scans: Sender<ScanRequest>,
    commands: Sender<Command>,
    upload_wake: Sender<()>,
}

pub fn run(cfg: Config, api: Api, fake_camera: Option<PathBuf>) -> anyhow::Result<()> {
    start(cfg, api, fake_camera)?;
    loop {
        std::thread::park();
    }
}

/// Starts every agent thread and returns; they live as long as the process.
pub fn start(cfg: Config, api: Api, fake_camera: Option<PathBuf>) -> anyhow::Result<()> {
    let queue = Arc::new(Queue::open(&cfg.server.queue_dir, cfg.server.max_queue)?);
    let health = Arc::new(Mutex::new(Health {
        camera: "not opened".into(),
        ..Health::default()
    }));

    let fake_given = fake_camera.is_some();
    let (scan_tx, scan_rx) = mpsc::channel();
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (wake_tx, wake_rx) = mpsc::channel();

    let agent = Arc::new(Agent {
        cfg: cfg.clone(),
        api,
        queue,
        started: Instant::now(),
        health,
        scans: scan_tx,
        commands: cmd_tx,
        upload_wake: wake_tx,
    });

    spawn("camera", {
        let agent = agent.clone();
        move || agent.camera_loop(scan_rx, fake_camera)
    })?;
    spawn("uploader", {
        let agent = agent.clone();
        move || agent.upload_loop(wake_rx)
    })?;
    spawn("commands", {
        let agent = agent.clone();
        move || agent.command_loop(cmd_rx)
    })?;
    spawn("stream", {
        let agent = agent.clone();
        move || agent.stream_loop()
    })?;
    if cfg.update.enabled {
        updater::spawn(Duration::from_secs(cfg.update.interval_minutes * 60));
    }

    if cfg.camera.lid_scan && !fake_given {
        spawn("lid", {
            let agent = agent.clone();
            move || agent.lid_loop()
        })?;
    }

    spawn("readiness", {
        let agent = agent.clone();
        move || agent.readiness_loop()
    })?;
    spawn("devices-report", {
        let agent = agent.clone();
        move || agent.devices_loop()
    })?;
    spawn("log-shipper", {
        let api = agent.api.clone();
        move || crate::remote_log::ship(api)
    })?;
    spawn("heartbeat", move || agent.heartbeat_loop())?;
    Ok(())
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) -> anyhow::Result<()> {
    std::thread::Builder::new().name(name.into()).spawn(f)?;
    Ok(())
}

impl Agent {
    fn set_camera(&self, state: impl Into<String>) {
        let state = state.into();
        crate::link::update(|l| l.camera = state.clone());
        if let Ok(mut h) = self.health.lock() {
            h.camera = state;
        }
    }

    fn status(&self) -> serde_json::Value {
        let (camera, last_scan_at) = match self.health.lock() {
            Ok(h) => (h.camera.clone(), h.last_scan_at.clone()),
            Err(_) => ("unknown".into(), None),
        };
        let queued = self.queue.len();
        crate::link::update(|l| l.queue = queued);
        serde_json::json!({
            "camera": camera,
            "queue": self.queue.len(),
            "uptime_s": self.started.elapsed().as_secs(),
            "last_scan_at": last_scan_at,
            "devices": crate::devices::report(),
        })
    }

    /// The only owner of the camera: kept open between scans where the platform allows it, reopened after an error.
    fn camera_loop(&self, requests: Receiver<ScanRequest>, fake: Option<PathBuf>) {
        let mut source: Option<Box<dyn FrameSource>> = None;
        for req in requests {
            if source.is_none() {
                let opened: Result<Box<dyn FrameSource>, String> = match &fake {
                    Some(dir) => FakeSource::open(dir).map(|s| Box::new(s) as Box<dyn FrameSource>),
                    None => DeviceSource::open(&self.cfg.camera)
                        .map(|s| Box::new(s) as Box<dyn FrameSource>),
                }
                .map_err(|e| e.to_string());
                match opened {
                    Ok(s) => {
                        self.set_camera("ok");
                        source = Some(s);
                    }
                    Err(e) => {
                        tracing::warn!("camera did not open: {e}");
                        self.set_camera(format!("error: {e}"));
                        crate::devices::set_scanner_ready(false);
                        let _ = req.reply.send(Err(e));
                        continue;
                    }
                }
            }
            let Some(src) = source.as_mut() else { continue };
            let outcome = if req.trigger == CHECK {
                src.check()
                    .map(|()| String::new())
                    .map_err(anyhow::Error::msg)
            } else {
                self.scan_into_queue(src.as_mut(), req.trigger, req.command_id)
            };
            crate::devices::set_scanner_ready(outcome.is_ok());
            match outcome {
                Ok(id) => {
                    self.set_camera("ok");
                    if !src.may_stay_open() {
                        source = None;
                    }
                    let _ = req.reply.send(Ok(id));
                }
                Err(e) => {
                    tracing::warn!("scan failed: {e:#}");
                    self.set_camera(format!("error: {e}"));
                    source = None;
                    let _ = req.reply.send(Err(e.to_string()));
                }
            }
        }
    }

    /// Proves the scanner works after a start, a replug, a failure or another program letting it go:
    /// only then does the window show it as ready.
    fn readiness_loop(&self) {
        const POLL: Duration = Duration::from_secs(2);
        const RETRY: Duration = Duration::from_secs(10);
        loop {
            std::thread::sleep(POLL);
            let Some(device) = crate::devices::scanner_to_check() else {
                continue;
            };
            let (tx, rx) = mpsc::channel();
            let request = ScanRequest {
                trigger: CHECK,
                command_id: None,
                reply: tx,
            };
            if self.scans.send(request).is_err() {
                return;
            }
            let outcome = rx
                .recv_timeout(Duration::from_secs(90))
                .unwrap_or_else(|_| Err("the scanner does not answer".into()));
            let failed = outcome.is_err();
            crate::devices::set_error(&device.uid, outcome.err());
            if failed {
                std::thread::sleep(RETRY);
            }
        }
    }

    /// Scans by itself each time the glass gets covered; the sensor is re-found after an unplug.
    fn lid_loop(&self) {
        const POLL: Duration = Duration::from_millis(200);
        const RETRY: Duration = Duration::from_secs(10);
        /// Polls the glass must stay covered before the lamp comes on: about Plustek's own half second
        /// (Camera.ini, FirstDelay). The lid gets closed while the lamp warms up.
        const SETTLED: u32 = 3;
        /// Polls the glass must be seen uncovered before the next covering counts as a new page.
        const ARMED: u32 = 3;
        loop {
            let lid = crate::capture::find_device(&self.cfg.camera)
                .ok()
                .filter(crate::capture::is_plustek)
                .and_then(|info| {
                    crate::plustek::Lid::open(&info.misc())
                        .inspect_err(|e| tracing::debug!("lid sensor did not open: {e:#}"))
                        .ok()
                });
            let Some(lid) = lid else {
                std::thread::sleep(RETRY);
                continue;
            };
            tracing::info!("watching the scanner lid");
            // A lid found closed at start is not a closing: wait to see it open first.
            let (mut armed, mut closed_for, mut open_for, mut last) = (false, 0u32, 0u32, None);
            loop {
                // The scanner's own lamp lights the sensor: a page lying still would look laid anew.
                // Another program at the scanner uses the same registers: its answers come out as ours.
                // A scanner nobody added, or one that was forgotten, must not take anybody's passport.
                if crate::plustek::lamp_blinds_sensor()
                    || crate::devices::scanner_held()
                    || !crate::devices::scanner_paired()
                {
                    (armed, closed_for, open_for, last) = (false, 0, 0, None);
                    std::thread::sleep(POLL);
                    continue;
                }
                let raw = match lid.raw() {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!("lid sensor lost: {e:#}");
                        break;
                    }
                };
                if last != Some(raw) {
                    tracing::debug!(raw = format!("{raw:02x}"), "lid sensor");
                    last = Some(raw);
                }
                let closed = crate::plustek::Lid::is_closed(raw);
                (closed_for, open_for) = if closed {
                    (closed_for + 1, 0)
                } else {
                    (0, open_for + 1)
                };
                armed |= open_for >= ARMED;
                if armed && closed_for == SETTLED {
                    armed = false;
                    tracing::info!("lid closed, scanning");
                    let (tx, rx) = mpsc::channel();
                    let sent = self.scans.send(ScanRequest {
                        trigger: "lid",
                        command_id: None,
                        reply: tx,
                    });
                    if sent.is_ok()
                        && let Ok(Err(e)) = rx.recv_timeout(Duration::from_secs(90))
                    {
                        tracing::warn!("lid scan failed: {e}");
                    }
                    last = None;
                }
                std::thread::sleep(POLL);
            }
            std::thread::sleep(RETRY);
        }
    }

    fn scan_into_queue(
        &self,
        src: &mut dyn FrameSource,
        trigger: &str,
        command_id: Option<u64>,
    ) -> anyhow::Result<String> {
        let img = imaging::capture_still(src, &self.cfg.camera)?;
        let bytes = imaging::encode(&img, &self.cfg.output)?;
        let pending = Pending {
            scan_id: uuid::Uuid::new_v4().to_string(),
            taken_at: Utc::now(),
            trigger: trigger.into(),
            command_id,
            extension: self.cfg.output.format.extension().into(),
            attempts: 0,
            next_at: Utc::now(),
        };
        self.queue.push(&pending, &bytes)?;
        if let Ok(mut h) = self.health.lock() {
            h.last_scan_at = Some(pending.taken_at.to_rfc3339());
        }
        tracing::info!(scan_id = %pending.scan_id, trigger, "scan queued");
        let _ = self.upload_wake.send(());
        Ok(pending.scan_id)
    }

    fn upload_loop(&self, wake: Receiver<()>) {
        loop {
            for item in self.queue.due(Utc::now()) {
                let Ok(bytes) = std::fs::read(self.queue.image_path(&item)) else {
                    tracing::warn!(scan_id = %item.scan_id, "queued image is missing, dropping");
                    self.queue.remove(&item);
                    continue;
                };
                let taken_at = item.taken_at.to_rfc3339();
                let file_name = format!("{}.{}", item.scan_id, item.extension);
                let upload = ScanUpload {
                    scan_id: &item.scan_id,
                    taken_at: &taken_at,
                    trigger: &item.trigger,
                    command_id: item.command_id,
                    file_name: &file_name,
                    bytes,
                    mime: item.mime(),
                };
                match self.api.upload_scan(upload) {
                    Ok(()) => {
                        tracing::info!(scan_id = %item.scan_id, "scan uploaded");
                        self.queue.remove(&item);
                    }
                    Err(ApiError::Rejected { status, body }) => {
                        // A 4xx will not pass on retry; keeping it would block nothing but fill the disk.
                        tracing::error!(scan_id = %item.scan_id, status, %body, "scan rejected by server, dropping");
                        self.queue.remove(&item);
                    }
                    Err(e) => {
                        tracing::warn!(scan_id = %item.scan_id, attempts = item.attempts, "upload failed: {e}");
                        if let Err(e) = self.queue.postpone(&item, Utc::now()) {
                            tracing::error!("cannot postpone queued scan: {e}");
                        }
                    }
                }
            }
            let _ = wake.recv_timeout(Duration::from_secs(30));
        }
    }

    fn command_loop(&self, commands: Receiver<Command>) {
        // Heartbeat and stream may both deliver a command: run each id once.
        let mut seen: VecDeque<u64> = VecDeque::with_capacity(200);
        for cmd in commands {
            if seen.contains(&cmd.id) {
                continue;
            }
            if seen.len() == 200 {
                seen.pop_front();
            }
            seen.push_back(cmd.id);

            if cmd.expires_at <= Utc::now() {
                tracing::info!(id = cmd.id, name = %cmd.name, "command expired, skipped");
                continue;
            }
            tracing::info!(id = cmd.id, name = %cmd.name, "running command");
            self.execute(&cmd);
        }
    }

    fn report(&self, cmd: &Command, ok: bool, result: serde_json::Value) {
        if let Err(e) = self.api.result(cmd.id, ok, &result) {
            tracing::warn!(id = cmd.id, "cannot report command result: {e}");
        }
    }

    fn execute(&self, cmd: &Command) {
        match cmd.name.as_str() {
            "scan" => {
                let uid = cmd.payload.get("device").and_then(|v| v.as_str());
                tracing::info!(command = cmd.id, payload = %cmd.payload, devices = ?crate::devices::report(), "scan requested");
                let device = match crate::devices::ready(
                    crate::devices::catalog::kind::DOCUMENT_SCANNER,
                    uid,
                ) {
                    Ok(d) => d,
                    Err(code) => {
                        return self.report(cmd, false, serde_json::json!({ "error": code }));
                    }
                };
                let (tx, rx) = mpsc::channel();
                let sent = self.scans.send(ScanRequest {
                    trigger: "api",
                    command_id: Some(cmd.id),
                    reply: tx,
                });
                let outcome = match sent {
                    Ok(()) => rx
                        .recv_timeout(Duration::from_secs(90))
                        .unwrap_or_else(|_| Err("scan timed out".into())),
                    Err(_) => Err("camera thread is gone".into()),
                };
                crate::devices::set_error(&device.uid, outcome.as_ref().err().cloned());
                match outcome {
                    Ok(scan_id) => self.report(
                        cmd,
                        true,
                        serde_json::json!({ "scan_id": scan_id, "device": device.uid }),
                    ),
                    Err(e) => {
                        let body = match crate::capture::busy(&e) {
                            Some(holder) => {
                                serde_json::json!({ "error": e, "code": "camera_busy", "busy_with": holder })
                            }
                            None => serde_json::json!({ "error": e }),
                        };
                        self.report(cmd, false, body)
                    }
                }
            }
            "status" => self.report(cmd, true, self.status()),
            "update" => match updater::install_latest() {
                Ok(Some(v)) => {
                    self.report(cmd, true, serde_json::json!({ "updated_to": v }));
                    updater::restart();
                }
                Ok(None) => self.report(
                    cmd,
                    true,
                    serde_json::json!({ "up_to_date": env!("CARGO_PKG_VERSION") }),
                ),
                Err(e) => self.report(cmd, false, serde_json::json!({ "error": e.to_string() })),
            },
            "restart" => {
                self.report(cmd, true, serde_json::json!({}));
                updater::restart();
            }
            other => self.report(
                cmd,
                false,
                serde_json::json!({ "error": format!("unknown command {other}") }),
            ),
        }
    }

    fn deliver(&self, commands: Vec<Command>) {
        for c in commands {
            let _ = self.commands.send(c);
        }
    }

    fn heartbeat_loop(&self) {
        let every = Duration::from_secs(self.cfg.server.heartbeat_minutes * 60);
        loop {
            match self.api.heartbeat(&self.status()) {
                Ok(commands) => {
                    crate::link::server(crate::link::Server::Online);
                    self.deliver(commands)
                }
                Err(ApiError::Unauthorized) => {
                    crate::link::server(crate::link::Server::Revoked);
                    tracing::error!(
                        "heartbeat refused: the agent was revoked or paired again; run `RoomsClient pair <code>`"
                    )
                }
                Err(e) => {
                    crate::link::server(crate::link::Server::Offline(e.to_string()));
                    tracing::warn!("heartbeat failed: {e}")
                }
            }
            std::thread::sleep(every);
        }
    }

    /// Tells the server about the devices whenever their list or a status changes.
    fn devices_loop(&self) {
        let mut sent = None;
        loop {
            let now = crate::devices::version();
            if sent != Some(now) {
                match self.api.devices(&crate::devices::report()) {
                    Ok(()) => sent = Some(now),
                    Err(e) => tracing::warn!("cannot report devices: {e}"),
                }
            }
            std::thread::sleep(Duration::from_secs(if sent == Some(now) { 2 } else { 30 }));
        }
    }

    /// Holds the outgoing command stream; reconnects with a growing pause when it drops.
    fn stream_loop(&self) {
        let mut pause = Duration::from_secs(2);
        loop {
            match self.listen_once() {
                Ok(()) => pause = Duration::from_secs(2),
                Err(ApiError::Unauthorized) => {
                    crate::link::server(crate::link::Server::Revoked);
                    tracing::error!("stream refused: agent is not authorized");
                    pause = Duration::from_secs(300);
                }
                Err(e) => {
                    crate::link::server(crate::link::Server::Offline(e.to_string()));
                    tracing::warn!("command stream dropped: {e}");
                    pause = (pause * 2).min(Duration::from_secs(60));
                }
            }
            std::thread::sleep(pause);
        }
    }

    fn listen_once(&self) -> Result<(), ApiError> {
        let ticket = self.api.stream_ticket()?;
        let res = self.api.open_stream(&ticket)?;
        tracing::info!("command stream connected");
        crate::link::server(crate::link::Server::Online);
        // Anything sent while we were away.
        self.deliver(self.api.commands()?);

        let mut event = String::new();
        let mut data = String::new();
        for line in std::io::BufReader::new(res).lines() {
            let line = line.map_err(|e| ApiError::Temporary(e.to_string()))?;
            if let Some(v) = line.strip_prefix("event:") {
                event = v.trim().to_string();
            } else if let Some(v) = line.strip_prefix("data:") {
                data.push_str(v.trim_start());
            } else if line.is_empty() {
                if let Some(cmd) = parse_command(&event, &data) {
                    self.deliver(vec![cmd]);
                }
                if event == "reconnect" {
                    return Ok(());
                }
                event.clear();
                data.clear();
            }
        }
        Ok(())
    }
}

fn parse_command(event: &str, data: &str) -> Option<Command> {
    if event != "command" {
        return None;
    }
    match serde_json::from_str::<Command>(data) {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::warn!("bad command payload: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_command_events() {
        let data = r#"{"type":"command","id":5,"name":"scan","payload":{},"expires_at":"2026-12-11T10:00:00+00:00"}"#;
        let cmd = parse_command("command", data);
        assert_eq!(cmd.map(|c| (c.id, c.name)), Some((5, "scan".to_string())));
        assert!(parse_command("ready", r#"{"agent_id":"7"}"#).is_none());
        assert!(parse_command("command", "not json").is_none());
    }
}
