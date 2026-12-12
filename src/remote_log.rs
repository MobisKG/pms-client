//! Every log line, in detail, also goes to the server, so a fault at a hotel's desk can be read
//! there without reaching the computer. Lines wait in a bounded buffer; the oldest go first if the server is away.
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing_subscriber::layer::Context;

const CAP: usize = 20_000;
const BATCH: usize = 1000;
const MAX_MESSAGE: usize = 8000;

#[derive(Serialize)]
pub struct Line {
    at: String,
    level: &'static str,
    target: String,
    message: String,
}

static BUFFER: Mutex<VecDeque<Line>> = Mutex::new(VecDeque::new());
static DROPPED: Mutex<usize> = Mutex::new(0);

/// What gets shipped: our code and the camera stack in full, the network and graphics libraries only when they warn.
/// RUST_LOG_REMOTE overrides it.
pub fn filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_env("RUST_LOG_REMOTE").unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(
            "debug,RoomsClient=trace,nokhwa=trace,nokhwa_bindings_windows=trace,nokhwa_bindings_macos=trace,\
             nusb=info,reqwest=warn,hyper=warn,hyper_util=warn,h2=warn,rustls=warn,tungstenite=warn,\
             wgpu=warn,wgpu_core=warn,wgpu_hal=warn,naga=warn,winit=warn,eframe=info,egui=warn,egui_wgpu=info,egui_winit=warn,tray_icon=info,tao=warn",
        )
    })
}

pub struct Layer;

struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name().starts_with("log.") {
            // Bridged from the `log` crate: its target and place are taken from the normalized metadata.
        } else if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        } else {
            let _ = write!(self.0, " {}={value:?}", field.name());
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name().starts_with("log.") {
        } else if field.name() == "message" {
            self.0.push_str(value);
        } else {
            let _ = write!(self.0, " {}={value}", field.name());
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Layer {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: Context<'_, S>) {
        use tracing_log::NormalizeEvent;
        let normalized = event.normalized_metadata();
        let meta = normalized.as_ref().unwrap_or_else(|| event.metadata());
        let mut message = Message(String::new());
        event.record(&mut message);
        let mut text = message.0.trim_start().to_string();
        if text.is_empty() {
            // The server wants some text; an event with neither message nor fields still says where it came from.
            text = "-".into();
        }
        if text.len() > MAX_MESSAGE {
            let mut cut = MAX_MESSAGE;
            while !text.is_char_boundary(cut) {
                cut -= 1;
            }
            text.truncate(cut);
        }
        let line = Line {
            at: chrono_now(),
            level: match *meta.level() {
                tracing::Level::TRACE => "TRACE",
                tracing::Level::DEBUG => "DEBUG",
                tracing::Level::INFO => "INFO",
                tracing::Level::WARN => "WARN",
                tracing::Level::ERROR => "ERROR",
            },
            target: meta.target().chars().take(100).collect(),
            message: text,
        };
        let Ok(mut buf) = BUFFER.lock() else { return };
        if buf.len() >= CAP {
            buf.pop_front();
            if let Ok(mut d) = DROPPED.lock() {
                *d += 1;
            }
        }
        buf.push_back(line);
    }
}

fn chrono_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    // RFC 3339 in UTC without pulling in a date crate.
    let secs = now.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:06}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        now.subsec_micros()
    )
}

/// Days since 1970-01-01 to a calendar date (Howard Hinnant's algorithm).
fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Sends what has gathered every few seconds; a failed batch goes back to the front of the queue.
pub fn ship(api: &crate::api::Api) {
    loop {
        std::thread::sleep(Duration::from_secs(5));
        loop {
            let mut batch: Vec<Line> = {
                let Ok(mut buf) = BUFFER.lock() else { break };
                let n = buf.len().min(BATCH - 1); // room for the line about dropped ones
                buf.drain(..n).collect()
            };
            let dropped = DROPPED
                .lock()
                .map(|mut d| std::mem::take(&mut *d))
                .unwrap_or(0);
            if dropped > 0 {
                batch.insert(
                    0,
                    Line {
                        at: chrono_now(),
                        level: "WARN",
                        target: "RoomsClient::remote_log".into(),
                        message: format!(
                            "{dropped} log lines were dropped while the server was unreachable"
                        ),
                    },
                );
            }
            if batch.is_empty() {
                break;
            }
            let full = batch.len() >= BATCH - 1;
            if let Err(e) = api.logs(&batch) {
                // Not logged through tracing: that line would be shipped too, and fail again.
                eprintln!("cannot ship logs: {e}");
                // Refused as it is (or this agent is gone): sending it again would block every later line.
                if !matches!(
                    e,
                    crate::api::ApiError::Temporary(_) | crate::api::ApiError::Busy(_)
                ) {
                    break;
                }
                if let Ok(mut buf) = BUFFER.lock() {
                    for line in batch.into_iter().rev() {
                        if buf.len() < CAP {
                            buf.push_front(line);
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(30));
                break;
            }
            if !full {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn civil_dates() {
        assert_eq!(super::civil(0), (1970, 1, 1));
        assert_eq!(super::civil(20_798), (2026, 12, 11));
        assert_eq!(super::civil(11_016), (2000, 2, 29));
    }
}
