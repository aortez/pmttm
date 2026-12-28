//! Native `egui` workbench for Prusa CORE One+ (`pmttmd`) with docked Playtime
//! Operator Chat (`playtime-chat-ui`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::process::Command;

use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CornerRadius, FontId, Layout, Margin, Pos2, RichText,
    Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, pos2, vec2,
};
use pmttm_core::{
    AddNoteRequest, FileListResponse, RunDetailResponse, RunMetadata, RunOutcome,
    SafetyUpdateRequest, StatusResponse, TelemetryPoint, default_data_dir,
};

use crate::chat_dock::{ChatDock, ChatDockConfig, pmttm_chat_theme};
use crate::worker::{DaemonWorker, DecodedImage, UiCommand, WorkerEvent};

const MAX_TEMP_HISTORY: usize = 120;

const BG_CANVAS: Color32 = Color32::from_rgb(13, 22, 32);
const BG_PANEL: Color32 = Color32::from_rgb(10, 17, 24);
const BG_CARD: Color32 = Color32::from_rgb(17, 28, 39);
const BG_INSET: Color32 = Color32::from_rgb(11, 19, 27);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(36, 52, 66);
const INK_PRIMARY: Color32 = Color32::from_rgb(230, 238, 245);
const INK_SECONDARY: Color32 = Color32::from_rgb(156, 176, 194);
const INK_MUTED: Color32 = Color32::from_rgb(105, 126, 145);
const TEAL: Color32 = Color32::from_rgb(105, 227, 206);
const EMERALD: Color32 = Color32::from_rgb(80, 210, 150);
const AMBER: Color32 = Color32::from_rgb(245, 185, 80);
const ORANGE: Color32 = Color32::from_rgb(248, 138, 72);
const ROSE: Color32 = Color32::from_rgb(235, 92, 102);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkbenchTab {
    Live,
    Runs,
}

#[derive(Clone, Debug)]
pub struct DesktopConfig {
    pub daemon_url: String,
    pub camera_live: bool,
    pub chat: ChatDockConfig,
    pub offline_test: bool,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            daemon_url: pmttm_core::DEFAULT_DAEMON_URL.to_owned(),
            camera_live: true,
            chat: ChatDockConfig {
                open_on_start: true,
                ..Default::default()
            },
            offline_test: false,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct TempSample {
    nozzle: f64,
    bed: f64,
}

pub struct PmttmApp {
    daemon_url: String,
    worker: Option<DaemonWorker>,
    tab: WorkbenchTab,
    chat: ChatDock,
    theme_applied: bool,

    status: Option<StatusResponse>,
    status_error: Option<String>,
    files: Option<FileListResponse>,
    files_error: Option<String>,
    runs: Vec<RunMetadata>,

    camera_live: bool,
    live_texture: Option<TextureHandle>,
    live_frame_meta: Option<(u32, u32, usize)>,
    live_camera_error: Option<String>,

    temp_history: VecDeque<TempSample>,

    upload_path_input: String,
    action_banner: Option<(bool, String)>,

    thumbnails: BTreeMap<String, TextureHandle>,
    thumbnail_order: VecDeque<String>,
    thumbnails_requested: BTreeSet<String>,

    selected_run_id: Option<String>,
    selected_run: Option<RunDetailResponse>,
    selected_run_telemetry: Vec<TelemetryPoint>,
    run_frame_index: usize,
    run_frame_textures: BTreeMap<String, TextureHandle>,
    run_frame_order: VecDeque<String>,
    run_frame_requested: BTreeSet<String>,
    note_draft: String,
    note_rating: u8,
    note_outcome_idx: usize,
}

impl PmttmApp {
    pub fn new(ctx: &egui::Context, config: DesktopConfig) -> Self {
        pmttm_chat_theme().apply(ctx);
        let worker = if config.offline_test {
            None
        } else {
            Some(DaemonWorker::spawn(
                config.daemon_url.clone(),
                config.camera_live,
                ctx.clone(),
            ))
        };
        Self {
            daemon_url: config.daemon_url,
            worker,
            tab: WorkbenchTab::Live,
            chat: ChatDock::new(config.chat),
            theme_applied: true,
            status: None,
            status_error: None,
            files: None,
            files_error: None,
            runs: Vec::new(),
            camera_live: config.camera_live,
            live_texture: None,
            live_frame_meta: None,
            live_camera_error: None,
            temp_history: VecDeque::with_capacity(MAX_TEMP_HISTORY),
            upload_path_input: String::new(),
            action_banner: None,
            thumbnails: BTreeMap::new(),
            thumbnail_order: VecDeque::new(),
            thumbnails_requested: BTreeSet::new(),
            selected_run_id: None,
            selected_run: None,
            selected_run_telemetry: Vec::new(),
            run_frame_index: 0,
            run_frame_textures: BTreeMap::new(),
            run_frame_order: VecDeque::new(),
            run_frame_requested: BTreeSet::new(),
            note_draft: String::new(),
            note_rating: 5,
            note_outcome_idx: 0,
        }
    }

    pub fn set_status_for_test(&mut self, status: StatusResponse) {
        self.status = Some(status);
    }

    pub fn set_runs_for_test(&mut self, runs: Vec<RunMetadata>) {
        self.selected_run_id = runs.first().map(|r| r.id.clone());
        self.selected_run = runs.first().cloned().map(|run| RunDetailResponse {
            run,
            frames: Vec::new(),
        });
        self.runs = runs;
    }

    pub fn set_tab(&mut self, tab: WorkbenchTab) {
        self.tab = tab;
    }

    pub fn chat_dock_mut(&mut self) -> &mut ChatDock {
        &mut self.chat
    }

    fn send_cmd(&self, cmd: UiCommand) {
        if let Some(w) = &self.worker {
            w.send(cmd);
        }
    }

    fn drain_worker_events(&mut self, ctx: &egui::Context) {
        let events = match &self.worker {
            Some(w) => w.poll(),
            None => return,
        };
        for ev in events {
            match ev {
                WorkerEvent::Status(Ok(st)) => {
                    let st = *st;
                    if let (Some(n), Some(b)) = (st.printer.temp_nozzle, st.printer.temp_bed) {
                        if self.temp_history.len() >= MAX_TEMP_HISTORY {
                            self.temp_history.pop_front();
                        }
                        self.temp_history
                            .push_back(TempSample { nozzle: n, bed: b });
                    }
                    self.status_error = None;
                    self.status = Some(st);
                }
                WorkerEvent::Status(Err(err)) => {
                    self.status_error = Some(err);
                }
                WorkerEvent::Files(Ok(list)) => {
                    self.files_error = None;
                    self.files = Some(list);
                }
                WorkerEvent::Files(Err(err)) => {
                    self.files_error = Some(err);
                }
                WorkerEvent::Runs(Ok(runs)) => {
                    let need_select = self.selected_run_id.is_none() && !runs.is_empty();
                    let first_id = runs.first().map(|r| r.id.clone());
                    self.runs = runs;
                    if need_select && let Some(id) = first_id {
                        self.selected_run_id = Some(id.clone());
                        self.send_cmd(UiCommand::LoadRun(id));
                    }
                }
                WorkerEvent::Runs(Err(_)) => {}
                WorkerEvent::RunDetail(Ok(boxed)) => {
                    let (detail, telem) = *boxed;
                    self.run_frame_index = detail.frames.len().saturating_sub(1);
                    self.selected_run = Some(detail);
                    self.selected_run_telemetry = telem;
                }
                WorkerEvent::RunDetail(Err(err)) => {
                    self.action_banner = Some((false, err));
                }
                WorkerEvent::LiveFrame(Ok(img)) => {
                    self.live_camera_error = None;
                    self.live_frame_meta = Some((img.width, img.height, img.bytes_len));
                    update_or_upload_texture(
                        ctx,
                        &mut self.live_texture,
                        "pmttm_live_camera",
                        &img,
                    );
                }
                WorkerEvent::LiveFrame(Err(err)) => {
                    self.live_camera_error = Some(err);
                }
                WorkerEvent::RunFrame {
                    key,
                    image: Ok(img),
                } => {
                    let tex = upload_texture(ctx, &format!("pmttm_run_frame_{key}"), &img);
                    insert_bounded_texture(
                        &mut self.run_frame_textures,
                        &mut self.run_frame_order,
                        &mut self.run_frame_requested,
                        key,
                        tex,
                        MAX_RUN_FRAME_TEXTURES,
                    );
                }
                WorkerEvent::RunFrame { .. } => {}
                WorkerEvent::Thumbnail {
                    path,
                    image: Ok(img),
                } => {
                    let tex = upload_texture(ctx, &format!("pmttm_thumb_{path}"), &img);
                    insert_bounded_texture(
                        &mut self.thumbnails,
                        &mut self.thumbnail_order,
                        &mut self.thumbnails_requested,
                        path,
                        tex,
                        MAX_THUMBNAIL_TEXTURES,
                    );
                }
                WorkerEvent::Thumbnail { .. } => {}
                WorkerEvent::Action(Ok(msg)) => {
                    self.action_banner = Some((true, msg));
                }
                WorkerEvent::Action(Err(err)) => {
                    self.action_banner = Some((false, err));
                }
            }
        }
    }

    fn render_top_bar(&mut self, ui: &mut Ui) {
        let state_str = self
            .status
            .as_ref()
            .map(|s| s.printer.normalized_state())
            .unwrap_or_else(|| "CONNECTING".into());
        let state_color = match state_str.as_str() {
            "PRINTING" => EMERALD,
            "PAUSED" | "ATTENTION" => AMBER,
            "ERROR" | "OFFLINE" => ROSE,
            "IDLE" | "FINISHED" | "STOPPED" => TEAL,
            _ => INK_MUTED,
        };

        let armed = self.status.as_ref().is_some_and(|s| s.safety.armed);
        let bed_clear = self
            .status
            .as_ref()
            .is_some_and(|s| s.safety.bed_clear_confirmed_at_ms.is_some());
        let active_print = self
            .status
            .as_ref()
            .is_some_and(|s| s.printer.is_active_print());

        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("PMTTM")
                    .font(FontId::monospace(14.0))
                    .strong()
                    .color(TEAL),
            );
            ui.label(
                RichText::new("Prusa CORE One+ Workbench")
                    .size(13.0)
                    .color(INK_PRIMARY),
            );
            ui.separator();

            // Chat drawer toggle pill
            let chat_label = if self.chat.open {
                "Chat".to_owned()
            } else if let Some(live) = self.chat.live_status() {
                format!("Chat ({live})")
            } else if self.chat.is_connected() {
                "Chat (live)".to_owned()
            } else {
                "Chat".to_owned()
            };
            if ui.selectable_label(self.chat.open, chat_label).clicked() {
                self.chat.open = !self.chat.open;
            }
            ui.separator();

            if ui
                .selectable_label(self.tab == WorkbenchTab::Live, "Live Workbench")
                .clicked()
            {
                self.tab = WorkbenchTab::Live;
            }
            let runs_label = format!("Recorded Runs ({})", self.runs.len());
            if ui
                .selectable_label(self.tab == WorkbenchTab::Runs, runs_label)
                .clicked()
            {
                self.tab = WorkbenchTab::Runs;
                self.send_cmd(UiCommand::RefreshRuns);
            }

            ui.separator();

            // Live printer state & temp telemetry pills
            pill(ui, &state_str, state_color);
            if let Some(st) = &self.status {
                let noz = format!(
                    "Noz {:.1}/{:.0}°C",
                    st.printer.temp_nozzle.unwrap_or(0.0),
                    st.printer.target_nozzle.unwrap_or(0.0)
                );
                let bed = format!(
                    "Bed {:.1}/{:.0}°C",
                    st.printer.temp_bed.unwrap_or(0.0),
                    st.printer.target_bed.unwrap_or(0.0)
                );
                let z = format!("Z {:.2}mm", st.printer.axis_z.unwrap_or(0.0));
                pill(ui, &noz, ORANGE);
                pill(ui, &bed, TEAL);
                pill(ui, &z, INK_SECONDARY);
                if let Some(rec) = &st.recording {
                    pill(ui, &format!("REC · {}f", rec.frame_count), ROSE);
                }
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // Emergency STOP button (always available when printing/paused)
                let stop_btn =
                    egui::Button::new(RichText::new("STOP Print").strong().color(Color32::WHITE))
                        .fill(Color32::from_rgb(175, 42, 52));
                if ui
                    .add_enabled(active_print, stop_btn)
                    .on_hover_text("Immediately cancel/stop the active print job (never arm-gated)")
                    .clicked()
                {
                    self.send_cmd(UiCommand::Stop);
                }

                if state_str == "PAUSED" {
                    if ui
                        .add_enabled(
                            armed,
                            egui::Button::new(RichText::new("Resume").color(EMERALD)),
                        )
                        .on_hover_text("Resume paused print (requires Arm Print)")
                        .clicked()
                    {
                        self.send_cmd(UiCommand::Resume);
                    }
                } else if ui
                    .add_enabled(
                        active_print,
                        egui::Button::new(RichText::new("Pause").color(AMBER)),
                    )
                    .clicked()
                {
                    self.send_cmd(UiCommand::Pause);
                }

                let bed_btn = egui::Button::new(
                    RichText::new(if bed_clear {
                        "Bed Clear ✓"
                    } else {
                        "Confirm Bed Clear"
                    })
                    .color(if bed_clear { EMERALD } else { INK_PRIMARY }),
                );
                if ui
                    .add(bed_btn)
                    .on_hover_text("Confirm build plate is clear before starting a print")
                    .clicked()
                {
                    self.send_cmd(UiCommand::SetSafety(SafetyUpdateRequest {
                        armed: None,
                        bed_clear: Some(!bed_clear),
                    }));
                }

                let arm_btn = egui::Button::new(
                    RichText::new(if armed { "Print Armed" } else { "Disarmed" })
                        .strong()
                        .color(if armed {
                            Color32::from_rgb(20, 26, 20)
                        } else {
                            INK_SECONDARY
                        }),
                )
                .fill(if armed {
                    AMBER
                } else {
                    Color32::from_rgb(28, 40, 52)
                });
                if ui
                    .add(arm_btn)
                    .on_hover_text("Toggle print-start/resume safety arming on pmttmd")
                    .clicked()
                {
                    self.send_cmd(UiCommand::SetSafety(SafetyUpdateRequest {
                        armed: Some(!armed),
                        bed_clear: None,
                    }));
                }
            });
        });

        if let Some(err) = &self.status_error {
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!("pmttmd unreachable ({}): {err}", self.daemon_url))
                    .size(11.5)
                    .color(ROSE),
            );
        } else if let Some((ok, msg)) = self.action_banner.clone() {
            ui.add_space(4.0);
            let col = if ok { EMERALD } else { ROSE };
            let mut dismiss = false;
            ui.horizontal(|ui| {
                ui.label(RichText::new(&msg).size(11.5).color(col));
                if ui.small_button("×").clicked() {
                    dismiss = true;
                }
            });
            if dismiss {
                self.action_banner = None;
            }
        }
    }

    fn render_live_workbench(&mut self, ui: &mut Ui) {
        let total_w = ui.available_width();
        let right_w = (total_w * 0.34).clamp(280.0, 420.0);
        let left_w = (total_w - right_w - 12.0).max(320.0);

        ui.horizontal_top(|ui| {
            // Left column: Camera feed + Active job + Temp chart
            ui.vertical(|ui| {
                ui.set_width(left_w);
                self.render_camera_card(ui);
                ui.add_space(10.0);
                self.render_job_and_temps_card(ui);
            });

            ui.add_space(12.0);

            // Right column: USB files, upload & start
            ui.vertical(|ui| {
                ui.set_width(right_w);
                self.render_files_card(ui);
            });
        });
    }

    fn render_camera_card(&mut self, ui: &mut Ui) {
        card_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("BUDDY3D CAMERA")
                        .font(FontId::monospace(11.5))
                        .strong()
                        .color(TEAL),
                );
                if let Some((w, h, bytes)) = self.live_frame_meta {
                    ui.label(
                        RichText::new(format!("· {w}×{h} · {:.0} KB", bytes as f64 / 1024.0))
                            .font(FontId::monospace(10.5))
                            .color(INK_MUTED),
                    );
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .small_button("Ask Chat: inspect")
                        .on_hover_text("Insert a camera inspection prompt into Operator Chat")
                        .clicked()
                    {
                        self.chat.queue_prompt(
                            "Inspect the current Buddy3D camera view with look and check get_status — tell me if the build plate is clear or how the active print looks."
                                .into(),
                        );
                    }
                    if ui.small_button("Save JPG").clicked() {
                        let dst = default_data_dir().join("latest-snapshot.jpg");
                        self.send_cmd(UiCommand::SaveSnapshot(dst));
                    }
                    let toggle = if self.camera_live {
                        "Live: ON"
                    } else {
                        "Live: OFF"
                    };
                    if ui.selectable_label(self.camera_live, toggle).clicked() {
                        self.camera_live = !self.camera_live;
                        self.send_cmd(UiCommand::SetCameraLive(self.camera_live));
                    }
                });
            });

            ui.add_space(6.0);
            let avail_w = ui.available_width();
            let view_h = (avail_w * 9.0 / 16.0).clamp(220.0, 440.0);
            let desired = vec2(avail_w, view_h);

            if let Some(tex) = &self.live_texture {
                let tex_sz = tex.size_vec2();
                let scale = (desired.x / tex_sz.x).min(desired.y / tex_sz.y);
                let draw_sz = tex_sz * scale;
                ui.centered_and_justified(|ui| {
                    ui.set_min_size(desired);
                    ui.image((tex.id(), draw_sz));
                });
            } else {
                let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
                let painter = ui.painter_at(rect);
                painter.rect_filled(rect, CornerRadius::same(6), BG_INSET);
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(6),
                    Stroke::new(1.0, BORDER_SUBTLE),
                    StrokeKind::Inside,
                );
                let msg = if !self.camera_live {
                    "Live camera paused — click Live: OFF to resume"
                } else if let Some(err) = &self.live_camera_error {
                    err.as_str()
                } else {
                    "Waiting for Buddy3D RTSP frame from pmttmd…"
                };
                painter.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    msg,
                    FontId::proportional(13.0),
                    INK_MUTED,
                );
            }
        });
    }

    fn render_job_and_temps_card(&mut self, ui: &mut Ui) {
        card_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(
                RichText::new("TELEMETRY & ACTIVE JOB")
                    .font(FontId::monospace(11.5))
                    .strong()
                    .color(TEAL),
            );
            ui.add_space(6.0);

            if let Some(st) = &self.status {
                if let Some(job) = &st.job {
                    let name = job
                        .display_name
                        .as_deref()
                        .or(job.file_name.as_deref())
                        .unwrap_or("Active print");
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(name).strong().color(INK_PRIMARY));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let rem = job.time_remaining_s.unwrap_or(0);
                            ui.label(
                                RichText::new(format!(
                                    "{:.1}% · {}m {:02}s left",
                                    job.progress,
                                    rem / 60,
                                    rem % 60
                                ))
                                .font(FontId::monospace(11.5))
                                .color(EMERALD),
                            );
                        });
                    });
                    let frac = (job.progress as f32 / 100.0).clamp(0.0, 1.0);
                    ui.add(egui::ProgressBar::new(frac).desired_width(ui.available_width()));
                    ui.add_space(6.0);
                } else {
                    ui.label(
                        RichText::new(format!(
                            "No active job · Printer: {} ({}) · Fans: hotend {} RPM, print {} RPM",
                            st.printer.hostname.as_deref().unwrap_or("CORE One+"),
                            st.printer.firmware.as_deref().unwrap_or("?"),
                            st.printer.fan_hotend.unwrap_or(0),
                            st.printer.fan_print.unwrap_or(0),
                        ))
                        .size(12.0)
                        .color(INK_SECONDARY),
                    );
                    ui.add_space(6.0);
                }
            }

            // Rolling temperature plot
            let plot_size = vec2(ui.available_width(), 96.0);
            let (rect, _) = ui.allocate_exact_size(plot_size, Sense::hover());
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, CornerRadius::same(4), BG_INSET);
            painter.rect_stroke(
                rect,
                CornerRadius::same(4),
                Stroke::new(1.0, BORDER_SUBTLE),
                StrokeKind::Inside,
            );

            let max_temp = 260.0_f64;
            for grid_t in [50.0, 100.0, 150.0, 200.0] {
                let y = rect.bottom() - ((grid_t / max_temp) as f32) * rect.height();
                painter.line_segment(
                    [pos2(rect.left(), y), pos2(rect.right(), y)],
                    Stroke::new(0.5, Color32::from_rgb(28, 42, 54)),
                );
            }

            if self.temp_history.len() >= 2 {
                let n = (self.temp_history.len() - 1) as f32;
                let pts = |getter: fn(&TempSample) -> f64| -> Vec<Pos2> {
                    self.temp_history
                        .iter()
                        .enumerate()
                        .map(|(i, s)| {
                            let x = rect.left() + (i as f32 / n) * rect.width();
                            let y = rect.bottom()
                                - ((getter(s).clamp(0.0, max_temp) / max_temp) as f32)
                                    * rect.height();
                            pos2(x, y)
                        })
                        .collect()
                };
                painter.add(egui::Shape::line(
                    pts(|s| s.nozzle),
                    Stroke::new(1.8, ORANGE),
                ));
                painter.add(egui::Shape::line(pts(|s| s.bed), Stroke::new(1.8, TEAL)));
            } else {
                painter.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "Collecting temperature history…",
                    FontId::monospace(11.0),
                    INK_MUTED,
                );
            }
            painter.text(
                pos2(rect.left() + 6.0, rect.top() + 6.0),
                Align2::LEFT_TOP,
                "Nozzle (orange) · Bed (teal) · 0–260 °C",
                FontId::monospace(10.0),
                INK_MUTED,
            );
        });
    }

    fn render_files_card(&mut self, ui: &mut Ui) {
        let armed = self.status.as_ref().is_some_and(|s| s.safety.armed);
        let bed_clear = self
            .status
            .as_ref()
            .is_some_and(|s| s.safety.bed_clear_confirmed_at_ms.is_some());
        let ready = self
            .status
            .as_ref()
            .is_some_and(|s| s.printer.is_ready_to_start());
        let can_start = armed && bed_clear && ready;

        card_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("USB PRINT FILES")
                        .font(FontId::monospace(11.5))
                        .strong()
                        .color(TEAL),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.small_button("Refresh").clicked() {
                        self.send_cmd(UiCommand::RefreshFiles);
                    }
                });
            });

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.upload_path_input)
                        .hint_text("/path/to/model.bgcode")
                        .desired_width((ui.available_width() - 78.0).max(80.0)),
                );
                if ui.button("Upload").clicked() && !self.upload_path_input.trim().is_empty() {
                    let local_path = PathBuf::from(self.upload_path_input.trim());
                    let remote_name = local_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("upload.bgcode")
                        .to_owned();
                    self.send_cmd(UiCommand::UploadFile {
                        local_path,
                        remote_name,
                    });
                }
            });

            if !can_start {
                ui.add_space(4.0);
                let hint = if !ready {
                    "Printer must be IDLE / FINISHED / STOPPED to start a print."
                } else if !armed {
                    "Click Disarmed -> Print Armed + Confirm Bed Clear in top bar to start."
                } else {
                    "Click Confirm Bed Clear in top bar after checking the plate."
                };
                ui.label(RichText::new(hint).size(10.5).color(INK_MUTED));
            }

            ui.add_space(6.0);
            ui.separator();
            ui.add_space(4.0);

            if let Some(err) = &self.files_error {
                ui.label(RichText::new(err).size(11.5).color(ROSE));
                return;
            }

            let files = self
                .files
                .as_ref()
                .map(|f| f.files.clone())
                .unwrap_or_default();

            egui::ScrollArea::vertical()
                .id_salt("pmttm_usb_files_scroll")
                .max_height((ui.available_height() - 16.0).max(200.0))
                .show(ui, |ui| {
                    if files.is_empty() {
                        ui.label(
                            RichText::new("No files on /usb/ (check USB stick).")
                                .size(12.0)
                                .color(INK_MUTED),
                        );
                    }
                    for f in files {
                        if f.file_type != "PRINT_FILE" {
                            continue;
                        }
                        if let Some(thumb) = &f.thumbnail_path
                            && !self.thumbnails.contains_key(thumb)
                            && !self.thumbnails_requested.contains(thumb)
                        {
                            self.thumbnails_requested.insert(thumb.clone());
                            self.send_cmd(UiCommand::FetchThumbnail(thumb.clone()));
                        }

                        egui::Frame::new()
                            .fill(BG_INSET)
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::same(8))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    if let Some(thumb) = &f.thumbnail_path
                                        && let Some(tex) = self.thumbnails.get(thumb)
                                    {
                                        ui.image((tex.id(), vec2(44.0, 44.0)));
                                    }
                                    ui.vertical(|ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&f.display_name)
                                                    .size(12.0)
                                                    .strong()
                                                    .color(INK_PRIMARY),
                                            )
                                            .wrap(),
                                        );
                                        ui.label(
                                            RichText::new(&f.path)
                                                .font(FontId::monospace(10.0))
                                                .color(INK_MUTED),
                                        );
                                        ui.horizontal(|ui| {
                                            if ui
                                                .add_enabled(
                                                    can_start,
                                                    egui::Button::new(
                                                        RichText::new("Start Print")
                                                            .size(11.0)
                                                            .color(EMERALD),
                                                    )
                                                    .small(),
                                                )
                                                .clicked()
                                            {
                                                self.send_cmd(UiCommand::StartPrint {
                                                    path: f.path.clone(),
                                                    bed_clear: true,
                                                });
                                            }
                                            if ui.small_button("Ask Chat").clicked() {
                                                self.chat.queue_prompt(format!(
                                                    "Inspect the build plate with look and check get_status; if it looks clear and ready, prepare to start printing {} ({}).",
                                                    f.display_name, f.path
                                                ));
                                            }
                                        });
                                    });
                                });
                            });
                        ui.add_space(6.0);
                    }
                });
        });
    }

    fn render_runs_tab(&mut self, ui: &mut Ui) {
        let total_w = ui.available_width();
        let list_w = (total_w * 0.34).clamp(260.0, 380.0);
        let detail_w = (total_w - list_w - 12.0).max(320.0);

        ui.horizontal_top(|ui| {
            // Left: list of recorded runs
            ui.vertical(|ui| {
                ui.set_width(list_w);
                card_frame().show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("RECORDED PRINT RUNS")
                                .font(FontId::monospace(11.5))
                                .strong()
                                .color(TEAL),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.small_button("Refresh").clicked() {
                                self.send_cmd(UiCommand::RefreshRuns);
                            }
                        });
                    });
                    ui.add_space(6.0);

                    let runs = self.runs.clone();
                    egui::ScrollArea::vertical()
                        .id_salt("pmttm_runs_list_scroll")
                        .max_height((ui.available_height() - 16.0).max(260.0))
                        .show(ui, |ui| {
                            if runs.is_empty() {
                                ui.label(
                                    RichText::new(
                                        "No runs recorded yet. Start a print and pmttmd will automatically log telemetry, layer frames, and timelapse.mp4 here.",
                                    )
                                    .size(12.0)
                                    .color(INK_MUTED),
                                );
                            }
                            for r in runs {
                                let selected =
                                    self.selected_run_id.as_deref() == Some(r.id.as_str());
                                let stroke_col = if selected { TEAL } else { BORDER_SUBTLE };
                                let resp = egui::Frame::new()
                                    .fill(if selected {
                                        Color32::from_rgb(22, 38, 52)
                                    } else {
                                        BG_INSET
                                    })
                                    .stroke(Stroke::new(1.0, stroke_col))
                                    .corner_radius(CornerRadius::same(6))
                                    .inner_margin(Margin::same(8))
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            outcome_pill(ui, r.outcome);
                                            ui.label(
                                                RichText::new(format!("{:.0}%", r.final_progress))
                                                    .font(FontId::monospace(10.5))
                                                    .color(INK_SECONDARY),
                                            );
                                            if r.timelapse_ready {
                                                ui.label(
                                                    RichText::new("MP4")
                                                        .font(FontId::monospace(10.0))
                                                        .color(TEAL),
                                                );
                                            }
                                            if let Some(stars) = r.rating {
                                                ui.label(
                                                    RichText::new(format!("{stars}★"))
                                                        .size(10.5)
                                                        .color(AMBER),
                                                );
                                            }
                                        });
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&r.display_name)
                                                    .size(12.0)
                                                    .strong()
                                                    .color(INK_PRIMARY),
                                            )
                                            .truncate(),
                                        );
                                        ui.label(
                                            RichText::new(format!(
                                                "{} · {} frames",
                                                r.id, r.frame_count
                                            ))
                                            .font(FontId::monospace(10.0))
                                            .color(INK_MUTED),
                                        );
                                    })
                                    .response
                                    .interact(Sense::click());

                                if resp.clicked() {
                                    self.selected_run_id = Some(r.id.clone());
                                    self.send_cmd(UiCommand::LoadRun(r.id));
                                }
                                ui.add_space(6.0);
                            }
                        });
                });
            });

            ui.add_space(12.0);

            // Right: selected run detail, frame scrubber, notes
            ui.vertical(|ui| {
                ui.set_width(detail_w);
                self.render_selected_run_detail(ui);
            });
        });
    }

    fn render_selected_run_detail(&mut self, ui: &mut Ui) {
        let Some(detail) = self.selected_run.clone() else {
            card_frame().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new("Select a recorded print run on the left to inspect its frames, telemetry, timelapse, and notes.")
                        .size(12.5)
                        .color(INK_MUTED),
                );
            });
            return;
        };

        let r = &detail.run;
        card_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                outcome_pill(ui, r.outcome);
                ui.label(
                    RichText::new(&r.display_name)
                        .size(14.0)
                        .strong()
                        .color(INK_PRIMARY),
                );
            });
            ui.horizontal_wrapped(|ui| {
                if ui
                    .small_button("Open review")
                    .on_hover_text("Build a review from the local recording and open it in your browser")
                    .clicked()
                {
                    self.send_cmd(UiCommand::OpenReview(r.id.clone()));
                }
                if r.timelapse_ready && ui.small_button("Open Timelapse").clicked() {
                    let mp4 = default_data_dir()
                        .join("runs")
                        .join(&r.id)
                        .join("timelapse.mp4");
                    let _ = Command::new("xdg-open").arg(&mp4).spawn();
                }
                if ui.small_button("Ask Chat to review").clicked() {
                    self.chat.queue_prompt(format!(
                        "Review recorded print run '{}' using get_run with latest_frame=true and summarize the outcome, temps, and visual quality.",
                        r.id
                    ));
                }
            });
            ui.label(
                RichText::new(format!(
                    "ID: {} · {:.1}% · duration {}s · max Z {:.2} mm · {} samples · {} frames",
                    r.id,
                    r.final_progress,
                    r.duration_s.unwrap_or(0),
                    r.max_z.unwrap_or(0.0),
                    r.sample_count,
                    detail.frames.len(),
                ))
                .font(FontId::monospace(10.5))
                .color(INK_SECONDARY),
            );

            ui.add_space(8.0);
            if !detail.frames.is_empty() {
                let max_idx = detail.frames.len() - 1;
                if self.run_frame_index > max_idx {
                    self.run_frame_index = max_idx;
                }
                let frame_name = detail.frames[self.run_frame_index].clone();
                let key = format!("{}/{}", r.id, frame_name);
                if !self.run_frame_textures.contains_key(&key)
                    && !self.run_frame_requested.contains(&key)
                {
                    self.run_frame_requested.insert(key.clone());
                    self.send_cmd(UiCommand::LoadRunFrame {
                        run_id: r.id.clone(),
                        frame_name: frame_name.clone(),
                    });
                }

                let avail_w = ui.available_width();
                let view_h = (avail_w * 9.0 / 16.0).clamp(180.0, 360.0);
                if let Some(tex) = self.run_frame_textures.get(&key) {
                    let sz = tex.size_vec2();
                    let scale = (avail_w / sz.x).min(view_h / sz.y);
                    ui.image((tex.id(), sz * scale));
                } else {
                    let (rect, _) = ui.allocate_exact_size(vec2(avail_w, view_h), Sense::hover());
                    ui.painter().rect_filled(rect, CornerRadius::same(6), BG_INSET);
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        format!("Loading {frame_name}…"),
                        FontId::monospace(11.5),
                        INK_MUTED,
                    );
                }

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Frame {}/{} ({frame_name})",
                            self.run_frame_index + 1,
                            detail.frames.len()
                        ))
                        .font(FontId::monospace(10.5))
                        .color(INK_SECONDARY),
                    );
                    if max_idx > 0 {
                        ui.add(egui::Slider::new(&mut self.run_frame_index, 0..=max_idx).show_value(false));
                    }
                });
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(6.0);

            ui.label(
                RichText::new("RUN NOTES & RATING")
                    .font(FontId::monospace(11.0))
                    .strong()
                    .color(TEAL),
            );
            for n in &r.notes {
                ui.label(
                    RichText::new(format!("[{}] {}", n.author, n.text))
                        .size(11.5)
                        .color(INK_PRIMARY),
                );
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.note_draft)
                        .hint_text("Add adhesion/quality note…")
                        .desired_width((ui.available_width() - 210.0).max(120.0)),
                );
                egui::ComboBox::from_id_salt("pmttm_note_outcome")
                    .width(86.0)
                    .selected_text(OUTCOME_LABELS[self.note_outcome_idx])
                    .show_ui(ui, |ui| {
                        for (i, label) in OUTCOME_LABELS.iter().enumerate() {
                            ui.selectable_value(&mut self.note_outcome_idx, i, *label);
                        }
                    });
                egui::ComboBox::from_id_salt("pmttm_note_rating")
                    .width(48.0)
                    .selected_text(format!("{}★", self.note_rating))
                    .show_ui(ui, |ui| {
                        for s in 1..=5u8 {
                            ui.selectable_value(&mut self.note_rating, s, format!("{s}★"));
                        }
                    });
                if ui.button("Save").clicked() && !self.note_draft.trim().is_empty() {
                    let outcome = match self.note_outcome_idx {
                        1 => Some(RunOutcome::Finished),
                        2 => Some(RunOutcome::Stopped),
                        3 => Some(RunOutcome::Failed),
                        _ => None,
                    };
                    self.send_cmd(UiCommand::AddNote {
                        run_id: r.id.clone(),
                        req: AddNoteRequest {
                            author: Some("operator".into()),
                            text: self.note_draft.trim().to_owned(),
                            outcome,
                            rating: Some(self.note_rating),
                        },
                    });
                    self.note_draft.clear();
                }
            });
        });
    }
}

const OUTCOME_LABELS: [&str; 4] = ["keep", "finished", "stopped", "failed"];

impl PmttmApp {
    /// Render the complete desktop workbench inside `ui` (shared by `eframe::App::ui`
    /// and headless `egui_kittest` UI tests).
    pub fn render_ui(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        if !self.theme_applied {
            pmttm_chat_theme().apply(&ctx);
            self.theme_applied = true;
        }
        if let Some(worker) = &self.worker {
            worker.mark_ui_active(self.tab == WorkbenchTab::Live);
        }
        self.drain_worker_events(&ctx);
        if !self.chat.open {
            self.chat.poll_background(&ctx);
        }

        egui::Panel::top("pmttm_top_bar")
            .frame(
                egui::Frame::NONE
                    .fill(BG_PANEL)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(12, 8)),
            )
            .show_inside(ui, |ui| {
                self.render_top_bar(ui);
            });

        if self.chat.open {
            let daemon_url = self.daemon_url.clone();
            egui::Panel::left("pmttm_chat_dock")
                .resizable(true)
                .default_size(400.0)
                .min_size(280.0)
                .max_size(640.0)
                .frame(
                    egui::Frame::NONE
                        .fill(BG_PANEL)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .inner_margin(Margin::same(10)),
                )
                .show_inside(ui, |ui| {
                    self.chat.show(ui, &daemon_url);
                });
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(BG_CANVAS)
                    .inner_margin(Margin::same(12)),
            )
            .show_inside(ui, |ui| match self.tab {
                WorkbenchTab::Live => self.render_live_workbench(ui),
                WorkbenchTab::Runs => self.render_runs_tab(ui),
            });
    }
}

impl eframe::App for PmttmApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.render_ui(ui);
    }
}

fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
}

fn pill(ui: &mut Ui, text: &str, color: Color32) {
    egui::Frame::new()
        .fill(BG_INSET)
        .stroke(Stroke::new(1.0, color.linear_multiply(0.5)))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(6, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .font(FontId::monospace(10.5))
                    .color(color),
            );
        });
}

fn outcome_pill(ui: &mut Ui, outcome: RunOutcome) {
    let (label, col) = match outcome {
        RunOutcome::InProgress => ("PRINTING", EMERALD),
        RunOutcome::Finished => ("FINISHED", TEAL),
        RunOutcome::Stopped => ("STOPPED", AMBER),
        RunOutcome::Failed => ("FAILED", ROSE),
        RunOutcome::Unknown => ("UNKNOWN", INK_MUTED),
    };
    pill(ui, label, col);
}

const MAX_RUN_FRAME_TEXTURES: usize = 16;
const MAX_THUMBNAIL_TEXTURES: usize = 128;

fn update_or_upload_texture(
    ctx: &egui::Context,
    slot: &mut Option<TextureHandle>,
    name: &str,
    img: &DecodedImage,
) {
    let color =
        ColorImage::from_rgba_unmultiplied([img.width as usize, img.height as usize], &img.rgba);
    if let Some(existing) = slot.as_mut() {
        existing.set(color, TextureOptions::LINEAR);
    } else {
        *slot = Some(ctx.load_texture(name, color, TextureOptions::LINEAR));
    }
}

fn insert_bounded_texture<T>(
    map: &mut BTreeMap<String, T>,
    order: &mut VecDeque<String>,
    requested: &mut BTreeSet<String>,
    key: String,
    value: T,
    max_entries: usize,
) {
    if map.contains_key(&key) {
        order.retain(|existing| existing != &key);
    }
    map.insert(key.clone(), value);
    order.push_back(key);
    while map.len() > max_entries {
        if let Some(oldest) = order.pop_front() {
            map.remove(&oldest);
            requested.remove(&oldest);
        } else {
            break;
        }
    }
}

fn upload_texture(ctx: &egui::Context, name: &str, img: &DecodedImage) -> TextureHandle {
    let color =
        ColorImage::from_rgba_unmultiplied([img.width as usize, img.height as usize], &img.rgba);
    ctx.load_texture(name, color, TextureOptions::LINEAR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_texture_cache_evicts_oldest_and_clears_requested() {
        let mut map = BTreeMap::new();
        let mut order = VecDeque::new();
        let mut requested = BTreeSet::new();

        for i in 0..24 {
            let key = format!("run/frame_{i:06}.jpg");
            requested.insert(key.clone());
            insert_bounded_texture(
                &mut map,
                &mut order,
                &mut requested,
                key,
                i,
                MAX_RUN_FRAME_TEXTURES,
            );
        }

        assert_eq!(map.len(), MAX_RUN_FRAME_TEXTURES);
        assert_eq!(order.len(), MAX_RUN_FRAME_TEXTURES);
        assert!(!map.contains_key("run/frame_000000.jpg"));
        assert!(!requested.contains("run/frame_000000.jpg"));
        assert!(map.contains_key("run/frame_000023.jpg"));
        assert!(requested.contains("run/frame_000023.jpg"));
    }
}
