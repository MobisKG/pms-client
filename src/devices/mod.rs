//! RoomsClient as a gateway: the devices it can drive, the ones this desk paired, and how each is doing.
//!
//! Discovery is by USB ids against the catalog; a driver per model then says whether the OS can talk to it.
//! Paired devices are remembered on disk, so one unplugged shows as disconnected rather than vanishing.
pub mod catalog;
mod registry;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;

pub use catalog::Model;
pub use registry::Remembered;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Connected,
    Disconnected,
    /// Plugged in, but the OS has no driver for it: the window offers the vendor's download.
    NeedsDriver,
    Error,
}

/// A device seen on this computer right now.
#[derive(Debug, Clone)]
pub struct Seen {
    pub model: &'static Model,
    pub key: String,
    pub driver_ok: bool,
}

/// One row of the window and of the report to the server.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceView {
    pub uid: String,
    pub kind: &'static str,
    pub model: &'static str,
    pub name: String,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Another program on this computer that holds the device; the server gets it in `error`.
    #[serde(skip)]
    pub busy_with: Option<String>,
    /// Proven able to work right now, not merely plugged in.
    #[serde(skip)]
    pub ready: bool,
    #[serde(skip)]
    pub paired: bool,
    #[serde(skip)]
    pub download: Option<&'static str>,
    #[serde(skip)]
    pub key: String,
}

#[derive(Default)]
struct State {
    remembered: Vec<Remembered>,
    seen: Vec<Seen>,
    /// Errors reported by drivers at work (a scan that failed), by uid, with when they happened.
    errors: HashMap<String, (String, std::time::Instant)>,
    /// The program holding the scanner's camera, as of the last look.
    holder: Option<String>,
    /// The scanner gave a frame and nothing went wrong since.
    scanner_ready: bool,
    version: u64,
    /// Grows when something was plugged, unplugged, or another program took or freed the scanner.
    hardware: u64,
}

const ERROR_HOLDS: Duration = Duration::from_secs(5 * 60);

static STATE: Mutex<Option<State>> = Mutex::new(None);
static FILE: Mutex<Option<PathBuf>> = Mutex::new(None);
static FAKE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(State::default))
}

/// Loads the paired devices and starts watching the hardware.
pub fn start(file: PathBuf, fake_camera: bool) {
    FAKE.store(fake_camera, std::sync::atomic::Ordering::Relaxed);
    let (remembered, fresh) = registry::load(&file);
    *FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
    with(|s| s.remembered = remembered);
    refresh();
    // Installs from before the gateway had no list: the scanner they used keeps working without a click.
    if fresh {
        let scanners: Vec<Seen> = with(|s| {
            s.seen
                .iter()
                .filter(|d| d.model.kind == catalog::kind::DOCUMENT_SCANNER)
                .cloned()
                .collect()
        });
        for d in scanners {
            pair(d.model.id, &d.key);
        }
    }
    let started = crate::supervisor::worker("devices", || {
        loop {
            std::thread::sleep(Duration::from_secs(3));
            refresh();
        }
    });
    if let Err(e) = started {
        tracing::error!("cannot watch the devices: {e}");
    }
}

fn refresh() {
    let (mut seen, cameras) = discover();
    let is_scanner = |d: &Seen| d.model.kind == catalog::kind::DOCUMENT_SCANNER;
    // Only a real scanner has a camera that another program can hold.
    let holder = seen
        .iter()
        .any(is_scanner)
        .then(|| crate::holder::current(cameras == Some(1)))
        .flatten();
    if FAKE.load(std::sync::atomic::Ordering::Relaxed) {
        seen.push(Seen {
            model: &catalog::FAKE_SCANNER,
            key: "fake".into(),
            driver_ok: true,
        });
    }
    let scanner_here = seen.iter().any(is_scanner);
    let changed = with(|s| {
        let before = keys(&s.seen);
        let after = keys(&seen);
        // An error is about one attempt: it goes once the device was replugged or after a while, so it never
        // locks the device out of the very scan that would show it works again.
        let errors = s.errors.len();
        let remembered = &s.remembered;
        s.errors.retain(|uid, (_, at)| {
            let present = remembered
                .iter()
                .find(|r| &r.uid == uid)
                .is_some_and(|r| seen.iter().any(|d| d.model.id == r.model && d.key == r.key));
            present && at.elapsed() < ERROR_HOLDS
        });
        let cleared = errors != s.errors.len();
        s.seen = seen;
        let taken = s.holder != holder;
        if taken {
            match &holder {
                Some(p) => tracing::warn!("the scanner is held by another program: {p}"),
                None => tracing::info!("the scanner is free again"),
            }
            // Whatever failed meanwhile failed because of that program.
            s.errors.clear();
        }
        s.holder = holder;
        if s.holder.is_some() || !scanner_here || before != after {
            s.scanner_ready = false;
        }
        if before != after || taken {
            s.hardware += 1;
        }
        before != after || cleared || taken
    });
    if changed {
        bump();
    }
}

fn keys(seen: &[Seen]) -> Vec<(String, String, bool)> {
    let mut k: Vec<_> = seen
        .iter()
        .map(|d| (d.model.id.to_string(), d.key.clone(), d.driver_ok))
        .collect();
    k.sort();
    k
}

fn bump() {
    with(|s| s.version += 1);
    crate::link::update(|_| {});
}

/// Changes whenever anything the server or the window should know about changed.
pub fn version() -> u64 {
    with(|s| s.version)
}

pub fn hardware() -> u64 {
    with(|s| s.hardware)
}

/// USB devices that match the catalog, with whether the OS has a driver bound to them.
/// With how many cameras the computer has, when known.
fn discover() -> (Vec<Seen>, Option<usize>) {
    use nusb::MaybeFuture;
    let Ok(list) = nusb::list_devices().wait() else {
        return (Vec::new(), None);
    };
    let list: Vec<nusb::DeviceInfo> = list.collect();
    let plugged: Vec<String> = list.iter().map(|d| format!("{:?}", d.id())).collect();
    let matched: Vec<(nusb::DeviceInfo, &'static Model)> = list
        .into_iter()
        .filter_map(|info| catalog::by_usb(info.vendor_id(), info.product_id()).map(|m| (info, m)))
        .collect();
    // Listing cameras is not free on Windows: only when one of ours is plugged in.
    let cameras = if matched.is_empty() {
        None
    } else {
        camera_names(plugged, &matched)
    };
    let count = cameras.as_ref().map(Vec::len);
    let seen = matched
        .into_iter()
        .map(|(info, model)| {
            let key = info
                .serial_number()
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("{:04x}:{:04x}", model.vid, model.pid));
            let driver_ok = driver_ok(model, &info, &cameras);
            Seen {
                model,
                key,
                driver_ok,
            }
        })
        .collect();
    (seen, count)
}

/// For a camera-class device: is it among the cameras the OS offers? Elsewhere: is any driver bound?
fn driver_ok(model: &Model, info: &nusb::DeviceInfo, cameras: &Option<Vec<String>>) -> bool {
    #[cfg(windows)]
    if info.driver().is_none() {
        return false;
    }
    let _ = info;
    if model.kind == catalog::kind::DOCUMENT_SCANNER {
        // Windows and Linux name the ids in hex, macOS in decimal.
        let (hex, dec) = (format!("{:04x}", model.pid), model.pid.to_string());
        return cameras
            .as_ref()
            // The camera list failed to come: not a reason to tell people to install anything.
            .is_none_or(|names| names.iter().any(|n| n.contains(&hex) || n.contains(&dec)));
    }
    true
}

/// The cameras found last, for which USB devices, and when.
struct Cameras {
    plugged: Vec<String>,
    names: Option<Vec<String>>,
    since: std::time::Instant,
    asked: std::time::Instant,
}

static CAMERAS: Mutex<Option<Cameras>> = Mutex::new(None);

/// Camera descriptions, lowercased, as the capture backend lists them (they carry VID/PID). Every listing leaks a
/// little in the camera library, so it is asked again only when the USB devices change. A camera may show up
/// moments after its USB device, or once a driver is installed: hence the retries.
fn camera_names(
    plugged: Vec<String>,
    ours: &[(nusb::DeviceInfo, &'static Model)],
) -> Option<Vec<String>> {
    const SETTLING: Duration = Duration::from_secs(30);
    const CONTROL: Duration = Duration::from_secs(5 * 60);
    /// While one of our devices has no camera: someone may be installing its driver.
    const MISSING: Duration = Duration::from_secs(15);
    let mut cache = CAMERAS.lock().unwrap_or_else(|e| e.into_inner());
    let same = cache.as_ref().filter(|c| c.plugged == plugged);
    if let Some(c) = same
        && c.since.elapsed() >= SETTLING
        && c.asked.elapsed()
            < if c.names.is_some() && ours.iter().all(|(i, m)| driver_ok(m, i, &c.names)) {
                CONTROL
            } else {
                MISSING
            }
    {
        return c.names.clone();
    }
    let now = std::time::Instant::now();
    let since = same.map_or(now, |c| c.since);
    let names: Option<Vec<String>> = crate::capture::list_devices().ok().map(|list| {
        list.iter()
            .map(|c| format!("{} {} {}", c.human_name(), c.description(), c.misc()).to_lowercase())
            .collect()
    });
    *cache = Some(Cameras {
        plugged,
        names: names.clone(),
        since,
        asked: now,
    });
    names
}

/// Every device the window should list: paired ones (seen or not) and unpaired ones plugged in.
pub fn list() -> Vec<DeviceView> {
    with(|s| {
        let mut out: Vec<DeviceView> = s
            .remembered
            .iter()
            .filter_map(|r| {
                let model = catalog::by_id(&r.model)?;
                let seen = s
                    .seen
                    .iter()
                    .find(|d| d.model.id == r.model && d.key == r.key);
                let busy_with = s
                    .holder
                    .as_ref()
                    .filter(|_| r.model != catalog::FAKE_SCANNER.id)
                    .filter(|_| model.kind == catalog::kind::DOCUMENT_SCANNER && seen.is_some())
                    .cloned();
                let error = busy_with
                    .as_ref()
                    .map(|p| format!("busy: held by {p}"))
                    .or_else(|| s.errors.get(&r.uid).map(|(e, _)| e.clone()));
                let status = match seen {
                    None => Status::Disconnected,
                    Some(d) if !d.driver_ok => Status::NeedsDriver,
                    Some(_) if error.is_some() => Status::Error,
                    Some(_) => Status::Connected,
                };
                Some(DeviceView {
                    uid: r.uid.clone(),
                    kind: model.kind,
                    model: model.id,
                    name: r.name.clone(),
                    status,
                    error,
                    busy_with,
                    ready: status == Status::Connected
                        && (model.kind != catalog::kind::DOCUMENT_SCANNER || s.scanner_ready),
                    paired: true,
                    download: model.download(),
                    key: r.key.clone(),
                })
            })
            .collect();
        for d in &s.seen {
            if s.remembered
                .iter()
                .any(|r| r.model == d.model.id && r.key == d.key)
            {
                continue;
            }
            out.push(DeviceView {
                uid: String::new(),
                kind: d.model.kind,
                model: d.model.id,
                name: d.model.name.to_string(),
                status: if d.driver_ok {
                    Status::Connected
                } else {
                    Status::NeedsDriver
                },
                error: None,
                busy_with: None,
                ready: false,
                paired: false,
                download: d.model.download(),
                key: d.key.clone(),
            });
        }
        out
    })
}

/// The camera thread tells how the scanner's last check or scan went.
pub fn set_scanner_ready(ready: bool) {
    let changed = with(|s| {
        // It works now, whatever the last check or scan said.
        let errors = s.errors.len();
        if ready {
            let remembered = &s.remembered;
            s.errors.retain(|uid, _| {
                !remembered.iter().any(|r| {
                    &r.uid == uid
                        && catalog::by_id(&r.model)
                            .is_some_and(|m| m.kind == catalog::kind::DOCUMENT_SCANNER)
                })
            });
        }
        let cleared = errors != s.errors.len();
        std::mem::replace(&mut s.scanner_ready, ready) != ready || cleared
    });
    if changed {
        tracing::info!(ready, "scanner readiness");
        bump();
    }
}

/// The paired scanner that is plugged in and free but not proven to work yet.
pub fn scanner_to_check() -> Option<DeviceView> {
    report().into_iter().find(|d| {
        d.kind == catalog::kind::DOCUMENT_SCANNER
            && !d.ready
            && d.busy_with.is_none()
            && matches!(d.status, Status::Connected | Status::Error)
    })
}

/// True when a real scanner added on this computer is plugged in.
pub fn scanner_paired() -> bool {
    with(|s| {
        s.seen.iter().any(|d| {
            d.model.kind == catalog::kind::DOCUMENT_SCANNER
                && d.model.id != catalog::FAKE_SCANNER.id
                && s.remembered
                    .iter()
                    .any(|r| r.model == d.model.id && r.key == d.key)
        })
    })
}

/// True while another program holds the scanner.
pub fn scanner_held() -> bool {
    with(|s| s.holder.is_some())
}

/// What the server keeps: the paired devices only.
pub fn report() -> Vec<DeviceView> {
    list().into_iter().filter(|d| d.paired).collect()
}

/// Remembers a device plugged in now; from then on it is listed even when unplugged.
pub fn pair(model: &str, key: &str) {
    let Some(m) = catalog::by_id(model) else {
        return;
    };
    let saved = with(|s| {
        if s.remembered
            .iter()
            .any(|r| r.model == model && r.key == key)
        {
            return None;
        }
        s.remembered.push(Remembered::new(m, key));
        Some(s.remembered.clone())
    });
    if let Some(list) = saved {
        save(&list);
        bump();
    }
}

pub fn forget(uid: &str) {
    let list = with(|s| {
        s.remembered.retain(|r| r.uid != uid);
        s.errors.remove(uid);
        s.remembered.clone()
    });
    save(&list);
    bump();
}

fn save(list: &[Remembered]) {
    if let Some(file) = FILE.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
        && let Err(e) = registry::save(file, list)
    {
        tracing::error!("cannot save paired devices: {e:#}");
    }
}

/// A driver at work reports how it went: an error shows on the device until the next success.
pub fn set_error(uid: &str, error: Option<String>) {
    let changed = with(|s| match error {
        Some(e) => {
            let new = s.errors.get(uid).is_none_or(|(old, _)| *old != e);
            s.errors
                .insert(uid.to_string(), (e, std::time::Instant::now()));
            new
        }
        None => s.errors.remove(uid).is_some(),
    });
    if changed {
        bump();
    }
}

/// The paired device a command is for: by uid when the server names one, else the only one of the kind.
pub fn ready(kind: &str, uid: Option<&str>) -> Result<DeviceView, &'static str> {
    let mut of_kind = report().into_iter().filter(|d| d.kind == kind);
    let device = match uid {
        Some(uid) => of_kind.find(|d| d.uid == uid),
        // The one that can work now, if there are several.
        None => of_kind.min_by_key(|d| {
            [
                Status::Connected,
                Status::Error,
                Status::NeedsDriver,
                Status::Disconnected,
            ]
            .iter()
            .position(|s| *s == d.status)
        }),
    }
    .ok_or("device_not_paired")?;
    match device.status {
        Status::Disconnected => Err("device_disconnected"),
        Status::NeedsDriver => Err("driver_missing"),
        _ => Ok(device),
    }
}
