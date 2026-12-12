use std::collections::VecDeque;
use std::io::BufRead;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;

use crate::api::{Api, ApiError, Command, ScanUpload};
use crate::capture::{CaptureError, DeviceSource, FakeSource, FrameSource};
use crate::config::Config;
use crate::imaging;
use crate::link::{self, LastScan, ScanState};
use crate::queue::{Pending, Queue};
use crate::supervisor::{self, worker as spawn};
use crate::updater;

/// The trigger of a request that only proves the scanner works: nothing is scanned or sent.
const CHECK: &str = "check";

/// A scan asked of the camera thread; the reply carries the queued scan id.
struct ScanRequest {
    trigger: &'static str,
    command_id: Option<u64>,
    reply: Sender<Result<String, String>>,
}

/// Longer than any real scan: the camera library waits for a frame without a limit of its own.
const HUNG: Duration = Duration::from_secs(60);

/// What the camera thread is at, and whether it may start anything new.
struct CameraWork {
    since: Option<Instant>,
    stopping: bool,
}

static CAMERA: Mutex<CameraWork> = Mutex::new(CameraWork {
    since: None,
    stopping: false,
});

fn camera() -> std::sync::MutexGuard<'static, CameraWork> {
    CAMERA.lock().unwrap_or_else(|e| e.into_inner())
}

/// Before the process ends: lets a scan under way finish, so no page is lost and the lamp goes off.
pub fn stop_camera() {
    camera().stopping = true;
    let until = Instant::now() + HUNG;
    while camera().since.is_some() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The process did not end after all.
pub fn resume_camera() {
    camera().stopping = false;
}

#[derive(Debug, thiserror::Error)]
enum ScanError {
    #[error(transparent)]
    Camera(#[from] CaptureError),
    /// The page was read but could not be kept; nothing is wrong with the camera.
    #[error("cannot save the scan: {0:#}")]
    Store(anyhow::Error),
}

#[derive(Default)]
struct Health {
    camera: String,
    last_scan_at: Option<String>,
}

/// The running agent: one thread per job, joined by channels so the camera has a single owner.
pub struct Agent {
    cfg: &'static Config,
    api: Api,
    queue: Arc<Queue>,
    property_id: u64,
    started: Instant,
    health: Arc<Mutex<Health>>,
    scans: Sender<ScanRequest>,
    commands: Sender<Command>,
    upload_wake: Sender<()>,
}

pub fn run(
    cfg: &'static Config,
    api: Api,
    property_id: u64,
    fake_camera: Option<PathBuf>,
) -> anyhow::Result<()> {
    start(cfg, api, property_id, fake_camera)?;
    loop {
        std::thread::park();
    }
}

/// Starts every agent thread and returns; they live as long as the process.
pub fn start(
    cfg: &'static Config,
    api: Api,
    property_id: u64,
    fake_camera: Option<PathBuf>,
) -> anyhow::Result<()> {
    let queue = Arc::new(Queue::open(&cfg.server.queue_dir, cfg.server.max_queue)?);
    queue.settle(Some(property_id));
    let health = Arc::new(Mutex::new(Health {
        camera: "not opened".into(),
        ..Health::default()
    }));

    let fake_given = fake_camera.is_some();
    let (scan_tx, scan_rx) = mpsc::channel();
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (wake_tx, wake_rx) = mpsc::channel();

    let agent = Arc::new(Agent {
        cfg,
        api,
        queue,
        property_id,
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
    spawn("camera-watch", {
        let agent = agent.clone();
        move || agent.watch_camera()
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
        let agent = agent.clone();
        move || crate::remote_log::ship(&agent.api)
    })?;
    spawn("heartbeat", move || agent.heartbeat_loop())?;
    Ok(())
}

/// Sends one queued scan. Ok: the server has it or never will take it, the queue may forget it.
pub fn send_queued(api: &Api, queue: &Queue, item: &Pending) -> Result<(), ApiError> {
    let bytes = match std::fs::read(queue.image_path(item)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(scan_id = %item.scan_id, "queued image is missing, dropping");
            link::scan_state(&item.scan_id, ScanState::Failed);
            return Ok(());
        }
        // Locked by an antivirus or a disk in trouble: the scan may still be there later.
        Err(e) => {
            return Err(ApiError::Temporary(format!("cannot read the image: {e}")));
        }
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
    match api.upload_scan(upload) {
        Ok(()) => {
            tracing::info!(scan_id = %item.scan_id, "scan uploaded");
            link::scan_state(&item.scan_id, ScanState::Sent);
            Ok(())
        }
        // About this very file: the same bytes will never pass. Any other 4xx may be a proxy or a server
        // between releases, and a passport is not thrown away for that.
        Err(ApiError::Rejected { status, body }) if matches!(status, 413 | 415 | 422) => {
            tracing::error!(scan_id = %item.scan_id, status, %body, "scan rejected by server, dropping");
            link::scan_state(&item.scan_id, ScanState::Rejected);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

impl Agent {
    fn set_camera(&self, state: impl Into<String>) {
        let state = state.into();
        link::update(|l| l.camera = state.clone());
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
        link::update(|l| l.queue = queued);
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
            loop {
                let mut work = camera();
                if !work.stopping {
                    work.since = Some(Instant::now());
                    break;
                }
                drop(work);
                std::thread::sleep(Duration::from_millis(100));
            }
            let outcome = self.serve_camera(&mut source, &req, fake.as_deref());
            camera().since = None;
            if let Err(e) = &outcome
                && req.trigger != CHECK
            {
                link::update(|l| {
                    l.last_scan = Some(LastScan {
                        at: link::now(),
                        scan_id: String::new(),
                        state: ScanState::Failed,
                        error: Some(e.clone()),
                    })
                });
            }
            let _ = req.reply.send(outcome);
        }
    }

    /// A frame that never comes holds the camera thread for good; only a new process gets the scanner back.
    fn watch_camera(&self) {
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let since = camera().since;
            if since.is_some_and(|at| at.elapsed() > HUNG) {
                supervisor::fail("the scanner's camera hangs");
            }
        }
    }

    fn serve_camera(
        &self,
        source: &mut Option<Box<dyn FrameSource>>,
        req: &ScanRequest,
        fake: Option<&std::path::Path>,
    ) -> Result<String, String> {
        let scan = req.trigger != CHECK;
        if scan && self.queue.is_full() {
            // Before the lamp: the person must not think the page was taken.
            return Err("cannot save the scan: upload queue is full".into());
        }
        let src = match source {
            Some(s) => s,
            None => {
                let opened: Result<Box<dyn FrameSource>, CaptureError> = match fake {
                    Some(dir) => FakeSource::open(dir).map(|s| Box::new(s) as Box<dyn FrameSource>),
                    None => DeviceSource::open(&self.cfg.camera)
                        .map(|s| Box::new(s) as Box<dyn FrameSource>),
                };
                match opened {
                    Ok(s) => {
                        self.set_camera("ok");
                        source.insert(s)
                    }
                    Err(e) => {
                        tracing::warn!("camera did not open: {e}");
                        self.set_camera(format!("error: {e}"));
                        crate::devices::set_scanner_ready(false);
                        return Err(e.to_string());
                    }
                }
            }
        };
        let outcome = if scan {
            self.scan_into_queue(src.as_mut(), req.trigger, req.command_id)
        } else {
            src.check()
                .map(|()| String::new())
                .map_err(ScanError::Camera)
        };
        let camera_works = !matches!(outcome, Err(ScanError::Camera(_)));
        let may_stay = src.may_stay_open();
        crate::devices::set_scanner_ready(camera_works);
        if !camera_works || !may_stay {
            *source = None;
        }
        match &outcome {
            Err(e) if !camera_works => {
                tracing::warn!("scan failed: {e}");
                self.set_camera(format!("error: {e}"));
            }
            Err(e) => tracing::error!("{e}"),
            Ok(_) => self.set_camera("ok"),
        }
        outcome.map_err(|e| e.to_string())
    }

    /// Proves the scanner works after a start, a replug, a failure or another program letting it go:
    /// only then does the window show it as ready.
    fn readiness_loop(&self) {
        const POLL: Duration = Duration::from_secs(2);
        const RETRY: Duration = Duration::from_secs(10);
        const RETRY_MAX: Duration = Duration::from_secs(5 * 60);
        let mut pause = RETRY;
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
            if !failed {
                pause = RETRY;
                continue;
            }
            // Every failed attempt costs an open camera on Windows: slow down until something changes.
            let (since, plugged) = (Instant::now(), crate::devices::hardware());
            while since.elapsed() < pause && crate::devices::hardware() == plugged {
                std::thread::sleep(POLL);
            }
            pause = if crate::devices::hardware() == plugged {
                (pause * 2).min(RETRY_MAX)
            } else {
                RETRY
            };
        }
    }

    /// Scans by itself each time the glass gets covered; the sensor is re-found after an unplug.
    fn lid_loop(&self) {
        const POLL: Duration = Duration::from_millis(200);
        const RETRY: Duration = Duration::from_secs(10);
        const RETRY_MAX: Duration = Duration::from_secs(5 * 60);
        let mut pause = RETRY;
        /// Polls the glass must stay covered before the lamp comes on: about Plustek's own half second
        /// (Camera.ini, FirstDelay). The lid gets closed while the lamp warms up.
        const SETTLED: u32 = 3;
        /// Polls the glass must be seen uncovered before the next covering counts as a new page.
        const ARMED: u32 = 3;
        loop {
            // Looking for the sensor lists the cameras, which costs memory each time.
            if !crate::devices::scanner_paired() {
                std::thread::sleep(RETRY);
                continue;
            }
            let lid = crate::capture::find_device(&self.cfg.camera)
                .ok()
                .filter(crate::capture::is_plustek)
                .and_then(|info| {
                    crate::plustek::Lid::open(&info.misc())
                        .inspect_err(|e| tracing::debug!("lid sensor did not open: {e:#}"))
                        .ok()
                });
            let Some(lid) = lid else {
                // Every search lists the cameras: slow down until something changes.
                let (since, plugged) = (Instant::now(), crate::devices::hardware());
                while since.elapsed() < pause && crate::devices::hardware() == plugged {
                    std::thread::sleep(Duration::from_secs(2));
                }
                pause = if crate::devices::hardware() == plugged {
                    (pause * 2).min(RETRY_MAX)
                } else {
                    RETRY
                };
                continue;
            };
            pause = RETRY;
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
                    // Removed from the hotel: there is nobody to scan passports for.
                    || link::revoked()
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
    ) -> Result<String, ScanError> {
        let img = imaging::capture_still(src, &self.cfg.camera)?;
        let bytes = imaging::encode(&img, &self.cfg.output).map_err(ScanError::Store)?;
        let pending = Pending {
            scan_id: uuid::Uuid::new_v4().to_string(),
            taken_at: link::now(),
            trigger: trigger.into(),
            command_id,
            property_id: Some(self.property_id),
            extension: self.cfg.output.format.extension().into(),
            attempts: 0,
            next_at: Utc::now(),
        };
        self.queue
            .push(&pending, &bytes)
            .map_err(ScanError::Store)?;
        // Only now is the page really taken.
        src.done();
        if let Ok(mut h) = self.health.lock() {
            h.last_scan_at = Some(pending.taken_at.to_rfc3339());
        }
        let queued = self.queue.len();
        link::update(|l| {
            l.queue = queued;
            l.last_scan = Some(LastScan {
                at: pending.taken_at,
                scan_id: pending.scan_id.clone(),
                state: ScanState::Waiting,
                error: None,
            });
        });
        tracing::info!(scan_id = %pending.scan_id, trigger, "scan queued");
        let _ = self.upload_wake.send(());
        Ok(pending.scan_id)
    }

    fn upload_loop(&self, wake: Receiver<()>) {
        loop {
            // Looked up anew after each one, so a scan just taken does not wait for the whole backlog.
            while let Some(item) = self.queue.due(Utc::now()).into_iter().next() {
                match send_queued(&self.api, &self.queue, &item) {
                    // A file that will not go is tried again later, not over and over.
                    Ok(()) => {
                        if !self.queue.remove(&item)
                            && self.queue.postpone(item, Utc::now()).is_err()
                        {
                            break;
                        }
                    }
                    Err(ApiError::Busy(wait)) => {
                        tracing::warn!(wait_s = wait.as_secs(), "server is busy, uploads wait");
                        std::thread::sleep(wait);
                    }
                    Err(e) if Queue::is_stale(&item, link::now()) => {
                        tracing::error!(scan_id = %item.scan_id, attempts = item.attempts, "scan could not be sent for days, deleting: {e}");
                        link::scan_state(&item.scan_id, ScanState::Failed);
                        if !self.queue.remove(&item) {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(scan_id = %item.scan_id, attempts = item.attempts, "upload failed: {e}");
                        if let Err(e) = self.queue.postpone(item, Utc::now()) {
                            tracing::error!("cannot postpone queued scan: {e}");
                            break;
                        }
                    }
                }
                let queued = self.queue.len();
                link::update(|l| l.queue = queued);
            }
            let pause = self
                .queue
                .next_due()
                .and_then(|at| (at - Utc::now()).to_std().ok())
                .map_or(Duration::from_secs(30), |d| {
                    d.clamp(Duration::from_secs(1), Duration::from_secs(30))
                });
            let _ = wake.recv_timeout(pause);
        }
    }

    /// The server answered: whatever waits in the queue goes now, not when its pause is over.
    fn online(&self) {
        if link::server(link::Server::Online) {
            self.queue.hurry(Utc::now());
            let _ = self.upload_wake.send(());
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

            if cmd.expires_at <= link::now() {
                tracing::warn!(id = cmd.id, name = %cmd.name, "command expired, skipped");
                self.report(
                    &cmd,
                    false,
                    serde_json::json!({ "error": "command expired", "code": "expired" }),
                );
                continue;
            }
            tracing::info!(id = cmd.id, name = %cmd.name, "running command");
            self.execute(&cmd);
        }
    }

    /// True when the server has the answer.
    fn report(&self, cmd: &Command, ok: bool, result: serde_json::Value) -> bool {
        self.api
            .result(cmd.id, ok, &result)
            .inspect_err(|e| tracing::warn!(id = cmd.id, "cannot report command result: {e}"))
            .is_ok()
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
                        self.report(cmd, false, serde_json::json!({ "error": code }));
                        return;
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
                    Ok(scan_id) => {
                        self.report(
                            cmd,
                            true,
                            serde_json::json!({ "scan_id": scan_id, "device": device.uid }),
                        );
                    }
                    Err(e) => {
                        let body = match crate::capture::busy(&e) {
                            Some(holder) => {
                                serde_json::json!({ "error": e, "code": "camera_busy", "busy_with": holder })
                            }
                            None => serde_json::json!({ "error": e }),
                        };
                        self.report(cmd, false, body);
                    }
                }
            }
            "status" => {
                self.report(cmd, true, self.status());
            }
            "update" => match updater::install_latest() {
                Ok(Some(v)) => {
                    self.report(cmd, true, serde_json::json!({ "updated_to": v }));
                    supervisor::restart("update command", false);
                }
                Ok(None) => {
                    let body = serde_json::json!({ "up_to_date": env!("CARGO_PKG_VERSION") });
                    self.report(cmd, true, body);
                }
                Err(e) => {
                    self.report(cmd, false, serde_json::json!({ "error": e.to_string() }));
                }
            },
            "restart" => {
                // Unanswered, the command would come again after the restart, and again.
                if self.report(cmd, true, serde_json::json!({})) {
                    supervisor::restart("command", false);
                }
            }
            other => {
                let body = serde_json::json!({ "error": format!("unknown command {other}") });
                self.report(cmd, false, body);
            }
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
            // A single miss must not show "offline" until the next regular beat.
            let mut pause = every;
            match self.api.heartbeat(&self.status()) {
                Ok(commands) => {
                    self.online();
                    self.deliver(commands)
                }
                Err(ApiError::Unauthorized) => {
                    link::server(link::Server::Revoked);
                    tracing::error!(
                        "heartbeat refused: the agent was revoked or paired again; run `RoomsClient pair <code>`"
                    )
                }
                Err(e) => {
                    link::server(link::Server::Offline(e.to_string()));
                    tracing::warn!("heartbeat failed: {e}");
                    pause = every.min(Duration::from_secs(30));
                }
            }
            std::thread::sleep(pause);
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
            let started = Instant::now();
            match self.listen_once() {
                Ok(()) => pause = Duration::from_secs(2),
                Err(ApiError::Unauthorized) => {
                    link::server(link::Server::Revoked);
                    tracing::error!("stream refused: agent is not authorized");
                    pause = Duration::from_secs(300);
                }
                Err(e) => {
                    link::server(link::Server::Offline(e.to_string()));
                    tracing::warn!("command stream dropped: {e}");
                    // A stream that had been working for a while is not a server that does not answer.
                    let before = if started.elapsed() > Duration::from_secs(60) {
                        Duration::from_secs(1)
                    } else {
                        pause
                    };
                    pause = (before * 2).min(Duration::from_secs(60));
                }
            }
            std::thread::sleep(pause);
        }
    }

    fn listen_once(&self) -> Result<(), ApiError> {
        let ticket = self.api.stream_ticket()?;
        let res = self.api.open_stream(&ticket)?;
        tracing::info!("command stream connected");
        self.online();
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
