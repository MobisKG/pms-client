#![cfg_attr(windows, windows_subsystem = "windows")]

mod agent;
mod api;
mod capture;
mod config;
mod desktop;
mod devices;
mod holder;
mod imaging;
mod ipc;
mod link;
mod plustek;
mod queue;
mod remote_log;
mod service;
mod texts;
mod updater;
mod window;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use nokhwa::utils::CameraInfo;

use capture::{DeviceSource, FakeSource, FrameSource};
use config::Config;

#[derive(Parser)]
#[command(
    name = "RoomsClient",
    version,
    about = "Rooms KG client for the reception desk: document scanner agent"
)]
struct Cli {
    /// Path to the TOML config; defaults are used when the file is missing.
    #[arg(long, global = true, default_value = "RoomsClient.toml")]
    config: PathBuf,
    /// Replay frames from a folder instead of the real scanner.
    #[arg(long, global = true)]
    fake_camera: Option<PathBuf>,
    /// Without a command the window opens: QR pairing, status, tray icon.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// The window, started by the background service; not for people to type.
    #[command(hide = true)]
    Window,
    /// Run in the background: heartbeat, command stream, scan uploads, self-update.
    Run,
    /// Pair this computer with the hotel using the code from the cabinet.
    Pair {
        /// Code shown in the cabinet, e.g. K7QM-4XPA.
        code: String,
    },
    /// Check GitHub for a newer release and install it now.
    Update,
    /// List cameras with their formats and controls.
    Devices,
    /// Full diagnostic report to send to the developer.
    Diagnose {
        /// Also save the test frame here.
        #[arg(long, default_value = "diagnose.jpg")]
        out: PathBuf,
    },
    /// Take one scan and save it to a file.
    Scan {
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Record a stream of frames to a folder (for tuning the lid detector).
    Record {
        #[arg(long, default_value = "recording")]
        dir: PathBuf,
        #[arg(long, default_value_t = 30)]
        seconds: u64,
        #[arg(long, default_value_t = 5)]
        fps: u32,
        /// Record at this resolution instead of the scan resolution.
        #[arg(long, default_value = "640x480")]
        resolution: String,
    },
}

fn main() {
    let windowed = std::env::args_os().len() <= 1
        || std::env::args().nth(1).as_deref() == Some("window")
        || std::env::args()
            .skip(1)
            .all(|a| a.starts_with("--fake-camera") || a.starts_with("--config"));
    if !windowed {
        desktop::attach_console();
    }
    let cli = Cli::parse();
    let desktop = matches!(cli.command, None | Some(Command::Window));
    if desktop && let Err(e) = desktop::enter_home() {
        eprintln!("error: cannot use {}: {e}", desktop::home().display());
    }
    let log = if matches!(cli.command, Some(Command::Window)) {
        "RoomsClient-window.log"
    } else {
        "RoomsClient.log"
    };
    // The window has nothing to ship with; the service (and `run`) send their log to the server.
    let _guard = init_logging(log, !matches!(cli.command, Some(Command::Window)));
    if let Err(e) = run(cli) {
        tracing::error!("{e:#}");
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn init_logging(name: &str, remote: bool) -> tracing_appender::non_blocking::WorkerGuard {
    use tracing_subscriber::prelude::*;
    let file = tracing_appender::rolling::daily("logs", name);
    let (writer, guard) = tracing_appender::non_blocking(file);
    let filter = || {
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
    };
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
                .with_writer(std::io::stderr)
                .with_filter(filter()),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer)
                .with_filter(filter()),
        )
        .with(remote.then(|| remote_log::Layer.with_filter(remote_log::filter())))
        .init();
    guard
}

fn run(cli: Cli) -> anyhow::Result<()> {
    let cfg = Config::load(&cli.config)?;
    let Some(command) = cli.command else {
        if cli.fake_camera.is_none() {
            capture::init();
        }
        return service::run(cfg, cli.fake_camera);
    };
    let uses_camera = !matches!(
        command,
        Command::Update | Command::Pair { .. } | Command::Window
    );
    if uses_camera && cli.fake_camera.is_none() {
        capture::init();
    }
    match command {
        Command::Window => window::run(),
        Command::Run => run_agent(cfg, cli.fake_camera),
        Command::Pair { code } => pair(&cfg, &code),
        Command::Update => {
            match updater::install_latest()? {
                Some(v) => println!("updated to {v}"),
                None => println!("already up to date ({})", env!("CARGO_PKG_VERSION")),
            }
            Ok(())
        }
        Command::Devices => devices(),
        Command::Diagnose { out } => diagnose(&cfg, cli.fake_camera.as_deref(), &out),
        Command::Scan { out } => scan(&cfg, cli.fake_camera.as_deref(), out),
        Command::Record {
            dir,
            seconds,
            fps,
            resolution,
        } => {
            let mut cam_cfg = cfg.camera.clone();
            cam_cfg.resolution = resolution;
            record(&cam_cfg, cli.fake_camera.as_deref(), &dir, seconds, fps)
        }
    }
}

fn open_source(
    cfg: &config::CameraConfig,
    fake: Option<&Path>,
) -> anyhow::Result<Box<dyn FrameSource>> {
    Ok(match fake {
        Some(dir) => Box::new(FakeSource::open(dir)?),
        None => Box::new(DeviceSource::open(cfg)?),
    })
}

fn print_device(info: &CameraInfo) {
    println!("[{}] {}", info.index(), info.human_name());
    println!("    description: {}", info.description());
    println!("    misc:        {}", info.misc());
    match capture::open_camera(info.index().clone(), "max") {
        Err(e) => println!("    cannot open: {e}"),
        Ok(mut cam) => {
            println!("    formats:");
            for f in capture::sorted_formats(&mut cam) {
                println!(
                    "      {}x{} {} @ {} fps",
                    f.width(),
                    f.height(),
                    f.format(),
                    f.frame_rate()
                );
            }
            match cam.camera_controls() {
                Ok(controls) if !controls.is_empty() => {
                    println!("    controls:");
                    for c in controls {
                        println!(
                            "      {:?}: {} | {:?}",
                            c.control(),
                            c.description(),
                            c.flag()
                        );
                    }
                }
                Ok(_) => println!("    controls: none"),
                Err(e) => println!("    controls: unavailable ({e})"),
            }
            capture::release(cam);
        }
    }
}

fn devices() -> anyhow::Result<()> {
    let list = capture::list_devices()?;
    if list.is_empty() {
        println!("no cameras found");
    }
    for info in &list {
        print_device(info);
    }
    Ok(())
}

fn diagnose(cfg: &Config, fake: Option<&Path>, out: &Path) -> anyhow::Result<()> {
    println!("== RoomsClient {} diagnose", env!("CARGO_PKG_VERSION"));
    println!("os: {} {}", std::env::consts::OS, std::env::consts::ARCH);
    println!("backend: {:?}", capture::backend());
    println!(
        "config: vid {} pid {} name {:?} resolution {}",
        cfg.camera.vid, cfg.camera.pid, cfg.camera.match_name, cfg.camera.resolution
    );
    println!();
    if fake.is_none() {
        match capture::list_devices() {
            Ok(list) => {
                println!("== cameras ({})", list.len());
                for info in &list {
                    print_device(info);
                }
            }
            Err(e) => println!("== cameras: query failed: {e}"),
        }
        println!();
        match capture::find_device(&cfg.camera) {
            Ok(info) => println!(
                "== matched scanner: [{}] {}",
                info.index(),
                info.human_name()
            ),
            Err(e) => {
                println!("== matched scanner: {e}");
                return Ok(());
            }
        }
    }
    println!("== test frame");
    let started = Instant::now();
    let mut src = open_source(&cfg.camera, fake)?;
    println!("source: {}", src.describe());
    let img = imaging::capture_still(src.as_mut(), &cfg.camera)?;
    let s = imaging::stats(&img);
    println!(
        "frame: {}x{}, mean {:.1}, median {}, clipped {:.2}%, took {} ms",
        img.width(),
        img.height(),
        s.mean,
        s.median,
        s.clipped_pct,
        started.elapsed().as_millis()
    );
    imaging::save(&img, out, &cfg.output)?;
    println!("saved: {}", out.display());
    Ok(())
}

fn scan(cfg: &Config, fake: Option<&Path>, out: Option<PathBuf>) -> anyhow::Result<()> {
    let mut src = open_source(&cfg.camera, fake)?;
    let started = Instant::now();
    let img = imaging::capture_still(src.as_mut(), &cfg.camera)?;
    let path = out.unwrap_or_else(|| {
        let name = format!(
            "scan-{}.{}",
            chrono::Utc::now().format("%Y%m%d-%H%M%S"),
            cfg.output.format.extension()
        );
        cfg.output.local_dir.join(name)
    });
    imaging::save(&img, &path, &cfg.output)?;
    let s = imaging::stats(&img);
    tracing::info!(
        path = %path.display(),
        width = img.width(),
        height = img.height(),
        median = s.median,
        clipped_pct = s.clipped_pct,
        ms = started.elapsed().as_millis() as u64,
        "scan saved"
    );
    println!("{}", path.display());
    Ok(())
}

fn record(
    cfg: &config::CameraConfig,
    fake: Option<&Path>,
    dir: &Path,
    seconds: u64,
    fps: u32,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut src = open_source(cfg, fake)?;
    let interval = Duration::from_secs_f64(1.0 / f64::from(fps.max(1)));
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut log = String::from("frame,ms,mean,median\n");
    let start = Instant::now();
    let mut n = 0u32;
    println!(
        "recording {seconds}s from {} into {}: open the lid, put a document, close, open",
        src.describe(),
        dir.display()
    );
    while Instant::now() < deadline {
        let tick = Instant::now();
        let img = src.frame()?;
        let s = imaging::stats(&img);
        img.save(dir.join(format!("{n:05}.png")))?;
        log.push_str(&format!(
            "{n},{},{:.2},{}\n",
            start.elapsed().as_millis(),
            s.mean,
            s.median
        ));
        n += 1;
        if let Some(rest) = interval.checked_sub(tick.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    std::fs::write(dir.join("frames.csv"), log)?;
    println!("recorded {n} frames");
    Ok(())
}

fn pair(cfg: &Config, code: &str) -> anyhow::Result<()> {
    let state = api::pair(&cfg.server.url, code)?;
    state.save(&cfg.server.state_file)?;
    println!(
        "paired as \"{}\" (agent {}, hotel {}); token saved to {}",
        state.name,
        state.agent_id,
        state.property_id,
        cfg.server.state_file.display()
    );
    Ok(())
}

fn run_agent(cfg: Config, fake_camera: Option<PathBuf>) -> anyhow::Result<()> {
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "RoomsClient started");
    let Some(state) = api::AgentState::load(&cfg.server.state_file)? else {
        anyhow::bail!(
            "not paired yet: run `RoomsClient pair <code>` with the code from the cabinet ({} missing)",
            cfg.server.state_file.display()
        );
    };
    tracing::info!(agent_id = state.agent_id, server = %cfg.server.url, "agent identity loaded");
    devices::start(devices_file(&cfg), fake_camera.is_some());
    let api = api::Api::new(&cfg.server.url, &state.token);
    agent::run(cfg, api, fake_camera)
}

/// Paired devices live next to the agent's identity.
fn devices_file(cfg: &Config) -> PathBuf {
    cfg.server
        .state_file
        .parent()
        .map(|p| p.join("devices.json"))
        .unwrap_or_else(|| PathBuf::from("devices.json"))
}
