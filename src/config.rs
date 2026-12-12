use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub device_id: String,
    pub camera: CameraConfig,
    pub output: OutputConfig,
    pub update: UpdateConfig,
    pub server: ServerConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Base URL of the Rooms KG API.
    pub url: String,
    pub heartbeat_minutes: u64,
    /// Where the pairing result (agent id and token) is kept.
    pub state_file: PathBuf,
    /// Scans waiting to be uploaded survive restarts here.
    pub queue_dir: PathBuf,
    pub max_queue: usize,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            url: "https://api.rooms.kg".into(),
            heartbeat_minutes: 5,
            state_file: PathBuf::from("agent-state.json"),
            queue_dir: PathBuf::from("./queue"),
            max_queue: 500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    /// Self-update from GitHub releases while `run` is active.
    pub enabled: bool,
    pub interval_minutes: u64,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            interval_minutes: 5,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CameraConfig {
    pub match_name: String,
    pub vid: String,
    pub pid: String,
    /// "max" or "WIDTHxHEIGHT".
    pub resolution: String,
    pub warmup_frames: u32,
    pub average_frames: u32,
    pub manual_exposure: bool,
    pub exposure: Option<i64>,
    pub gain: Option<i64>,
    pub white_balance: Option<i64>,
    /// Scan by itself when the scanner's lid closes (scanners that report it).
    pub lid_scan: bool,
    /// Sound the scanner's buzzer after a scan.
    pub beep: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputConfig {
    pub format: ImageFormat,
    pub jpeg_quality: u8,
    pub local_dir: PathBuf,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Jpeg,
    Png,
}

impl ImageFormat {
    pub fn extension(self) -> &'static str {
        match self {
            ImageFormat::Jpeg => "jpg",
            ImageFormat::Png => "png",
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            device_id: "reception-1".into(),
            camera: CameraConfig::default(),
            output: OutputConfig::default(),
            update: UpdateConfig::default(),
            server: ServerConfig::default(),
        }
    }
}

impl Default for CameraConfig {
    fn default() -> Self {
        Self {
            match_name: "USB 2.0 Scanner".into(),
            vid: "07b3".into(),
            pid: "1505".into(),
            resolution: "max".into(),
            warmup_frames: 10,
            average_frames: 3,
            manual_exposure: false,
            exposure: None,
            gain: None,
            white_balance: None,
            lid_scan: true,
            beep: true,
        }
    }
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            format: ImageFormat::Jpeg,
            jpeg_quality: 92,
            local_dir: PathBuf::from("./scans"),
        }
    }
}

static CURRENT: std::sync::OnceLock<Config> = std::sync::OnceLock::new();

impl Config {
    /// Makes this the configuration of the whole process: its threads share one copy.
    pub fn keep(self) -> &'static Self {
        CURRENT.get_or_init(|| self)
    }

    pub fn current() -> Option<&'static Self> {
        CURRENT.get()
    }

    /// Missing file means defaults, so the agent runs out of the box.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)?;
        let cfg: Config = toml::from_str(&text)
            .map_err(|e| anyhow::anyhow!("invalid config {}: {e}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        if !(1..=100).contains(&self.output.jpeg_quality) {
            anyhow::bail!("output.jpeg_quality must be 1..=100");
        }
        if self.camera.average_frames == 0 {
            anyhow::bail!("camera.average_frames must be at least 1");
        }
        parse_resolution(&self.camera.resolution)?;
        check_server_url(&self.server.url)?;
        if self.server.heartbeat_minutes == 0 {
            anyhow::bail!("server.heartbeat_minutes must be at least 1");
        }
        if self.update.interval_minutes == 0 {
            anyhow::bail!("update.interval_minutes must be at least 1");
        }
        Ok(())
    }
}

/// HTTPS only; plain HTTP is allowed just for a backend on this machine (development).
pub fn check_server_url(url: &str) -> anyhow::Result<()> {
    // By its parts: "http://localhost.example.com" and "http://localhost@host" only look local.
    let local = url.parse::<reqwest::Url>().is_ok_and(|u| {
        u.scheme() == "http"
            && matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
            && u.username().is_empty()
    });
    if url.starts_with("https://") || local {
        Ok(())
    } else {
        anyhow::bail!("server.url must use https:// (got {url:?})")
    }
}

/// None means "max".
pub fn parse_resolution(s: &str) -> anyhow::Result<Option<(u32, u32)>> {
    if s.eq_ignore_ascii_case("max") {
        return Ok(None);
    }
    let (w, h) = s
        .split_once(['x', 'X'])
        .ok_or_else(|| anyhow::anyhow!("resolution must be \"max\" or WIDTHxHEIGHT, got {s:?}"))?;
    Ok(Some((w.trim().parse()?, h.trim().parse()?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_resolution() {
        assert_eq!(parse_resolution("max").ok(), Some(None));
        assert_eq!(parse_resolution("2592x1944").ok(), Some(Some((2592, 1944))));
        assert!(parse_resolution("abc").is_err());
    }

    #[test]
    fn server_url_must_be_https_unless_local() {
        assert!(check_server_url("https://api.rooms.kg").is_ok());
        assert!(check_server_url("http://localhost:8000").is_ok());
        assert!(check_server_url("http://api.rooms.kg").is_err());
        assert!(check_server_url("http://localhost.example.com").is_err());
        assert!(check_server_url("http://localhost:1@example.com").is_err());
    }

    #[test]
    fn partial_config_fills_defaults() {
        let cfg: Config =
            toml::from_str("device_id = \"x\"\n[camera]\nwarmup_frames = 3\n").unwrap_or_default();
        assert_eq!(cfg.device_id, "x");
        assert_eq!(cfg.camera.warmup_frames, 3);
        assert_eq!(cfg.camera.vid, "07b3");
        assert_eq!(cfg.output.jpeg_quality, 92);
    }
}
