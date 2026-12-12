//! Self-update from GitHub releases: find the newest tag, download this platform's archive with
//! progress the window can show, unpack it next to the data, and swap the exe when told to.
//! Only github.com pages and release downloads are used, not the API, so its hourly limit never bites.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

const RELEASES: &str = "https://github.com/MobisKG/RoomsClient/releases";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    #[default]
    Idle,
    Downloading {
        version: String,
        done: u64,
        total: Option<u64>,
    },
    /// Unpacked and waiting for a restart.
    Ready {
        version: String,
    },
    Failed {
        version: String,
        error: String,
    },
}

static STATUS: Mutex<Status> = Mutex::new(Status::Idle);
/// Set by the desktop service: a ready update waits for the person while the window is open.
static ASK_FIRST: AtomicBool = AtomicBool::new(false);
static APPLY: AtomicBool = AtomicBool::new(false);
/// One check, download or install at a time: they share the update folder.
static WORK: Mutex<()> = Mutex::new(());
/// The version unpacked, tried and waiting in the update folder.
static STAGED: Mutex<Option<String>> = Mutex::new(None);
/// Updates in a row that did not go in.
static FAILURES: AtomicU32 = AtomicU32::new(0);

pub fn status() -> Status {
    STATUS.lock().map(|s| s.clone()).unwrap_or_default()
}

fn set(s: Status) {
    *STATUS.lock().unwrap_or_else(|e| e.into_inner()) = s;
}

/// The desktop service decides when a ready update goes in (the window's Restart button).
pub fn ask_first(window_open: fn() -> bool) {
    ASK_FIRST.store(true, Ordering::Relaxed);
    let _ = WINDOW_OPEN.set(window_open);
}
static WINDOW_OPEN: std::sync::OnceLock<fn() -> bool> = std::sync::OnceLock::new();

/// The Restart button: swap the exe and start the new one.
pub fn apply_now() {
    APPLY.store(true, Ordering::Relaxed);
}

fn client() -> anyhow::Result<reqwest::blocking::Client> {
    Ok(reqwest::blocking::Client::builder()
        .user_agent(concat!("RoomsClient/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .build()?)
}

/// The newest release tag, read from where github.com redirects /releases/latest.
fn latest_tag(http: &reqwest::blocking::Client) -> anyhow::Result<String> {
    let res = http
        .head(format!("{RELEASES}/latest"))
        .send()?
        .error_for_status()?;
    let url = res.url().as_str();
    url.rsplit_once("/tag/")
        .map(|(_, t)| t.to_string())
        .filter(|t| t.starts_with('v'))
        .ok_or_else(|| anyhow::anyhow!("no release tag in {url}"))
}

fn archive_name(tag: &str) -> String {
    // Releases carry no windows-gnu build: one made by hand moves on to the msvc archive.
    let target = if cfg!(all(windows, target_arch = "x86_64")) {
        "x86_64-pc-windows-msvc"
    } else {
        self_update::get_target()
    };
    let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
    format!("RoomsClient-{tag}-{target}.{ext}")
}

fn dir() -> PathBuf {
    crate::desktop::home().join("update")
}

fn staged_exe() -> PathBuf {
    dir().join(if cfg!(windows) {
        "RoomsClient.exe"
    } else {
        "RoomsClient"
    })
}

/// Some(version) when a newer release exists.
fn newer(http: &reqwest::blocking::Client) -> anyhow::Result<Option<String>> {
    let tag = latest_tag(http)?;
    let version = tag.trim_start_matches('v').to_string();
    Ok(
        self_update::version::bump_is_greater(env!("CARGO_PKG_VERSION"), &version)?
            .then_some(version),
    )
}

/// Downloads and unpacks `version`; the window watches the progress through `status()`.
/// False when the release has no archive for this platform yet.
fn download(http: &reqwest::blocking::Client, version: &str) -> anyhow::Result<bool> {
    let tag = format!("v{version}");
    let name = archive_name(&tag);
    let mut res = http
        .get(format!("{RELEASES}/download/{tag}/{name}"))
        .timeout(Duration::from_secs(600))
        .send()?;
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(false);
    }
    res = res.error_for_status()?;
    let total = res.content_length();
    let _ = std::fs::remove_dir_all(dir());
    std::fs::create_dir_all(dir())?;
    let archive = dir().join(&name);
    let mut file = std::fs::File::create(&archive)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut done = 0u64;
    loop {
        let n = res.read(&mut buf)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        done += n as u64;
        set(Status::Downloading {
            version: version.into(),
            done,
            total,
        });
    }
    file.sync_all()?;
    drop(file);
    unpack(&archive)?;
    let _ = std::fs::remove_file(&archive);
    Ok(true)
}

fn unpack(archive: &Path) -> anyhow::Result<()> {
    let kind = if cfg!(windows) {
        self_update::ArchiveKind::Zip
    } else {
        self_update::ArchiveKind::Tar(Some(self_update::Compression::Gz))
    };
    let name = if cfg!(windows) {
        "RoomsClient.exe"
    } else {
        "RoomsClient"
    };
    let to = archive.parent().unwrap_or(Path::new("."));
    self_update::Extract::from_source(archive)
        .archive(kind)
        .extract_file(to, name)?;
    if !to.join(name).is_file() {
        anyhow::bail!("{} has no {name}", archive.display());
    }
    Ok(())
}

/// Leaves `version` ready in the update folder: downloaded once, and proven to start on this computer.
fn prepare(http: &reqwest::blocking::Client, version: &str) -> anyhow::Result<bool> {
    let staged = STAGED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if staged.as_deref() == Some(version) && staged_exe().is_file() {
        return Ok(true);
    }
    // Where the program cannot replace itself there is no point in downloading.
    let probe = crate::desktop::exe().with_extension("new");
    std::fs::write(&probe, b"")
        .and_then(|()| std::fs::remove_file(&probe))
        .map_err(|e| anyhow::anyhow!("cannot write next to the program: {e}"))?;
    set(Status::Downloading {
        version: version.into(),
        done: 0,
        total: None,
    });
    if !download(http, version)? {
        return Ok(false);
    }
    trial_run(&staged_exe(), version)?;
    *STAGED.lock().unwrap_or_else(|e| e.into_inner()) = Some(version.into());
    Ok(true)
}

/// A build that cannot even tell its version must not take the place of one that works.
fn trial_run(exe: &Path, version: &str) -> anyhow::Result<()> {
    use std::process::Stdio;
    let mut child = std::process::Command::new(exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| anyhow::anyhow!("the new version does not start: {e}"))?;
    let until = std::time::Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if std::time::Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("the new version hangs at start");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut said = String::new();
    if let Some(mut out) = child.stdout.take() {
        out.read_to_string(&mut said)?;
    }
    let said = said.trim();
    if !status.success() || !(said.is_empty() || said.ends_with(version)) {
        anyhow::bail!("the new version does not work here: {status}, says {said:?}");
    }
    Ok(())
}

/// Puts a copy of `source` in place of `exe` and keeps the old file next to it as `.old`.
/// Whatever step fails, a working program stays at `exe`.
fn replace_exe(source: &Path, exe: &Path) -> anyhow::Result<()> {
    let (new, old) = (exe.with_extension("new"), exe.with_extension("old"));
    std::fs::copy(source, &new)?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&new)?
        .sync_all()?;
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(&old);
        std::fs::copy(exe, &old)?;
        std::fs::rename(&new, exe)?;
    }
    // Windows does not let a running program be overwritten, only moved aside.
    #[cfg(not(unix))]
    {
        std::fs::rename(exe, &old)?;
        if let Err(e) = std::fs::rename(&new, exe) {
            std::fs::rename(&old, exe)?;
            return Err(e.into());
        }
    }
    Ok(())
}

/// An installed version that has not worked long enough to be trusted yet.
#[derive(Serialize, Deserialize)]
struct Trial {
    version: String,
    starts: u32,
}

/// Starts a new version gets to live through `PROVEN`; after that the previous one comes back.
const STARTS: u32 = 3;
const PROVEN: Duration = Duration::from_secs(60);

fn trial_file() -> PathBuf {
    crate::desktop::home().join("update-trial.json")
}

/// The version that was rolled back: not installed by itself again, the next one is.
fn skip_file() -> PathBuf {
    crate::desktop::home().join("update-skip")
}

fn write_trial(t: &Trial) -> anyhow::Result<()> {
    std::fs::write(trial_file(), serde_json::to_vec(t)?)?;
    Ok(())
}

fn install(version: &str) -> anyhow::Result<()> {
    write_trial(&Trial {
        version: version.into(),
        starts: 0,
    })?;
    if let Err(e) = replace_exe(&staged_exe(), crate::desktop::exe()) {
        let _ = std::fs::remove_file(trial_file());
        return Err(e);
    }
    let _ = std::fs::remove_dir_all(dir());
    tracing::info!(version, "update installed");
    Ok(())
}

static COUNTED: AtomicBool = AtomicBool::new(false);

/// The service ended with an error. True when this version is still on trial: the start counts as a failed one,
/// and the last of them brings the previous version back.
pub fn failed_start() -> bool {
    let on_trial = std::fs::read(trial_file())
        .ok()
        .and_then(|b| serde_json::from_slice::<Trial>(&b).ok())
        .is_some_and(|t| t.version == env!("CARGO_PKG_VERSION"));
    if on_trial && !COUNTED.load(Ordering::Relaxed) {
        startup();
    }
    on_trial
}

/// Called by every start of the service: confirms an update that works, undoes one that keeps failing.
pub fn startup() {
    COUNTED.store(true, Ordering::Relaxed);
    let Some(mut trial) = std::fs::read(trial_file())
        .ok()
        .and_then(|b| serde_json::from_slice::<Trial>(&b).ok())
    else {
        return;
    };
    let old = crate::desktop::exe().with_extension("old");
    if trial.version == env!("CARGO_PKG_VERSION") {
        trial.starts += 1;
        if trial.starts > STARTS && old.is_file() {
            tracing::error!(version = %trial.version, "the update does not work, going back");
            match roll_back(&trial.version, &old) {
                Ok(()) => crate::supervisor::restart("rolled back", false),
                Err(e) => tracing::error!("cannot go back to the previous version: {e:#}"),
            }
            return;
        }
        if let Err(e) = write_trial(&trial) {
            tracing::warn!("cannot count the starts of the new version: {e:#}");
        }
    }
    std::thread::spawn(move || {
        std::thread::sleep(PROVEN);
        let _ = std::fs::remove_file(trial_file());
        let _ = std::fs::remove_file(old);
    });
}

fn roll_back(version: &str, old: &Path) -> anyhow::Result<()> {
    std::fs::write(skip_file(), version)?;
    replace_exe(old, crate::desktop::exe())?;
    let _ = std::fs::remove_file(trial_file());
    Ok(())
}

/// Installs the version the status says is ready and starts it; on failure this one keeps running.
fn install_staged() {
    let _one = WORK.lock().unwrap_or_else(|e| e.into_inner());
    let asked = APPLY.swap(false, Ordering::Relaxed);
    let Status::Ready { version } = status() else {
        return;
    };
    match install(&version) {
        // The window was open when the person pressed Restart: the new version opens it again.
        Ok(()) => crate::supervisor::restart("update", asked),
        Err(e) => {
            tracing::error!("cannot install the update: {e:#}");
            FAILURES.fetch_add(1, Ordering::Relaxed);
            set(Status::Failed {
                version,
                error: e.to_string(),
            });
        }
    }
}

/// One full check: download a newer release if there is one, and install it straight away.
/// Returns the new version when it was installed (the caller restarts).
pub fn install_latest() -> anyhow::Result<Option<String>> {
    let _one = WORK.lock().unwrap_or_else(|e| e.into_inner());
    let http = client()?;
    let Some(version) = newer(&http)? else {
        return Ok(None);
    };
    if !prepare(&http, &version)? {
        anyhow::bail!("v{version} has no build for this platform yet");
    }
    install(&version)?;
    Ok(Some(version))
}

/// The pause before the next check: an update that keeps failing is not downloaded every few minutes.
fn pause(interval: Duration, failures: u32) -> Duration {
    match failures {
        0 | 1 => interval,
        2 => interval.max(Duration::from_secs(30 * 60)),
        _ => interval.max(Duration::from_secs(6 * 3600)),
    }
}

/// Background loop: first check shortly after start, then every `interval`. A downloaded update
/// goes in at once unless the desktop window is open; then it waits for the Restart button.
pub fn spawn(interval: Duration) {
    let started = crate::supervisor::worker("update", move || {
        std::thread::sleep(Duration::from_secs(20));
        loop {
            check_once();
            // Short ticks, so a press of Restart or a closed window is acted on quickly.
            let mut waited = Duration::ZERO;
            while waited < pause(interval, FAILURES.load(Ordering::Relaxed)) {
                if matches!(status(), Status::Ready { .. })
                    && (APPLY.load(Ordering::Relaxed) || !waits_for_person())
                {
                    install_staged();
                }
                std::thread::sleep(Duration::from_secs(1));
                waited += Duration::from_secs(1);
            }
        }
    });
    if let Err(e) = started {
        tracing::error!("updates are off: {e}");
    }
}

fn waits_for_person() -> bool {
    ASK_FIRST.load(Ordering::Relaxed) && WINDOW_OPEN.get().is_some_and(|open| open())
}

fn check_once() {
    let _one = WORK.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(status(), Status::Ready { .. }) {
        return;
    }
    let (http, version) = match client().and_then(|http| Ok((newer(&http)?, http))) {
        Ok((Some(v), http)) => (http, v),
        Ok((None, _)) => {
            FAILURES.store(0, Ordering::Relaxed);
            return;
        }
        Err(e) => {
            tracing::warn!("update check failed: {e:#}");
            return;
        }
    };
    if std::fs::read_to_string(skip_file()).is_ok_and(|v| v.trim() == version) {
        return;
    }
    match prepare(&http, &version) {
        Ok(true) => {
            tracing::info!(%version, "update ready");
            set(Status::Ready { version });
        }
        Ok(false) => {
            tracing::info!(%version, "the new release has no build for this platform yet");
            set(Status::Idle);
        }
        Err(e) => {
            tracing::warn!("cannot get the update: {e:#}");
            FAILURES.fetch_add(1, Ordering::Relaxed);
            set(Status::Failed {
                version,
                error: e.to_string(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> anyhow::Result<PathBuf> {
        let dir = std::env::temp_dir().join(format!("rc-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// The archive name is written twice: here and in the workflow that builds it.
    #[test]
    fn the_workflow_builds_what_the_updater_asks_for() {
        let workflow = include_str!("../.github/workflows/release.yml");
        assert!(workflow.contains("name=\"RoomsClient-${version}-${{ matrix.target }}\""));
        let name = archive_name("v1.2.3");
        let target = name
            .trim_start_matches("RoomsClient-v1.2.3-")
            .trim_end_matches(".zip")
            .trim_end_matches(".tar.gz");
        // Other platforms (an ARM Linux) have no release and no updates.
        if cfg!(any(windows, target_os = "macos", target_arch = "x86_64")) {
            let line = format!("target: {target}");
            assert!(workflow.lines().any(|l| l.trim() == line), "{name}");
        }
    }

    #[test]
    fn the_exe_is_swapped_and_the_old_one_kept() -> anyhow::Result<()> {
        let dir = temp("swap")?;
        let (exe, new) = (dir.join("RoomsClient.exe"), dir.join("staged"));
        for v in ["two", "three"] {
            let before = std::fs::read_to_string(&exe).unwrap_or_else(|_| "one".into());
            std::fs::write(&exe, &before)?;
            std::fs::write(&new, v)?;
            replace_exe(&new, &exe)?;
            assert_eq!(std::fs::read_to_string(&exe)?, v);
            assert_eq!(std::fs::read_to_string(exe.with_extension("old"))?, before);
            assert!(!exe.with_extension("new").exists());
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_failed_swap_leaves_the_program_in_place() -> anyhow::Result<()> {
        let dir = temp("swap-fails")?;
        let exe = dir.join("RoomsClient.exe");
        std::fs::write(&exe, "one")?;
        assert!(replace_exe(&dir.join("missing"), &exe).is_err());
        assert_eq!(std::fs::read_to_string(&exe)?, "one");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn only_a_build_that_starts_passes_the_trial() -> anyhow::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("trial")?;
        let exe = dir.join("program");
        let says = |text: &str| -> anyhow::Result<()> {
            std::fs::write(&exe, format!("#!/bin/sh\n{text}\n"))?;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
            Ok(())
        };
        says("echo RoomsClient 1.2.3")?;
        trial_run(&exe, "1.2.3")?;
        assert!(trial_run(&exe, "1.2.4").is_err());
        says("exit 1")?;
        assert!(trial_run(&exe, "1.2.3").is_err());
        assert!(trial_run(&dir.join("missing"), "1.2.3").is_err());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn the_release_archive_unpacks() -> anyhow::Result<()> {
        let dir = temp("unpack")?;
        std::fs::create_dir_all(dir.join("stage"))?;
        std::fs::write(dir.join("stage/RoomsClient"), "program")?;
        let archive = dir.join("a.tar.gz");
        // Packed the way the workflow does it.
        let packed = std::process::Command::new("tar")
            .args(["czf", "../a.tar.gz", "."])
            .current_dir(dir.join("stage"))
            .status()?;
        assert!(packed.success());
        unpack(&archive)?;
        assert_eq!(std::fs::read_to_string(dir.join("RoomsClient"))?, "program");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn failing_updates_are_retried_less_and_less() {
        let five = Duration::from_secs(300);
        assert_eq!(pause(five, 0), five);
        assert_eq!(pause(five, 2), Duration::from_secs(1800));
        assert_eq!(pause(five, 9), Duration::from_secs(21_600));
    }
}
