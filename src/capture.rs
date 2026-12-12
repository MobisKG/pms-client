use std::path::{Path, PathBuf};

use image::RgbImage;
use nokhwa::Camera;
use nokhwa::pixel_format::RgbFormat;
use nokhwa::utils::{
    ApiBackend, CameraFormat, CameraIndex, CameraInfo, ControlValueSetter, KnownCameraControl,
    RequestedFormat, RequestedFormatType, Resolution,
};

use crate::config::{CameraConfig, parse_resolution};

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("scanner not found (vid {vid}, pid {pid}, name {name:?})")]
    NotFound {
        vid: String,
        pid: String,
        name: String,
    },
    #[error("camera error: {0}")]
    Camera(#[from] nokhwa::NokhwaError),
    #[error("the lamp does not answer: {0}")]
    Lamp(String),
    #[error("fake camera: {0}")]
    Fake(String),
}

/// Hidden behind a trait so the detector and imaging run on recorded frames without a device.
pub trait FrameSource {
    fn frame(&mut self) -> Result<RgbImage, CaptureError>;
    fn describe(&self) -> String;
    /// Scanner lamp around one capture; sources without one ignore it.
    fn lamp(&mut self, _on: bool) -> Result<(), CaptureError> {
        Ok(())
    }
    /// Tells the person at the desk the page is taken.
    fn done(&mut self) {}
    /// Proof that a scan would work now: a frame comes, and whatever else the source needs answers.
    fn check(&mut self) -> Result<(), CaptureError> {
        self.frame().map(|_| ())
    }
    /// False when an idle open source must be closed after each scan.
    fn may_stay_open(&self) -> bool {
        true
    }
}

pub fn backend() -> ApiBackend {
    nokhwa::native_api_backend().unwrap_or(ApiBackend::Auto)
}

/// macOS needs explicit camera permission before any query.
pub fn init() {
    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = std::sync::mpsc::channel();
        nokhwa::nokhwa_initialize(move |granted| {
            let _ = tx.send(granted);
        });
        match rx.recv_timeout(std::time::Duration::from_secs(30)) {
            Ok(true) => {}
            _ => tracing::warn!("camera permission was not granted"),
        }
    }
}

pub fn list_devices() -> Result<Vec<CameraInfo>, CaptureError> {
    // Our threads never end, and without a pool of its own each listing would leave its Apple objects behind.
    #[cfg(target_os = "macos")]
    let found = objc2::rc::autoreleasepool(|_| nokhwa::query(backend()))?;
    #[cfg(not(target_os = "macos"))]
    let found = nokhwa::query(backend())?;
    #[cfg(target_os = "linux")]
    let found = found.into_iter().filter_map(with_usb_ids).collect();
    Ok(found)
}

/// nokhwa says nothing about the device behind /dev/videoN: adds the node and the USB ids, written as Windows
/// writes them, and drops the extra nodes a camera has for metadata.
#[cfg(target_os = "linux")]
fn with_usb_ids(info: CameraInfo) -> Option<CameraInfo> {
    let CameraIndex::Index(n) = info.index() else {
        return Some(info);
    };
    let sys = PathBuf::from(format!("/sys/class/video4linux/video{n}"));
    let read = |p: &str| std::fs::read_to_string(sys.join(p)).map(|s| s.trim().to_string());
    if read("index").is_ok_and(|i| i != "0") {
        return None;
    }
    // "device" is the USB interface, the ids are one level up.
    let ids = match (read("device/../idVendor"), read("device/../idProduct")) {
        (Ok(vid), Ok(pid)) => format!(" vid_{vid}&pid_{pid}"),
        _ => String::new(),
    };
    Some(CameraInfo::new(
        &info.human_name(),
        info.description(),
        &format!("/dev/video{n}{ids}"),
        info.index().clone(),
    ))
}

/// Matches by VID/PID in the device path (hex on Windows/Linux, decimal on macOS), then by name.
pub fn find_device(cfg: &CameraConfig) -> Result<CameraInfo, CaptureError> {
    let devices = list_devices()?;
    for d in &devices {
        tracing::debug!(index = %d.index(), name = %d.human_name(), description = %d.description(), misc = %d.misc(), "camera seen");
    }
    let vid = cfg.vid.to_ascii_lowercase();
    let pid = cfg.pid.to_ascii_lowercase();
    let dec = |h: &str| u32::from_str_radix(h, 16).ok().map(|v| v.to_string());
    let (vid_dec, pid_dec) = (dec(&vid), dec(&pid));

    let by_id = devices.iter().find(|d| {
        let hay =
            format!("{} {} {}", d.human_name(), d.description(), d.misc()).to_ascii_lowercase();
        let hex = hay.contains(&format!("vid_{vid}")) && hay.contains(&format!("pid_{pid}"))
            || hay.contains(&format!("{vid}:{pid}"));
        let decimal = match (&vid_dec, &pid_dec) {
            (Some(v), Some(p)) => {
                hay.contains(&format!("vendorid_{v}")) && hay.contains(&format!("productid_{p}"))
            }
            _ => false,
        };
        hex || decimal
    });
    let by_name = || {
        devices
            .iter()
            .find(|d| !cfg.match_name.is_empty() && d.human_name().contains(&cfg.match_name))
    };
    by_id
        .or_else(by_name)
        .cloned()
        .ok_or_else(|| CaptureError::NotFound {
            vid: cfg.vid.clone(),
            pid: cfg.pid.clone(),
            name: cfg.match_name.clone(),
        })
}

pub fn open_camera(index: CameraIndex, resolution: &str) -> Result<Camera, CaptureError> {
    let requested = match parse_resolution(resolution).ok().flatten() {
        Some((w, h)) => RequestedFormatType::HighestResolution(Resolution::new(w, h)),
        None => RequestedFormatType::AbsoluteHighestResolution,
    };
    let mut cam = Camera::with_backend(
        index,
        RequestedFormat::new::<RgbFormat>(requested),
        backend(),
    )?;
    prefer_uncompressed(&mut cam);
    if let Ok(all) = cam.compatible_camera_formats() {
        let list: Vec<String> = all.iter().map(|f| f.to_string()).collect();
        tracing::debug!(formats = ?list, "formats the camera offers");
    }
    tracing::debug!(requested = resolution, chosen = %cam.camera_format(), "camera format");
    Ok(cam)
}

/// At the same max resolution, YUY2/NV12 beats MJPEG for quality.
/// Settles on a format the camera really lists, at the chosen size: uncompressed if it has one, at its fastest rate.
/// nokhwa may pick a frame rate the device does not offer (2048x1536@1 on a Plustek X50 that only does @4), and
/// Media Foundation then refuses to start the stream (0xC00D3704).
fn prefer_uncompressed(cam: &mut Camera) {
    let current = cam.camera_format();
    let Ok(formats) = cam.compatible_camera_formats() else {
        return;
    };
    let same_size = || {
        formats
            .iter()
            .filter(|f| f.resolution() == current.resolution())
    };
    let best = same_size()
        .filter(|f| f.format() != nokhwa::utils::FrameFormat::MJPEG)
        .max_by_key(|f| f.frame_rate())
        .or_else(|| same_size().max_by_key(|f| f.frame_rate()))
        .copied();
    let Some(fmt) = best else { return };
    if fmt == current {
        return;
    }
    if let Err(e) = cam.set_camera_requset(RequestedFormat::new::<RgbFormat>(
        RequestedFormatType::Exact(fmt),
    )) {
        tracing::warn!("cannot switch to {fmt}: {e}");
    }
}

pub fn sorted_formats(cam: &mut Camera) -> Vec<CameraFormat> {
    let mut formats = cam.compatible_camera_formats().unwrap_or_default();
    formats.sort_by_key(|f| {
        (
            std::cmp::Reverse(f.width() * f.height()),
            f.format(),
            std::cmp::Reverse(f.frame_rate()),
        )
    });
    formats.dedup();
    formats
}

pub struct DeviceSource {
    cam: std::mem::ManuallyDrop<Camera>,
    name: String,
    /// Device path of a Plustek scanner, whose lamp is switched per scan.
    lamp: Option<String>,
    beep: bool,
}

impl DeviceSource {
    pub fn open(cfg: &CameraConfig) -> Result<Self, CaptureError> {
        let info = find_device(cfg)?;
        tracing::debug!(device = %info.human_name(), misc = %info.misc(), "opening camera");
        let mut cam = open_camera(info.index().clone(), &cfg.resolution)
            .inspect_err(|e| tracing::warn!("open failed: {e:?}"))?;
        let plustek = is_plustek(&info);
        if plustek {
            #[cfg(not(target_os = "macos"))]
            apply_plustek_controls(&mut cam);
            #[cfg(target_os = "macos")]
            if let Err(e) = crate::plustek::set_iris(&info.misc(), PLUSTEK_IRIS) {
                tracing::warn!("cannot set the scanner's exposure: {e:#}");
            }
        }
        if cfg.manual_exposure {
            apply_manual_controls(&mut cam, cfg);
        }
        if let Err(e) = cam.open_stream() {
            tracing::warn!("stream start failed: {e:?}");
            release(cam);
            return Err(e.into());
        }
        tracing::info!(device = %info.human_name(), format = %cam.camera_format(), "camera opened");
        Ok(Self {
            cam: std::mem::ManuallyDrop::new(cam),
            name: info.human_name(),
            lamp: plustek.then(|| info.misc()),
            beep: cfg.beep,
        })
    }
}

pub fn is_plustek(info: &CameraInfo) -> bool {
    let id = info.misc().to_ascii_lowercase();
    // Windows gives a device path, and Linux ids are written the same way; macOS the hex of location, vendor and product.
    id.contains("vid_07b3") || (cfg!(target_os = "macos") && id.ends_with("07b31505"))
}

/// Iris is the exposure here. Plustek's own 50 clips a fifth of a passport page to white on video frames; 40 clips 2%.
const PLUSTEK_IRIS: i64 = 40;

/// Linux offers the absolute iris only by its own number (V4L2_CID_IRIS_ABSOLUTE), in tens of the Windows value.
#[cfg(target_os = "linux")]
const IRIS: (KnownCameraControl, i64) = (KnownCameraControl::Other(0x009a_0911), PLUSTEK_IRIS / 10);
#[cfg(windows)]
const IRIS: (KnownCameraControl, i64) = (KnownCameraControl::Iris, PLUSTEK_IRIS);

/// The image controls Plustek's own software sets for a white-light scan (Camera.ini, CameraProp-2M-White).
#[cfg(not(target_os = "macos"))]
fn apply_plustek_controls(cam: &mut Camera) {
    let wanted = [
        IRIS,
        (KnownCameraControl::Gamma, 64),
        (KnownCameraControl::Brightness, 128),
        (KnownCameraControl::Saturation, 13),
        (KnownCameraControl::Sharpness, 0),
        (KnownCameraControl::Hue, 0),
        (KnownCameraControl::BacklightComp, 0),
    ];
    for (control, v) in wanted {
        let before = cam
            .camera_control(control)
            .map(|c| c.to_string())
            .unwrap_or_else(|e| format!("unreadable: {e}"));
        match cam.set_camera_control(control, ControlValueSetter::Integer(v)) {
            Ok(()) => tracing::debug!(?control, value = v, before, "scanner control set"),
            Err(e) => tracing::warn!("cannot set {control:?}={v} (was {before}): {e}"),
        }
    }
}

fn apply_manual_controls(cam: &mut Camera, cfg: &CameraConfig) {
    let wanted = [
        (KnownCameraControl::Exposure, cfg.exposure),
        (KnownCameraControl::Gain, cfg.gain),
        (KnownCameraControl::WhiteBalance, cfg.white_balance),
    ];
    for (control, value) in wanted {
        let Some(v) = value else { continue };
        if let Err(e) = cam.set_camera_control(control, ControlValueSetter::Integer(v)) {
            tracing::warn!("cannot set {control:?}={v}: {e}");
        }
    }
}

impl FrameSource for DeviceSource {
    fn frame(&mut self) -> Result<RgbImage, CaptureError> {
        let buf = self.cam.frame()?;
        let res = buf.resolution();
        let mut data = vec![0u8; (res.width() * res.height() * 3) as usize];
        let packed = (res.width() * res.height() * 2) as usize;
        if buf.source_frame_format() == nokhwa::utils::FrameFormat::YUYV
            && buf.buffer().len() > packed
        {
            // macOS pads the frame at the end, and nokhwa refuses any length but the exact one.
            nokhwa::utils::buf_yuyv422_to_rgb(&buf.buffer()[..packed], &mut data, false)?;
        } else {
            buf.decode_image_to_buffer::<RgbFormat>(&mut data)?;
        }
        RgbImage::from_raw(res.width(), res.height(), data)
            .ok_or_else(|| CaptureError::Fake("decoded buffer size mismatch".into()))
    }

    fn describe(&self) -> String {
        format!("{} ({})", self.name, self.cam.camera_format())
    }

    fn lamp(&mut self, on: bool) -> Result<(), CaptureError> {
        let Some(path) = &self.lamp else {
            return Ok(());
        };
        // The bus now and then misses a request: once more before giving the scan up.
        let switched = crate::plustek::lamp(path, on).or_else(|e| {
            tracing::warn!(on, "scanner lamp did not switch, trying again: {e:#}");
            std::thread::sleep(std::time::Duration::from_millis(200));
            crate::plustek::lamp(path, on)
        });
        switched.map_err(|e| CaptureError::Lamp(format!("{e:#}")))?;
        tracing::info!(on, "scanner lamp switched");
        if on {
            std::thread::sleep(crate::plustek::LAMP_SETTLE);
        }
        Ok(())
    }

    fn done(&mut self) {
        if self.beep
            && let Some(path) = &self.lamp
            && let Err(e) = crate::plustek::beep(path)
        {
            tracing::debug!("scanner did not beep: {e:#}");
        }
    }

    fn check(&mut self) -> Result<(), CaptureError> {
        self.frame()?;
        if let Some(path) = &self.lamp {
            crate::plustek::probe(path).map_err(|e| CaptureError::Lamp(format!("{e:#}")))?;
        }
        Ok(())
    }

    /// nokhwa queues macOS frames without a limit while nobody reads them: about 1 GB a minute, and the next
    /// scan would get the oldest of them. On Linux an idle stream only holds USB bandwidth.
    fn may_stay_open(&self) -> bool {
        !cfg!(any(target_os = "macos", target_os = "linux"))
    }
}

impl Drop for DeviceSource {
    fn drop(&mut self) {
        if let Err(e) = self.lamp(false) {
            tracing::warn!("the scanner lamp may have stayed on: {e}");
        }
        let _ = self.cam.stop_stream();
        // SAFETY: taken once, the field is never touched after drop.
        release(unsafe { std::mem::ManuallyDrop::take(&mut self.cam) });
    }
}

/// nokhwa's Media Foundation backend crashes (access violation) when a Camera is dropped,
/// so on Windows the handle is leaked; the OS frees it on process exit.
pub fn release(cam: Camera) {
    if cfg!(windows) {
        std::mem::forget(cam);
    } else {
        drop(cam);
    }
}

/// Replays images from a folder (sorted by name), looping — for development without the scanner.
pub struct FakeSource {
    files: Vec<PathBuf>,
    pos: usize,
    dir: PathBuf,
}

impl FakeSource {
    pub fn open(dir: &Path) -> Result<Self, CaptureError> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .map_err(|e| CaptureError::Fake(format!("{}: {e}", dir.display())))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                matches!(
                    p.extension()
                        .and_then(|e| e.to_str())
                        .map(str::to_ascii_lowercase)
                        .as_deref(),
                    Some("png" | "jpg" | "jpeg")
                )
            })
            .collect();
        files.sort();
        if files.is_empty() {
            return Err(CaptureError::Fake(format!(
                "no png/jpg frames in {}",
                dir.display()
            )));
        }
        Ok(Self {
            files,
            pos: 0,
            dir: dir.to_path_buf(),
        })
    }
}

impl FrameSource for FakeSource {
    fn frame(&mut self) -> Result<RgbImage, CaptureError> {
        let path = &self.files[self.pos % self.files.len()];
        self.pos += 1;
        image::open(path)
            .map(|i| i.to_rgb8())
            .map_err(|e| CaptureError::Fake(format!("{}: {e}", path.display())))
    }

    fn describe(&self) -> String {
        format!(
            "fake camera {} ({} frames)",
            self.dir.display(),
            self.files.len()
        )
    }
}

/// Media Foundation answers these when another program already streams from the camera; the last one is
/// Linux's EBUSY.
const BUSY_CODES: [&str; 4] = ["0xC00D3704", "0xC00D3E85", "0x80070020", "(os error 16)"];

fn is_busy(error: &str) -> bool {
    BUSY_CODES.iter().any(|c| error.contains(c))
}

/// What went wrong, as a key of `texts`: the person at the desk gets advice, not the library's English.
pub fn advice(error: &str) -> &'static str {
    let has = |s: &str| error.contains(s);
    if is_busy(error) || error.starts_with("busy") {
        "err_busy"
    } else if has("queue is full") {
        "err_queue"
    } else if has("cannot save the scan") {
        "err_disk"
    } else if has("lamp does not answer") {
        "err_lamp"
    } else if has("scanner not found") {
        "err_not_found"
    } else if has("does not answer") || has("timed out") {
        "err_silent"
    } else {
        "err_camera"
    }
}

/// When a camera error means "someone else holds the camera": Some(the program, if a known one runs).
pub fn busy(error: &str) -> Option<Option<String>> {
    if !is_busy(error) {
        return None;
    }
    let holder = crate::holder::after_busy();
    tracing::warn!(
        holder = holder.as_deref().unwrap_or("unknown"),
        "the scanner camera is busy: another program streams from it, close that program"
    );
    Some(holder)
}

#[cfg(test)]
mod busy_tests {
    #[test]
    fn only_busy_codes_count() {
        assert!(super::is_busy(
            "camera error: Could not capture frame: x (0xC00D3704)"
        ));
        assert_eq!(super::busy("scanner not found"), None);
    }

    #[test]
    fn errors_get_the_right_advice() {
        use super::{CaptureError, advice};
        let lamp = CaptureError::Lamp("no such device".into()).to_string();
        assert_eq!(advice(&lamp), "err_lamp");
        assert_eq!(advice("busy: held by Zoom"), "err_busy");
        assert_eq!(advice("the scanner does not answer"), "err_silent");
        assert_eq!(
            advice("cannot save the scan: upload queue is full"),
            "err_queue"
        );
        assert_eq!(advice("camera error: whatever"), "err_camera");
    }
}
