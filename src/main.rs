#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(not(all(
    target_arch = "x86_64",
    any(target_os = "windows", target_os = "linux")
)))]
compile_error!("Only x86_64 Windows and Linux are supported.");

mod auth;
mod launcher;

use eframe::egui::{self, Color32, RichText};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

const BACKGROUND: Color32 = Color32::from_rgb(15, 17, 21);
const PANEL: Color32 = Color32::from_rgb(24, 27, 33);
const ACCENT: Color32 = Color32::from_rgb(46, 182, 125);
const MUTED: Color32 = Color32::from_rgb(140, 146, 158);

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("MC Launcher")
            .with_app_id("mc-launcher")
            .with_inner_size([720.0, 460.0])
            .with_resizable(false)
            .with_maximize_button(false)
            .with_decorations(false),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "MC Launcher",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

/// Messages from background threads to the UI.
enum Msg {
    Manifest(Result<launcher::Manifest, String>),
    Code(String, String),
    LoggedIn(Result<auth::Session, String>),
    Progress(String, f32),
    Launched,
    Finished(Result<(), String>),
}

#[derive(PartialEq, Clone, Copy)]
enum State {
    Idle,
    SigningIn,
    Preparing,
    Running,
}

struct App {
    http: reqwest::blocking::Client,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    state: State,
    manifest: Option<launcher::Manifest>,
    loading_versions: bool,
    session: Option<auth::Session>,
    device_code: Option<(String, String)>,
    cancel_login: Arc<AtomicBool>,
    status: String,
    progress: f32,
    selected: String,
    snapshots: bool,
    ram_mb: u32,
    client_id: String,
    java_path: String,
}

/// Preferences only. Login tokens are deliberately not stored.
fn settings_path() -> std::path::PathBuf {
    launcher::data_dir().join("settings.json")
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.selection.bg_fill = ACCENT;
        visuals.selection.stroke.color = Color32::WHITE;
        visuals.slider_trailing_fill = true;
        cc.egui_ctx.set_visuals(visuals);

        let saved: Value = std::fs::read_to_string(settings_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let text = |key: &str| saved[key].as_str().unwrap_or_default().to_owned();
        let mut client_id = text("client_id");
        if client_id.is_empty() {
            client_id = option_env!("MC_CLIENT_ID").unwrap_or_default().to_owned();
        }

        let http = reqwest::blocking::Client::builder()
            .user_agent(concat!("mc-launcher/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(600))
            .build()
            .expect("failed to create HTTP client");

        let (tx, rx) = channel();
        let mut app = Self {
            http,
            tx,
            rx,
            state: State::Idle,
            manifest: None,
            loading_versions: false,
            session: None,
            device_code: None,
            cancel_login: Arc::default(),
            status: "Sign in to play".into(),
            progress: 0.0,
            selected: text("version"),
            snapshots: saved["snapshots"].as_bool().unwrap_or(false),
            ram_mb: saved["ram_mb"].as_u64().unwrap_or(4096).clamp(1024, 16384) as u32,
            client_id,
            java_path: text("java_path"),
        };
        app.load_versions(&cc.egui_ctx);
        app
    }

    fn save_settings(&self) {
        let json = json!({
            "client_id": self.client_id.trim(),
            "java_path": self.java_path.trim(),
            "version": self.selected,
            "snapshots": self.snapshots,
            "ram_mb": self.ram_mb,
        });
        let _ = std::fs::create_dir_all(launcher::data_dir());
        let _ = std::fs::write(settings_path(), json.to_string());
    }

    /// Runs `job` on a background thread; `send` delivers a message and wakes the UI.
    fn spawn(
        &self,
        ctx: &egui::Context,
        job: impl FnOnce(reqwest::blocking::Client, &(dyn Fn(Msg) + Sync)) + Send + 'static,
    ) {
        let (http, tx, ctx) = (self.http.clone(), self.tx.clone(), ctx.clone());
        thread::spawn(move || {
            job(http, &|msg| {
                let _ = tx.send(msg);
                ctx.request_repaint();
            });
        });
    }

    fn load_versions(&mut self, ctx: &egui::Context) {
        self.loading_versions = true;
        self.spawn(ctx, |http, send| {
            send(Msg::Manifest(launcher::fetch_manifest(&http)))
        });
    }

    fn sign_in(&mut self, ctx: &egui::Context) {
        let client_id = self.client_id.trim().to_owned();
        if client_id.is_empty() {
            self.status = "Enter your Azure application (client) ID first".into();
            return;
        }
        self.save_settings();
        self.state = State::SigningIn;
        self.status = "Contacting Microsoft...".into();
        self.cancel_login = Arc::default();
        let cancel = self.cancel_login.clone();
        self.spawn(ctx, move |http, send| {
            let result = auth::login(
                &http,
                &client_id,
                &cancel,
                |code, url| {
                    let _ = open::that(&url);
                    send(Msg::Code(code, url));
                },
                |status| send(Msg::Progress(status.to_owned(), 0.0)),
            );
            send(Msg::LoggedIn(result));
        });
    }

    fn play(&mut self, ctx: &egui::Context) {
        let Some(session) = self.session.clone() else {
            return;
        };
        if Instant::now() >= session.expires_at {
            self.session = None;
            self.status = "Your session expired. Sign in again.".into();
            return;
        }
        let Some(version) = self
            .manifest
            .as_ref()
            .and_then(|m| m.versions.iter().find(|v| v.id == self.selected))
            .cloned()
        else {
            return;
        };
        self.save_settings();
        self.state = State::Preparing;
        self.progress = 0.0;
        let opts = launcher::LaunchOptions {
            version,
            session,
            client_id: self.client_id.trim().to_owned(),
            ram_mb: self.ram_mb,
            java_path: self.java_path.clone(),
        };
        self.spawn(ctx, move |http, send| {
            let result = launcher::launch(&http, &opts, &|text, p| send(Msg::Progress(text, p)))
                .and_then(|mut child| {
                    send(Msg::Launched);
                    let status = child.wait().map_err(|e| e.to_string())?;
                    if status.success() {
                        Ok(())
                    } else {
                        let log = launcher::data_dir().join("game").join("launcher-game.log");
                        Err(format!(
                            "Minecraft exited with {status}. See {}",
                            log.display()
                        ))
                    }
                });
            send(Msg::Finished(result));
        });
    }

    fn receive(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Manifest(result) => {
                    self.loading_versions = false;
                    match result {
                        Ok(manifest) => {
                            if !manifest.versions.iter().any(|v| v.id == self.selected) {
                                self.selected = manifest.latest_release.clone();
                            }
                            self.manifest = Some(manifest);
                        }
                        Err(e) => self.status = e,
                    }
                }
                Msg::Code(code, url) => {
                    self.status = "Waiting for you to approve the sign-in...".into();
                    self.device_code = Some((code, url));
                }
                Msg::LoggedIn(result) => {
                    self.state = State::Idle;
                    self.device_code = None;
                    match result {
                        Ok(session) => {
                            self.status = "Ready to play".into();
                            self.session = Some(session);
                        }
                        Err(e) => self.status = e,
                    }
                }
                Msg::Progress(text, progress) => {
                    self.status = text;
                    self.progress = progress;
                }
                Msg::Launched => {
                    self.state = State::Running;
                    self.status = "Minecraft is running".into();
                }
                Msg::Finished(result) => {
                    self.state = State::Idle;
                    self.status = result.err().unwrap_or_else(|| "Ready to play".into());
                }
            }
        }
    }

    fn title_bar(&mut self, ui: &mut egui::Ui) {
        let rect = ui.max_rect();
        // Registered before the buttons, so the buttons take priority over dragging.
        let drag = ui.interact(
            rect,
            ui.scope_id().with("drag"),
            egui::Sense::click_and_drag(),
        );
        if drag.drag_started_by(egui::PointerButton::Primary) {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        ui.horizontal_centered(|ui| {
            ui.add_space(14.0);
            ui.add(
                egui::Label::new(RichText::new("MC LAUNCHER").strong().color(ACCENT))
                    .selectable(false),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(8.0);
                let button = |text: &str| {
                    egui::Button::new(text)
                        .frame(false)
                        .min_size(egui::vec2(28.0, 24.0))
                };
                if ui.add(button("X")).on_hover_text("Close").clicked() {
                    self.save_settings();
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.add(button("_")).on_hover_text("Minimize").clicked() {
                    ui.ctx()
                        .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                }
            });
        });
    }

    fn account(&mut self, ui: &mut egui::Ui) {
        if let Some(session) = &self.session {
            let mut sign_out = false;
            ui.horizontal(|ui| {
                ui.label(RichText::new(&session.username).size(22.0).strong());
                sign_out = ui
                    .add_enabled(self.state == State::Idle, egui::Button::new("Sign out"))
                    .clicked();
            });
            ui.label(RichText::new(&session.uuid).small().color(MUTED));
            if sign_out {
                self.session = None;
                self.status = "Sign in to play".into();
            }
        } else if let Some((code, url)) = &self.device_code {
            ui.label("Enter this code on the Microsoft page:");
            ui.horizontal(|ui| {
                ui.label(RichText::new(code).size(24.0).monospace().strong());
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(code.clone());
                }
                if ui.button("Open page").clicked() {
                    let _ = open::that(url);
                }
                if ui.button("Cancel").clicked() {
                    self.cancel_login.store(true, Ordering::Relaxed);
                }
            });
            ui.label(RichText::new(url).small().color(MUTED));
        } else {
            let idle = self.state == State::Idle;
            if ui
                .add_enabled(idle, egui::Button::new("Sign in with Microsoft"))
                .clicked()
            {
                self.sign_in(ui.ctx());
            }
        }
    }

    fn version_row(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Version");
            egui::ComboBox::from_id_salt("version")
                .width(200.0)
                .height(220.0)
                .selected_text(match (self.selected.as_str(), self.loading_versions) {
                    (_, true) => "Loading...",
                    ("", false) => "Unavailable",
                    (id, false) => id,
                })
                .show_ui(ui, |ui| {
                    let Some(manifest) = &self.manifest else {
                        return;
                    };
                    for v in &manifest.versions {
                        if self.snapshots || v.kind == "release" {
                            ui.selectable_value(&mut self.selected, v.id.clone(), &v.id);
                        }
                    }
                });
            if ui.checkbox(&mut self.snapshots, "Snapshots").changed()
                && !self.snapshots
                && let Some(m) = &self.manifest
                && m.versions
                    .iter()
                    .any(|v| v.id == self.selected && v.kind != "release")
            {
                self.selected = m.latest_release.clone();
            }
            if self.manifest.is_none() && !self.loading_versions && ui.button("Retry").clicked() {
                self.load_versions(ui.ctx());
            }
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.receive();

        egui::Panel::top("title")
            .exact_size(38.0)
            .show_separator_line(false)
            .frame(egui::Frame::NONE.fill(PANEL))
            .show(ui, |ui| self.title_bar(ui));

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(BACKGROUND).inner_margin(20.0))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;

                egui::Frame::NONE
                    .fill(PANEL)
                    .corner_radius(8.0)
                    .inner_margin(14.0)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_min_height(70.0);
                        self.account(ui);
                    });

                let editable = self.state == State::Idle;
                ui.add_enabled_ui(editable, |ui| {
                    self.version_row(ui);
                    ui.horizontal(|ui| {
                        ui.label("RAM");
                        ui.spacing_mut().slider_width = 300.0;
                        ui.add(
                            egui::Slider::new(&mut self.ram_mb, 1024..=16384)
                                .step_by(512.0)
                                .suffix(" MB"),
                        );
                    });
                    egui::CollapsingHeader::new("Settings")
                        .default_open(self.client_id.is_empty())
                        .show(ui, |ui| {
                            egui::Grid::new("settings").num_columns(2).show(ui, |ui| {
                                ui.label("Azure client ID");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.client_id)
                                        .desired_width(420.0),
                                );
                                ui.end_row();
                                ui.label("Java path");
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.java_path)
                                        .hint_text("auto-detect")
                                        .desired_width(420.0),
                                );
                                ui.end_row();
                            });
                        });
                });

                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    let label = match self.state {
                        State::Preparing => "PREPARING...",
                        State::Running => "RUNNING",
                        _ => "PLAY",
                    };
                    let enabled = self.state == State::Idle
                        && self.session.is_some()
                        && self.manifest.is_some();
                    let play = egui::Button::new(
                        RichText::new(label)
                            .size(24.0)
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(ACCENT)
                    .corner_radius(8.0)
                    .min_size(egui::vec2(280.0, 54.0));
                    if ui.add_enabled(enabled, play).clicked() {
                        self.play(ui.ctx());
                    }
                    if self.state == State::Preparing {
                        ui.add(
                            egui::ProgressBar::new(self.progress)
                                .desired_height(8.0)
                                .fill(ACCENT),
                        );
                    }
                    egui::ScrollArea::vertical()
                        .max_height(44.0)
                        .show(ui, |ui| {
                            ui.label(RichText::new(&self.status).color(MUTED));
                        });
                });
            });
    }
}
