//! The window: a short-lived process that draws what the background service reports and sends it clicks.
//! Closing it ends the process, so the graphics stack holds no memory while nobody is looking.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;

use crate::devices::Status;
use crate::ipc::{self, Device, Request, Snapshot, View};
use crate::link::ScanState;
use crate::texts::{self, Lang, t};

const ACCENT: egui::Color32 = egui::Color32::from_rgb(0x1c, 0x96, 0x9b);

const RED: egui::Color32 = egui::Color32::from_rgb(0xb4, 0x3c, 0x2a);

/// Fire and forget: the next snapshot shows the effect.
fn send(request: Request) {
    std::thread::spawn(move || {
        if let Err(e) = ipc::call(request) {
            tracing::warn!("service did not take the request: {e:#}");
        }
    });
}

pub fn run() -> anyhow::Result<()> {
    #[cfg(windows)]
    software_rendering();
    let snap: Arc<Mutex<Option<Arc<Snapshot>>>> = Arc::new(Mutex::new(None));
    let ctx_slot: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
    std::thread::Builder::new().name("poll".into()).spawn({
        let snap = snap.clone();
        let ctx_slot = ctx_slot.clone();
        move || {
            let mut misses = 0;
            loop {
                match ipc::call(Request::State)
                    .and_then(|v| Ok(serde_json::from_value::<Snapshot>(v)?))
                {
                    Ok(s) => {
                        misses = 0;
                        *snap.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(s));
                        if let Some(ctx) =
                            ctx_slot.lock().unwrap_or_else(|e| e.into_inner()).as_ref()
                        {
                            ctx.request_repaint();
                        }
                    }
                    // The service restarted or quit: this window belongs to it, so it goes too.
                    Err(e) => {
                        tracing::debug!("window: service unreachable: {e:#}");
                        misses += 1;
                        if misses >= 3 {
                            std::process::exit(0);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(700));
            }
        }
    })?;

    // Rounded like the platform's own icons: inset on macOS (Dock grid), edge to edge on Windows.
    #[cfg(target_os = "macos")]
    let icon: &[u8] = include_bytes!("../assets/icon-mac.png");
    #[cfg(not(target_os = "macos"))]
    let icon: &[u8] = include_bytes!("../assets/icon-win.png");
    let img = image::load_from_memory(icon)?.to_rgba8();
    let (w, h) = img.dimensions();
    let options = eframe::NativeOptions {
        renderer: if cfg!(windows) {
            eframe::Renderer::Wgpu
        } else {
            eframe::Renderer::Glow
        },
        viewport: egui::ViewportBuilder::default()
            .with_title("RoomsClient")
            .with_inner_size([440.0, 640.0])
            .with_resizable(false)
            .with_icon(egui::IconData {
                rgba: img.into_raw(),
                width: w,
                height: h,
            }),
        ..Default::default()
    };
    let lang = texts::lang();
    eframe::run_native(
        "RoomsClient",
        options,
        Box::new(move |cc| {
            *ctx_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(cc.egui_ctx.clone());
            let mut look = egui::Visuals::light();
            look.weak_text_color = Some(egui::Color32::from_gray(0x6b));
            cc.egui_ctx.set_visuals(look);
            Ok(Box::new(Window {
                snap,
                lang,
                confirm: false,
                forgetting: None,
                focus: None,
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("window failed: {e}"))
}

/// A desk PC often has its GPU without a monitor and is watched over remote desktop: frames the GPU
/// draws never reach that screen and the window stays white. Windows' own software renderer always does,
/// and this small window costs it next to nothing. Set WGPU_ADAPTER_NAME to pick another adapter.
#[cfg(windows)]
fn software_rendering() {
    if std::env::var_os("WGPU_ADAPTER_NAME").is_none() {
        // SAFETY: before this process starts its own threads; the log writer thread never reads the environment.
        unsafe {
            std::env::set_var("WGPU_BACKEND", "dx12");
            std::env::set_var("WGPU_ADAPTER_NAME", "Microsoft Basic Render Driver");
        }
    }
}

struct Window {
    snap: Arc<Mutex<Option<Arc<Snapshot>>>>,
    lang: Lang,
    confirm: bool,
    forgetting: Option<String>,
    focus: Option<u64>,
}

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let snap = self.snap.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(s) = &snap {
            // Asked for again from the tray or a second launch while open: come forward.
            if self.focus.is_some_and(|f| f != s.focus) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            self.focus = Some(s.focus);
        }

        let l = self.lang;
        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(8.0);
            ui.vertical_centered(|ui| {
                ui.heading(egui::RichText::new(t(l, "title")).strong());
            });
            ui.add_space(12.0);
            let starting = View::default();
            let view = snap.as_ref().map_or(&starting, |s| &s.view);
            match view {
                View::Starting | View::SigningOut => {
                    let leaving = matches!(view, View::SigningOut);
                    ui.vertical_centered(|ui| {
                        ui.add_space(80.0);
                        ui.spinner();
                        ui.label(t(l, if leaving { "signing_out" } else { "starting" }));
                    });
                }
                View::NoServer { error } => {
                    ui.vertical_centered(|ui| {
                        ui.add_space(80.0);
                        ui.label(t(l, "no_server")).on_hover_text(error);
                    });
                }
                View::Broken { error } => {
                    ui.vertical_centered(|ui| {
                        ui.add_space(80.0);
                        ui.label(egui::RichText::new(t(l, "broken")).color(RED));
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new(error).weak().small());
                    });
                }
                View::Confirm { property } => {
                    ui.vertical_centered(|ui| {
                        ui.add_space(60.0);
                        ui.label(t(l, "confirm_ask"));
                        ui.add_space(8.0);
                        ui.label(egui::RichText::new(property).strong().size(20.0));
                        ui.add_space(12.0);
                        ui.label(egui::RichText::new(t(l, "confirm_why")).weak());
                        ui.add_space(16.0);
                        let yes = egui::RichText::new(t(l, "confirm_yes"));
                        let yes = egui::Button::new(yes.color(egui::Color32::WHITE)).fill(ACCENT);
                        if ui.add(yes).clicked() {
                            send(Request::ConfirmPairing { yes: true });
                        }
                        ui.add_space(6.0);
                        if ui.button(t(l, "confirm_no")).clicked() {
                            send(Request::ConfirmPairing { yes: false });
                        }
                    });
                }
                View::Qr { qr, code } => {
                    ui.vertical_centered(|ui| {
                        qr_image(ui, qr, 260.0);
                        ui.add_space(10.0);
                        ui.label(
                            egui::RichText::new(format!("{}: {}", t(l, "code"), code))
                                .monospace()
                                .size(18.0),
                        );
                        ui.add_space(10.0);
                        ui.label(t(l, "scan_qr"));
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new(t(l, "joins")).weak());
                    });
                }
                View::Paired { property, computer } => {
                    if let Some(s) = &snap {
                        self.paired(ui, s, property, computer);
                    }
                }
            }
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                if let Some(s) = &snap {
                    update_banner(ui, l, &s.update);
                }
                // Only where a tray icon exists; elsewhere a second launch reopens the window.
                if cfg!(any(windows, target_os = "macos")) {
                    ui.label(egui::RichText::new(t(l, "hidden")).weak().small());
                }
                ui.label(
                    egui::RichText::new(format!("RoomsClient {}", env!("CARGO_PKG_VERSION")))
                        .weak()
                        .small(),
                );
            });
        });
    }
}

fn qr_image(ui: &mut egui::Ui, payload: &str, size: f32) {
    let Ok(code) = qrcode::QrCode::new(payload.as_bytes()) else {
        return;
    };
    let n = code.width();
    let quiet = 2;
    let cells = n + quiet * 2;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 8.0, egui::Color32::WHITE);
    let cell = size / cells as f32;
    for (i, c) in code.to_colors().iter().enumerate() {
        if *c == qrcode::Color::Dark {
            let x = (i % n + quiet) as f32 * cell;
            let y = (i / n + quiet) as f32 * cell;
            painter.rect_filled(
                egui::Rect::from_min_size(
                    rect.min + egui::vec2(x, y),
                    egui::vec2(cell + 0.5, cell + 0.5),
                ),
                0.0,
                egui::Color32::BLACK,
            );
        }
    }
}

impl Window {
    fn paired(&mut self, ui: &mut egui::Ui, snap: &Snapshot, property: &str, computer: &str) {
        let l = self.lang;
        if snap.server == "revoked" {
            ui.vertical_centered(|ui| {
                ui.add_space(40.0);
                ui.label(
                    egui::RichText::new(t(l, "revoked"))
                        .color(egui::Color32::from_rgb(0xb4, 0x3c, 0x2a)),
                );
                ui.add_space(12.0);
                if ui.button(t(l, "pair_again")).clicked() {
                    send(Request::Reset);
                }
            });
            return;
        }

        let (dot, text) = match snap.server.as_str() {
            "online" => (egui::Color32::from_rgb(0x2e, 0x9e, 0x4f), t(l, "online")),
            "connecting" => (
                egui::Color32::from_rgb(0xc8, 0x8a, 0x12),
                t(l, "connecting"),
            ),
            _ => (egui::Color32::from_rgb(0xc4, 0x3d, 0x2e), t(l, "offline")),
        };
        egui::Grid::new("status")
            .num_columns(2)
            .spacing([16.0, 10.0])
            .show(ui, |ui| {
                ui.label(egui::RichText::new(t(l, "property")).weak());
                // Cut to the window's width, the whole name in the tooltip: a long one would push the buttons out.
                let name = egui::RichText::new(property).strong().size(16.0);
                ui.add(egui::Label::new(name).truncate());
                ui.end_row();
                ui.label(egui::RichText::new(t(l, "server")).weak());
                ui.horizontal(|ui| {
                    let (r, _) =
                        ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                    ui.painter().circle_filled(r.center(), 5.0, dot);
                    ui.label(text);
                });
                ui.end_row();
                if snap.queue > 0 {
                    ui.label(egui::RichText::new(t(l, "queue")).weak());
                    ui.label(snap.queue.to_string());
                    ui.end_row();
                }
                ui.label(egui::RichText::new(t(l, "device")).weak());
                ui.add(egui::Label::new(computer).truncate());
                ui.end_row();
                if let Some(s) = &snap.last_scan {
                    ui.label(egui::RichText::new(t(l, "last_scan")).weak());
                    let at = s.at.with_timezone(&chrono::Local).format("%H:%M");
                    let how = match s.state {
                        ScanState::Waiting => "scan_waiting",
                        ScanState::Sent => "scan_sent",
                        ScanState::Rejected => "scan_rejected",
                        ScanState::Failed => "scan_failed",
                    };
                    let text = egui::RichText::new(format!("{at} · {}", t(l, how)));
                    let bad = matches!(s.state, ScanState::Rejected | ScanState::Failed);
                    let text = if bad { text.color(RED) } else { text };
                    ui.add(egui::Label::new(text).wrap());
                    ui.end_row();
                }
            });
        if let Some(e) = snap.last_scan.as_ref().and_then(|s| s.error.as_ref()) {
            ui.label(egui::RichText::new(t(l, crate::capture::advice(e))).color(RED))
                .on_hover_text(e);
        }
        if snap.clock_off {
            ui.label(egui::RichText::new(t(l, "clock_off")).color(RED));
        }
        ui.add_space(16.0);
        self.devices(ui, &snap.devices);
        ui.add_space(16.0);
        if self.confirm {
            ui.label(t(l, "sign_out_ask"));
            if snap.queue > 0 {
                let unsent = t(l, "sign_out_unsent").replace("{n}", &snap.queue.to_string());
                ui.label(egui::RichText::new(unsent).color(RED));
            }
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new(t(l, "yes")).color(egui::Color32::WHITE),
                        )
                        .fill(egui::Color32::from_rgb(0xc4, 0x3d, 0x2e)),
                    )
                    .clicked()
                {
                    self.confirm = false;
                    send(Request::SignOut);
                }
                if ui.button(t(l, "cancel")).clicked() {
                    self.confirm = false;
                }
            });
        } else if ui
            .add(egui::Button::new(t(l, "sign_out")).stroke(egui::Stroke::new(1.0, ACCENT)))
            .clicked()
        {
            self.confirm = true;
        }
    }
}

impl Window {
    fn devices(&mut self, ui: &mut egui::Ui, list: &[Device]) {
        let l = self.lang;
        ui.label(egui::RichText::new(t(l, "devices")).strong());
        ui.add_space(4.0);
        if list.is_empty() {
            ui.label(egui::RichText::new(t(l, "no_devices")).weak());
            return;
        }
        egui::ScrollArea::vertical()
            .max_height(220.0)
            .show(ui, |ui| {
                for d in list {
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let advice = d.error.as_deref().map(crate::capture::advice);
                        let busy = advice == Some("err_busy");
                        let (dot, text) = match (d.paired, d.status) {
                            (_, Status::NeedsDriver) => (
                                egui::Color32::from_rgb(0xc8, 0x8a, 0x12),
                                t(l, "st_needs_driver"),
                            ),
                            (false, _) => (egui::Color32::GRAY, t(l, "st_found")),
                            (true, Status::Connected) if d.ready => {
                                (egui::Color32::from_rgb(0x2e, 0x9e, 0x4f), t(l, "st_ready"))
                            }
                            (true, Status::Connected) => (
                                egui::Color32::from_rgb(0xc8, 0x8a, 0x12),
                                t(l, "st_checking"),
                            ),
                            (true, Status::Disconnected) => {
                                (egui::Color32::GRAY, t(l, "st_disconnected"))
                            }
                            (true, Status::Error) if d.busy_with.is_some() || busy => {
                                (egui::Color32::from_rgb(0xc4, 0x3d, 0x2e), t(l, "st_busy"))
                            }
                            (true, Status::Error) => {
                                (egui::Color32::from_rgb(0xc4, 0x3d, 0x2e), t(l, "st_error"))
                            }
                        };
                        ui.horizontal(|ui| {
                            let (r, _) = ui
                                .allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                            ui.painter().circle_filled(r.center(), 5.0, dot);
                            ui.vertical(|ui| {
                                ui.label(egui::RichText::new(&d.name).strong());
                                let kind = t(l, &format!("kind_{}", d.kind));
                                let status = ui.label(format!("{kind} · {text}"));
                                if let Some(e) = &d.error {
                                    status.on_hover_text(e);
                                }
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if !d.paired {
                                        if d.status != Status::NeedsDriver
                                            && ui.button(t(l, "pair_device")).clicked()
                                        {
                                            send(Request::PairDevice {
                                                model: d.model.clone(),
                                                key: d.key.clone(),
                                            });
                                        }
                                    } else if self.forgetting.as_deref() == Some(d.uid.as_str()) {
                                        if ui.button(t(l, "cancel")).clicked() {
                                            self.forgetting = None;
                                        }
                                        if ui
                                            .button(
                                                egui::RichText::new(t(l, "forget")).color(
                                                    egui::Color32::from_rgb(0xc4, 0x3d, 0x2e),
                                                ),
                                            )
                                            .clicked()
                                        {
                                            send(Request::Forget { uid: d.uid.clone() });
                                            self.forgetting = None;
                                        }
                                    } else if ui.small_button(t(l, "forget")).clicked() {
                                        self.forgetting = Some(d.uid.clone());
                                    }
                                },
                            );
                        });
                        if self.forgetting.as_deref() == Some(d.uid.as_str()) {
                            ui.label(egui::RichText::new(t(l, "forget_ask")).small());
                        }
                        if let Some(app) = &d.busy_with {
                            ui.label(
                                egui::RichText::new(t(l, "busy_with").replace("{app}", app))
                                    .small(),
                            );
                        } else if let (Status::Error, Some(key)) = (d.status, advice) {
                            ui.label(egui::RichText::new(t(l, key)).small());
                        }
                        if d.status == Status::NeedsDriver {
                            match &d.download {
                                Some(url) => {
                                    ui.hyperlink_to(t(l, "download_driver"), url);
                                }
                                None => {
                                    ui.label(egui::RichText::new(t(l, "no_driver_link")).small());
                                }
                            }
                        }
                    });
                }
            });
    }
}

/// Download progress, then the Restart button; the service swaps the exe when it is pressed.
fn update_banner(ui: &mut egui::Ui, l: Lang, status: &crate::updater::Status) {
    use crate::updater::Status;
    match status {
        Status::Idle => {}
        Status::Downloading {
            version,
            done,
            total,
        } => {
            let mb = |b: u64| b as f32 / 1_048_576.0;
            let (fraction, size) = match total {
                Some(t) if *t > 0 => (
                    Some(*done as f32 / *t as f32),
                    format!("{:.1} / {:.1} MB", mb(*done), mb(*t)),
                ),
                _ => (None, format!("{:.1} MB", mb(*done))),
            };
            ui.add_space(6.0);
            let mut bar = egui::ProgressBar::new(fraction.unwrap_or(0.0))
                .text(size)
                .fill(ACCENT);
            if fraction.is_none() {
                bar = bar.animate(true);
            }
            ui.add(bar);
            ui.label(
                egui::RichText::new(format!("{} {version}", t(l, "update_downloading"))).small(),
            );
        }
        Status::Ready { version } => {
            ui.add_space(6.0);
            if ui
                .add(
                    egui::Button::new(
                        egui::RichText::new(t(l, "update_restart")).color(egui::Color32::WHITE),
                    )
                    .fill(ACCENT),
                )
                .clicked()
            {
                send(Request::ApplyUpdate);
            }
            ui.label(egui::RichText::new(format!("{} {version}", t(l, "update_ready"))).strong());
        }
        Status::Failed { error, .. } => {
            ui.label(egui::RichText::new(t(l, "update_failed")).weak().small())
                .on_hover_text(error);
        }
    }
    ui.add_space(4.0);
}
