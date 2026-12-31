//! Native `egui` workbench for Prusa CORE One+ (`pmttmd`) with docked Playtime
//! Operator Chat (`playtime-chat-ui`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CornerRadius, FontId, Layout, Margin, Pos2, RichText,
    Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Ui, pos2, vec2,
};
use pmttm_core::{
    AddNoteRequest, AlertSeverity, DEFAULT_DAEMON_URL, FileListResponse, LiveMetrics,
    RunDetailResponse, RunMetadata, RunOutcome, SafetyUpdateRequest, StatusResponse,
    TelemetryPoint, default_data_dir, is_3mf_project, is_3mf_with_slicer_config,
    is_sliceable_model,
};

use crate::chat_dock::{ChatDock, ChatDockConfig, pmttm_chat_theme};
use crate::settings::DesktopSettings;
use crate::worker::{DaemonWorker, DecodedImage, UiCommand, WorkerEvent};

const MAX_TEMP_HISTORY: usize = 120;
const OS_FULLSCREEN_ACK_TTL: Duration = Duration::from_secs(2);
const WORKBENCH_MARGIN: i8 = 12;
const MIN_CAMERA_WIDTH: f32 = 320.0;
const MIN_FILES_WIDTH: f32 = 280.0;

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
    pub slicer_bin_override: Option<PathBuf>,
    pub slicer_config_override: Option<PathBuf>,
    pub chat: ChatDockConfig,
    pub settings: DesktopSettings,
    pub settings_path: Option<PathBuf>,
    pub settings_load_failed: bool,
    pub startup_warning: Option<String>,
    pub offline_test: bool,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            daemon_url: DEFAULT_DAEMON_URL.to_owned(),
            camera_live: true,
            slicer_bin_override: None,
            slicer_config_override: None,
            chat: ChatDockConfig {
                open_on_start: true,
                ..Default::default()
            },
            settings: DesktopSettings::default(),
            settings_path: None,
            settings_load_failed: false,
            startup_warning: None,
            offline_test: false,
        }
    }
}

impl DesktopConfig {
    /// Construct a `DesktopConfig` directly from loaded [`DesktopSettings`]
    /// and its backing path (used in tests and embedded launches).
    pub fn from_settings(settings: DesktopSettings, settings_path: Option<PathBuf>) -> Self {
        let normalized = settings.normalized();
        Self {
            daemon_url: normalized.daemon_url.clone(),
            camera_live: normalized.camera_live,
            slicer_bin_override: None,
            slicer_config_override: None,
            chat: ChatDockConfig {
                profile: normalized.chat_profile.clone(),
                launcher: normalized.chat_launcher.clone(),
                playtime_chat_bin: normalized.chat_bin.clone(),
                state_dir: normalized.chat_state_dir.clone(),
                open_on_start: normalized.chat_open,
                ..Default::default()
            },
            settings: normalized,
            settings_path,
            settings_load_failed: false,
            startup_warning: None,
            offline_test: false,
        }
    }
}

#[derive(Clone, Debug)]
struct SettingsDraft {
    daemon_url: String,
    chat_profile: String,
    chat_launcher: String,
    chat_bin: String,
    chat_state_dir: String,
    slicer_bin: String,
    slicer_config: String,
    chat_open: bool,
    camera_live: bool,
}

impl SettingsDraft {
    fn from_settings(s: &DesktopSettings) -> Self {
        Self {
            daemon_url: s.daemon_url.clone(),
            chat_profile: s.chat_profile.clone().unwrap_or_default(),
            chat_launcher: s
                .chat_launcher
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            chat_bin: s
                .chat_bin
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            chat_state_dir: s
                .chat_state_dir
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            slicer_bin: s
                .slicer_bin
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            slicer_config: s
                .slicer_config
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            chat_open: s.chat_open,
            camera_live: s.camera_live,
        }
    }

    fn to_settings(&self) -> DesktopSettings {
        DesktopSettings {
            daemon_url: self.daemon_url.clone(),
            chat_profile: Some(self.chat_profile.clone()),
            chat_launcher: Some(PathBuf::from(&self.chat_launcher)),
            chat_bin: Some(PathBuf::from(&self.chat_bin)),
            chat_state_dir: Some(PathBuf::from(&self.chat_state_dir)),
            slicer_bin: Some(PathBuf::from(&self.slicer_bin)),
            slicer_config: Some(PathBuf::from(&self.slicer_config)),
            chat_open: self.chat_open,
            camera_live: self.camera_live,
        }
        .normalized()
    }
}

#[derive(Clone, Copy, Debug)]
struct TempSample {
    nozzle: f64,
    bed: f64,
}

pub struct PmttmApp {
    daemon_url: String,
    slicer_bin_override: Option<PathBuf>,
    slicer_config_override: Option<PathBuf>,
    cached_3mf_probe: Option<(PathBuf, bool)>,
    offline_test: bool,
    worker: Option<DaemonWorker>,
    tab: WorkbenchTab,
    chat: ChatDock,
    theme_applied: bool,

    settings: DesktopSettings,
    settings_path: Option<PathBuf>,
    settings_load_failed: bool,
    settings_open: bool,
    settings_draft: SettingsDraft,
    settings_feedback: Option<(bool, String)>,

    status: Option<StatusResponse>,
    status_error: Option<String>,
    files: Option<FileListResponse>,
    files_error: Option<String>,
    runs: Vec<RunMetadata>,

    camera_live: bool,
    camera_fullscreen: bool,
    restore_windowed_on_exit: bool,
    pending_os_transitions: VecDeque<(bool, Instant)>,
    last_viewport_fullscreen: Option<bool>,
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
        let settings = config.settings.normalized();
        let settings_draft = SettingsDraft::from_settings(&settings);
        let action_banner = config.startup_warning.map(|msg| (false, msg));
        Self {
            daemon_url: config.daemon_url,
            slicer_bin_override: config.slicer_bin_override,
            slicer_config_override: config.slicer_config_override,
            cached_3mf_probe: None,
            offline_test: config.offline_test,
            worker,
            tab: WorkbenchTab::Live,
            chat: ChatDock::new(config.chat),
            theme_applied: true,
            settings,
            settings_path: config.settings_path,
            settings_load_failed: config.settings_load_failed,
            settings_open: false,
            settings_draft,
            settings_feedback: None,
            status: None,
            status_error: None,
            files: None,
            files_error: None,
            runs: Vec::new(),
            camera_live: config.camera_live,
            camera_fullscreen: false,
            restore_windowed_on_exit: false,
            pending_os_transitions: VecDeque::new(),
            last_viewport_fullscreen: None,
            live_texture: None,
            live_frame_meta: None,
            live_camera_error: None,
            temp_history: VecDeque::with_capacity(MAX_TEMP_HISTORY),
            upload_path_input: String::new(),
            action_banner,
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

    pub fn set_action_banner_for_test(&mut self, ok: bool, message: String) {
        self.action_banner = Some((ok, message));
    }

    pub fn set_upload_path_for_test(&mut self, path: impl Into<String>) {
        self.upload_path_input = path.into();
        self.cached_3mf_probe = None;
    }

    pub fn effective_slicer_bin(&self) -> Option<&Path> {
        self.slicer_bin_override
            .as_deref()
            .or(self.settings.slicer_bin.as_deref())
    }

    pub fn effective_slicer_config(&self) -> Option<&Path> {
        self.slicer_config_override
            .as_deref()
            .or(self.settings.slicer_config.as_deref())
    }

    fn probe_3mf_has_config_cached(&mut self, path: &Path) -> bool {
        if let Some((cached_path, result)) = &self.cached_3mf_probe
            && cached_path == path
        {
            return *result;
        }
        let has_cfg = is_3mf_with_slicer_config(path);
        self.cached_3mf_probe = Some((path.to_path_buf(), has_cfg));
        has_cfg
    }

    pub fn set_runs_for_test(&mut self, runs: Vec<RunMetadata>) {
        self.selected_run_id = runs.first().map(|r| r.id.clone());
        self.selected_run = runs.first().cloned().map(|run| RunDetailResponse {
            run,
            frames: Vec::new(),
            video_segments: Vec::new(),
            alerts: Vec::new(),
        });
        self.runs = runs;
    }

    pub fn set_tab(&mut self, ctx: &egui::Context, tab: WorkbenchTab) {
        if tab != WorkbenchTab::Live {
            self.set_camera_fullscreen(ctx, false);
        }
        self.tab = tab;
    }

    pub fn is_camera_fullscreen(&self) -> bool {
        self.camera_fullscreen
    }

    pub fn set_live_frame_for_test(&mut self, ctx: &egui::Context, width: u32, height: u32) {
        let img = DecodedImage {
            rgba: vec![42u8; (width * height * 4) as usize],
            width,
            height,
            bytes_len: (width * height) as usize,
            captured_ms: 0,
        };
        self.live_frame_meta = Some((width, height, img.bytes_len));
        update_or_upload_texture(ctx, &mut self.live_texture, "pmttm_live_camera", &img);
    }

    pub fn set_live_camera_error_for_test(&mut self, err: Option<String>) {
        self.live_camera_error = err;
    }

    pub fn set_status_error_for_test(&mut self, err: Option<String>) {
        self.status_error = err;
    }

    pub fn set_files_for_test(&mut self, files: FileListResponse) {
        self.files = Some(files);
        self.files_error = None;
    }

    fn is_connecting(&self) -> bool {
        self.status.is_none() && self.status_error.is_none()
    }

    fn is_printer_reachable(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.printer_reachable) && self.status_error.is_none()
    }

    fn apply_status_update(&mut self, st: StatusResponse) {
        if st.printer_reachable
            && let (Some(n), Some(b)) = (st.printer.temp_nozzle, st.printer.temp_bed)
        {
            if self.temp_history.len() >= MAX_TEMP_HISTORY {
                self.temp_history.pop_front();
            }
            self.temp_history
                .push_back(TempSample { nozzle: n, bed: b });
        }
        self.status_error = None;
        self.status = Some(st);
    }

    fn set_camera_fullscreen(&mut self, ctx: &egui::Context, fullscreen: bool) {
        if self.camera_fullscreen == fullscreen {
            return;
        }
        let now = Instant::now();
        self.prune_expired_os_transitions(now);
        if fullscreen {
            let os_fs = ctx.input(|i| i.viewport().fullscreen);
            let pending_exit = self
                .pending_os_transitions
                .back()
                .is_some_and(|(target, _)| !*target);
            // Only treat an observed OS fullscreen state as WM-owned when we
            // are not awaiting confirmation of our own prior windowed exit.
            let wm_already_fullscreen = os_fs == Some(true) && !pending_exit;
            self.tab = WorkbenchTab::Live;
            self.camera_fullscreen = true;
            self.restore_windowed_on_exit = !wm_already_fullscreen;
            if !wm_already_fullscreen {
                self.pending_os_transitions.push_back((true, now));
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
            }
        } else {
            self.camera_fullscreen = false;
            if self.restore_windowed_on_exit {
                self.pending_os_transitions.push_back((false, now));
                ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
            }
            self.restore_windowed_on_exit = false;
        }
    }

    fn prune_expired_os_transitions(&mut self, now: Instant) {
        while let Some((_, sent_at)) = self.pending_os_transitions.front() {
            if now.saturating_duration_since(*sent_at) > OS_FULLSCREEN_ACK_TTL {
                self.pending_os_transitions.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn chat_dock_mut(&mut self) -> &mut ChatDock {
        &mut self.chat
    }

    fn send_cmd(&self, cmd: UiCommand) {
        if let Some(w) = &self.worker {
            w.send(cmd);
        }
    }

    fn persist_settings_quietly(&mut self) {
        if self.settings_load_failed {
            return;
        }
        let Some(path) = self.settings_path.as_deref() else {
            return;
        };
        if let Err(err) = self.settings.save(path) {
            self.action_banner = Some((false, err));
        }
    }

    fn open_settings_dialog(&mut self) {
        self.settings_draft = SettingsDraft::from_settings(&self.settings);
        let live_profile = self.chat.profile().trim();
        if !live_profile.is_empty() {
            self.settings_draft.chat_profile = live_profile.to_owned();
        }
        self.settings_feedback = None;
        self.settings_open = true;
    }

    fn save_settings_from_draft(&mut self, ctx: &egui::Context) {
        let next = self.settings_draft.to_settings();
        let saved_msg = if let Some(path) = self.settings_path.as_deref() {
            match next.save(path) {
                Ok(()) => {
                    self.settings_load_failed = false;
                    format!("Saved settings to {}", path.display())
                }
                Err(err) => {
                    self.settings_feedback = Some((false, err));
                    return;
                }
            }
        } else {
            "Applied settings (in-memory only)".to_owned()
        };

        let prev_slicer_bin = self.settings.slicer_bin.clone();
        let prev_slicer_config = self.settings.slicer_config.clone();
        self.settings = next.clone();
        self.settings_draft = SettingsDraft::from_settings(&next);
        // Preserve CLI/env launch overrides unless the user explicitly edited
        // that slicer field in the Settings dialog.
        if next.slicer_bin != prev_slicer_bin {
            self.slicer_bin_override = None;
        }
        if next.slicer_config != prev_slicer_config {
            self.slicer_config_override = None;
        }
        self.chat.apply_settings(
            next.chat_profile.clone(),
            next.chat_launcher.clone(),
            next.chat_bin.clone(),
            next.chat_state_dir.clone(),
        );

        if self.daemon_url != next.daemon_url {
            self.daemon_url = next.daemon_url.clone();
            self.status = None;
            self.status_error = None;
            self.files = None;
            self.files_error = None;
            self.runs.clear();
            self.temp_history.clear();
            self.live_texture = None;
            self.live_frame_meta = None;
            self.live_camera_error = None;
            self.thumbnails.clear();
            self.thumbnail_order.clear();
            self.thumbnails_requested.clear();
            self.selected_run_id = None;
            self.selected_run = None;
            self.selected_run_telemetry.clear();
            self.run_frame_textures.clear();
            self.run_frame_order.clear();
            self.run_frame_requested.clear();
            if !self.offline_test {
                self.worker = Some(DaemonWorker::spawn(
                    self.daemon_url.clone(),
                    self.camera_live,
                    ctx.clone(),
                ));
            }
        }

        self.settings_feedback = Some((true, saved_msg.clone()));
        self.action_banner = Some((true, saved_msg));
    }

    fn drain_worker_events(&mut self, ctx: &egui::Context) {
        let events = match &self.worker {
            Some(w) => w.poll(),
            None => return,
        };
        for ev in events {
            match ev {
                WorkerEvent::Status(Ok(st)) => {
                    self.apply_status_update(*st);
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
        ui.spacing_mut().item_spacing.y = 5.0;
        ui.spacing_mut().interact_size.y = 31.0;
        ui.horizontal(|ui| self.render_navigation(ui));
        ui.add(egui::Separator::default().spacing(1.0));

        let state_str = if self.status_error.is_some() {
            "OFFLINE".into()
        } else {
            match &self.status {
                Some(s) if !s.printer_reachable => "OFFLINE".into(),
                Some(s) => s.printer.normalized_state(),
                None => "CONNECTING".into(),
            }
        };
        // Lay out the controls first. Only telemetry can scroll if space runs out.
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), ui.spacing().interact_size.y),
            Layout::right_to_left(Align::Center),
            |ui| {
                self.render_print_controls(ui);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    egui::ScrollArea::horizontal()
                        .id_salt("pmttm_telemetry")
                        .min_scrolled_width(0.0)
                        .show(ui, |ui| self.render_telemetry(ui, &state_str));
                });
            },
        );

        if let Some(alert) = self.status.as_ref().and_then(|s| {
            s.health
                .as_ref()
                .and_then(|h| h.active_alerts.iter().find(|a| !a.acknowledged).cloned())
        }) {
            ui.add_space(4.0);
            let accent = match alert.severity {
                AlertSeverity::Critical => ROSE,
                AlertSeverity::Warning => AMBER,
                AlertSeverity::Info => TEAL,
            };
            let tag = match alert.severity {
                AlertSeverity::Critical => "CRITICAL",
                AlertSeverity::Warning => "WARNING",
                AlertSeverity::Info => "NOTICE",
            };
            egui::Frame::new()
                .fill(BG_INSET)
                .stroke(Stroke::new(1.0, accent.linear_multiply(0.75)))
                .corner_radius(CornerRadius::same(5))
                .inner_margin(Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), ui.spacing().interact_size.y),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            if ui
                                .small_button("Acknowledge")
                                .on_hover_text(
                                    "Dismiss this notification banner (does not disable opt-in auto-pause)",
                                )
                                .clicked()
                            {
                                self.send_cmd(UiCommand::AckAlert(alert.id.clone()));
                            }
                            if ui
                                .small_button("Ask Chat")
                                .on_hover_text(
                                    "Send this health alert to Operator Chat for inspection",
                                )
                                .clicked()
                            {
                                let ctx = ui.ctx().clone();
                                self.set_camera_fullscreen(&ctx, false);
                                self.chat.queue_prompt(format!(
                                    "A print-health alert fired ({tag} · {}): {}. Inspect the live Buddy3D camera with look and check get_status to advise whether to pause or continue.",
                                    alert.kind, alert.message
                                ));
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(tag)
                                        .font(FontId::monospace(10.5))
                                        .strong()
                                        .color(accent),
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&alert.message)
                                            .size(11.5)
                                            .color(INK_PRIMARY),
                                    )
                                    .truncate(),
                                );
                            });
                        },
                    );
                });
        }

        if let Some(err) = &self.status_error {
            ui.add_space(4.0);
            let msg = format!("pmttmd unreachable ({}): {err}", self.daemon_url);
            ui.add(egui::Label::new(RichText::new(&msg).size(11.5).color(ROSE)).truncate())
                .on_hover_text(&msg);
        } else if let Some(st) = &self.status
            && !st.printer_reachable
        {
            ui.add_space(4.0);
            let last_state = st.printer.normalized_state();
            let msg = match &st.last_printer_error {
                Some(err) => format!("Printer offline (last seen {last_state}): {err}"),
                None => format!(
                    "Printer offline (last seen {last_state}) — check printer power and network"
                ),
            };
            ui.add(egui::Label::new(RichText::new(&msg).size(11.5).color(ROSE)).truncate())
                .on_hover_text(&msg);
        }
        if let Some((ok, msg)) = self.action_banner.clone() {
            ui.add_space(4.0);
            let col = if ok { EMERALD } else { ROSE };
            let mut dismiss = false;
            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), ui.spacing().interact_size.y),
                Layout::right_to_left(Align::Center),
                |ui| {
                    if ui.small_button("×").clicked() {
                        dismiss = true;
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(RichText::new(&msg).size(11.5).color(col)).truncate(),
                        )
                        .on_hover_text(&msg);
                    });
                },
            );
            if dismiss {
                self.action_banner = None;
            }
        }
    }

    fn render_navigation(&mut self, ui: &mut Ui) {
        ui.label(
            RichText::new("PMTTM")
                .font(FontId::monospace(14.0))
                .strong()
                .color(TEAL),
        );
        ui.separator();

        // Chat drawer toggle pill
        let chat_visible = self.chat.open && !self.camera_fullscreen;
        let chat_label = if chat_visible {
            "Chat".to_owned()
        } else if let Some(live) = self.chat.live_status() {
            format!("Chat ({live})")
        } else if self.chat.is_connected() {
            "Chat (live)".to_owned()
        } else {
            "Chat".to_owned()
        };
        if ui.selectable_label(chat_visible, chat_label).clicked() {
            if self.camera_fullscreen {
                let ctx = ui.ctx().clone();
                self.set_camera_fullscreen(&ctx, false);
                if !self.chat.open {
                    self.chat.open = true;
                    self.settings.chat_open = true;
                    self.persist_settings_quietly();
                }
            } else {
                self.chat.open = !self.chat.open;
                self.settings.chat_open = self.chat.open;
                self.persist_settings_quietly();
            }
        }
        ui.separator();

        if ui
            .selectable_label(self.tab == WorkbenchTab::Live, "Live Workbench")
            .clicked()
        {
            let ctx = ui.ctx().clone();
            self.set_camera_fullscreen(&ctx, false);
            self.tab = WorkbenchTab::Live;
        }
        let runs_label = format!("Recorded Runs ({})", self.runs.len());
        if ui
            .selectable_label(self.tab == WorkbenchTab::Runs, runs_label)
            .clicked()
        {
            let ctx = ui.ctx().clone();
            self.set_camera_fullscreen(&ctx, false);
            self.tab = WorkbenchTab::Runs;
            self.send_cmd(UiCommand::RefreshRuns);
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .selectable_label(self.settings_open, "Settings")
                .on_hover_text(
                    "Configure persistent Playtime profile, daemon URL, and startup defaults",
                )
                .clicked()
            {
                if self.settings_open {
                    self.settings_open = false;
                } else {
                    self.open_settings_dialog();
                }
            }
        });
    }

    fn render_telemetry(&self, ui: &mut Ui, state_str: &str) {
        let state_color = match state_str {
            "PRINTING" => EMERALD,
            "PAUSED" | "ATTENTION" => AMBER,
            "ERROR" | "OFFLINE" => ROSE,
            "IDLE" | "FINISHED" | "STOPPED" => TEAL,
            _ => INK_MUTED,
        };
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
        let state_pill = pill(ui, state_str, state_color);
        if state_str == "OFFLINE" {
            let tip = if let Some(err) = &self.status_error {
                format!("pmttmd unreachable: {err}")
            } else if let Some(st) = &self.status {
                match &st.last_printer_error {
                    Some(err) => format!(
                        "Printer unreachable (last seen {}): {err}",
                        st.printer.normalized_state()
                    ),
                    None => format!(
                        "Printer unreachable (last seen {})",
                        st.printer.normalized_state()
                    ),
                }
            } else {
                "Printer unreachable".to_owned()
            };
            state_pill.on_hover_text(tip);
        }
        if let Some(st) = &self.status {
            if st.printer_reachable && self.status_error.is_none() {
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
                if let Some((label, color, tooltip)) =
                    st.metrics.as_ref().and_then(filament_pill_summary)
                {
                    pill(ui, &label, color).on_hover_text(tooltip);
                }
            }
            if let Some(rec) = &st.recording {
                pill(ui, &format!("REC · {}f", rec.frame_count), ROSE);
            }
            if let Some(h) = &st.health {
                let unacked: Vec<_> = h.active_alerts.iter().filter(|a| !a.acknowledged).collect();
                if !unacked.is_empty() {
                    let has_crit = unacked
                        .iter()
                        .any(|a| a.severity == AlertSeverity::Critical);
                    let label = if unacked.len() == 1 {
                        "1 ALERT".to_owned()
                    } else {
                        format!("{} ALERTS", unacked.len())
                    };
                    let tip = unacked
                        .iter()
                        .map(|a| format!("[{:?}] {}", a.severity, a.message))
                        .collect::<Vec<_>>()
                        .join("\n");
                    pill(ui, &label, if has_crit { ROSE } else { AMBER }).on_hover_text(tip);
                }
            }
        }
    }

    fn render_print_controls(&self, ui: &mut Ui) {
        let armed = self.status.as_ref().is_some_and(|s| s.safety.armed);
        let reachable = self.is_printer_reachable();
        let active_print = self
            .status
            .as_ref()
            .is_some_and(|s| s.printer.is_active_print());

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

        // Derive paused from the cached printer state (not the displayed OFFLINE
        // banner) and isolate Pause/Resume IDs so reconnection mid-click can
        // never turn a Pause press into a Resume command.
        let paused = self
            .status
            .as_ref()
            .is_some_and(|s| s.printer.normalized_state() == "PAUSED");
        let (label, color, enabled, command) = if paused {
            ("Resume", EMERALD, armed && reachable, UiCommand::Resume)
        } else {
            ("Pause", AMBER, active_print, UiCommand::Pause)
        };
        ui.push_id(("job_action", label), |ui| {
            let button =
                egui::Button::new(RichText::new(label).color(color)).min_size(vec2(80.0, 0.0));
            let response = ui.add_enabled(enabled, button);
            if response.clicked() {
                self.send_cmd(command);
            }
            if paused {
                response.on_disabled_hover_text(if !reachable {
                    "Printer is offline / unreachable"
                } else {
                    "Resume paused print (requires Arm Print)"
                });
            }
        });

        if !active_print {
            let bed_clear = self
                .status
                .as_ref()
                .is_some_and(|s| s.safety.bed_clear_confirmed_at_ms.is_some());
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
    }

    fn render_live_workbench(&mut self, ui: &mut Ui) {
        let total_w = ui.available_width();
        let right_w = (total_w * 0.34).clamp(MIN_FILES_WIDTH, 420.0);
        let left_w = (total_w - right_w - ui.spacing().item_spacing.x).max(MIN_CAMERA_WIDTH);

        ui.horizontal_top(|ui| {
            // Left column: Camera feed + Active job + Temp chart
            ui.vertical(|ui| {
                ui.set_width(left_w);
                egui::ScrollArea::vertical()
                    .id_salt("pmttm_live_details")
                    .show(ui, |ui| {
                        self.render_camera_card(ui);
                        self.render_job_and_temps_card(ui);
                    });
            });

            // Right column: USB files, upload & start
            ui.vertical(|ui| {
                ui.set_width(right_w);
                self.render_files_card(ui);
            });
        });
    }

    fn render_camera_card(&mut self, ui: &mut Ui) {
        self.render_camera_panel(ui, false);
    }

    fn render_camera_fullscreen(&mut self, ui: &mut Ui) {
        self.render_camera_panel(ui, true);
    }

    fn render_camera_panel(&mut self, ui: &mut Ui, fullscreen: bool) {
        let mut toggle_fullscreen = false;
        let ctx = ui.ctx().clone();

        card_frame().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if fullscreen {
                ui.set_min_height(ui.available_height());
            }

            let reachable = self.is_printer_reachable();
            let connecting = self.is_connecting();
            let active_job_header = if fullscreen && reachable {
                self.status.as_ref().and_then(|s| s.job.as_ref()).map(|job| {
                    let name = job
                        .display_name
                        .as_deref()
                        .or(job.file_name.as_deref())
                        .unwrap_or("Active print")
                        .to_owned();
                    let progress = format_job_progress(job.progress, job.time_remaining_s);
                    (name, progress)
                })
            } else {
                None
            };

            ui.allocate_ui_with_layout(
                vec2(ui.available_width(), ui.spacing().interact_size.y.min(26.0)),
                Layout::right_to_left(Align::Center),
                |ui| {
                    let (btn_text, tip) = if fullscreen {
                        ("Exit Fullscreen", "Exit camera fullscreen (Esc, F, or F11)")
                    } else {
                        ("Fullscreen", "Expand camera feed to full screen (F or F11)")
                    };
                    if ui.small_button(btn_text).on_hover_text(tip).clicked() {
                        toggle_fullscreen = true;
                    }
                    // Reserve CAM ERR and progress on the right before truncating
                    // resolution/job labels on the left so badges never cover Fullscreen.
                    if self.live_texture.is_some()
                        && let Some(err) = &self.live_camera_error
                    {
                        pill(ui, "CAM ERR", ROSE).on_hover_text(err);
                    }
                    if let Some((_, progress)) = &active_job_header {
                        ui.label(
                            RichText::new(progress)
                                .font(FontId::monospace(10.5))
                                .color(EMERALD),
                        );
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.label(
                            RichText::new("BUDDY3D CAMERA")
                                .font(FontId::monospace(11.5))
                                .strong()
                                .color(TEAL),
                        );
                        if let Some((w, h, bytes)) = self.live_frame_meta {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "· {w}×{h} · {:.0} KB",
                                        bytes as f64 / 1024.0
                                    ))
                                    .font(FontId::monospace(10.5))
                                    .color(INK_MUTED),
                                )
                                .truncate(),
                            );
                        }
                        if let Some((name, _)) = &active_job_header {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("· {name}"))
                                        .font(FontId::monospace(10.5))
                                        .color(INK_SECONDARY),
                                )
                                .truncate(),
                            )
                            .on_hover_text(name);
                        }
                    });
                },
            );

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().button_padding = vec2(7.0, 4.0);
                let toggle = if self.camera_live {
                    "Live: ON"
                } else {
                    "Live: OFF"
                };
                if ui.selectable_label(self.camera_live, toggle).clicked() {
                    self.camera_live = !self.camera_live;
                    self.settings.camera_live = self.camera_live;
                    self.persist_settings_quietly();
                    self.send_cmd(UiCommand::SetCameraLive(self.camera_live));
                }
                if ui.button("Save JPG").clicked() {
                    let dst = default_data_dir().join("latest-snapshot.jpg");
                    self.send_cmd(UiCommand::SaveSnapshot(dst));
                }
                if ui
                    .button("Ask Chat: inspect")
                    .on_hover_text("Insert a camera inspection prompt into Operator Chat")
                    .clicked()
                {
                    if fullscreen {
                        toggle_fullscreen = true;
                    }
                    self.chat.queue_prompt(
                        "Inspect the current Buddy3D camera view with look and check get_status — tell me if the build plate is clear (use inspect_bed if the gantry blocks the center) or how the active print looks."
                            .into(),
                    );
                }

                let armed = self.status.as_ref().is_some_and(|s| s.safety.armed);
                let ready = self
                    .status
                    .as_ref()
                    .is_some_and(|s| s.printer.is_ready_to_start());
                let inspect_resp = ui
                    .add_enabled(armed && ready && reachable, egui::Button::new("Inspect Bed"))
                    .on_hover_text(
                        "Zero-heat XY home & rear-right park to clear the gantry out of camera view (no heating, no Z probe, no recorded run)",
                    )
                    .on_disabled_hover_text(if connecting {
                        "Connecting to pmttmd…"
                    } else if !reachable {
                        "Printer is offline / unreachable"
                    } else if !ready {
                        "Inspect Bed is only available while the printer is IDLE, FINISHED, or STOPPED"
                    } else {
                        "Click Disarmed -> Print Armed in the top bar first to allow gantry motion"
                    });
                if inspect_resp.clicked() {
                    self.send_cmd(UiCommand::InspectBed);
                }
            });

            ui.add_space(6.0);
            let desired = if fullscreen {
                ui.available_size().max(vec2(160.0, 120.0))
            } else {
                let avail_w = ui.available_width();
                let view_h = (avail_w * 9.0 / 16.0).min(440.0);
                vec2(avail_w, view_h)
            };

            let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, CornerRadius::same(6), BG_INSET);
            painter.rect_stroke(
                rect,
                CornerRadius::same(6),
                Stroke::new(1.0, BORDER_SUBTLE),
                StrokeKind::Inside,
            );

            if let Some(tex) = &self.live_texture {
                let sz = tex.size_vec2();
                if sz.x > 0.0 && sz.y > 0.0 {
                    let scale = (rect.width() / sz.x).min(rect.height() / sz.y);
                    let img_rect = egui::Rect::from_center_size(rect.center(), sz * scale);
                    egui::Image::new(tex).paint_at(ui, img_rect);
                }
            } else {
                let (msg, is_error) = if !self.camera_live {
                    ("Live camera paused — click Live: OFF to resume", false)
                } else if let Some(err) = &self.live_camera_error {
                    (err.as_str(), true)
                } else {
                    ("Waiting for Buddy3D RTSP frame from pmttmd…", false)
                };
                let inner_rect = rect.shrink2(vec2(16.0, 12.0));
                if inner_rect.width() > 24.0 && inner_rect.height() > 20.0 {
                    let hint_reserve = if fullscreen { 26.0 } else { 0.0 };
                    let text_h = (inner_rect.height() - hint_reserve).max(20.0);
                    let max_rows = ((text_h / 18.0).floor() as usize).clamp(2, 10);
                    let mut job = egui::text::LayoutJob::simple(
                        msg.to_owned(),
                        FontId::proportional(12.5),
                        if is_error { ROSE } else { INK_MUTED },
                        inner_rect.width(),
                    );
                    job.wrap.max_rows = max_rows;
                    job.wrap.break_anywhere = true;
                    job.halign = Align::Center;

                    let galley = ui.fonts_mut(|f| f.layout_job(job.clone()));
                    let block_h = galley.size().y + hint_reserve;
                    let top_pad = ((inner_rect.height() - block_h) * 0.5).max(0.0);
                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(inner_rect)
                            .layout(Layout::top_down(Align::Center)),
                        |ui| {
                            // Intersect with inherited clip rect so scrolled errors
                            // never paint over the top bar or action banner.
                            ui.shrink_clip_rect(inner_rect);
                            ui.add_space(top_pad);
                            ui.add(
                                egui::Label::new(job)
                                    .selectable(false)
                                    .sense(Sense::empty()),
                            );
                            if fullscreen {
                                ui.add_space(6.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Double-click or press Esc to exit fullscreen",
                                        )
                                        .font(FontId::monospace(11.0))
                                        .color(INK_MUTED),
                                    )
                                    .selectable(false)
                                    .sense(Sense::empty()),
                                );
                            }
                        },
                    );
                }
            }

            let hover_tip = if let Some(err) = &self.live_camera_error
                && self.live_texture.is_none()
                && self.camera_live
            {
                let action = if fullscreen {
                    "Double-click to exit fullscreen (Esc, F, or F11)"
                } else {
                    "Double-click to expand camera feed to full screen (F or F11)"
                };
                format!("{err}\n\n{action}")
            } else if fullscreen {
                "Double-click to exit fullscreen (Esc, F, or F11)".to_owned()
            } else {
                "Double-click to expand camera feed to full screen (F or F11)".to_owned()
            };
            let resp = resp.on_hover_text(hover_tip);
            if resp.double_clicked() {
                toggle_fullscreen = true;
            }
        });

        if toggle_fullscreen {
            self.set_camera_fullscreen(&ctx, !fullscreen);
        }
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
                if !st.printer_reachable || self.status_error.is_some() {
                    ui.label(
                        RichText::new(format!(
                            "Printer offline · last seen {} ({})",
                            st.printer.hostname.as_deref().unwrap_or("CORE One+"),
                            st.printer.normalized_state(),
                        ))
                        .size(12.0)
                        .color(ROSE),
                    );
                    ui.add_space(6.0);
                } else if let Some(job) = &st.job {
                    let name = job
                        .display_name
                        .as_deref()
                        .or(job.file_name.as_deref())
                        .unwrap_or("Active print");
                    ui.add(
                        egui::Label::new(RichText::new(name).strong().color(INK_PRIMARY)).wrap(),
                    );
                    let progress =
                        RichText::new(format_job_progress(job.progress, job.time_remaining_s))
                            .font(FontId::monospace(11.5))
                            .color(EMERALD);
                    let frac = (job.progress as f32 / 100.0).clamp(0.0, 1.0);
                    ui.add(egui::ProgressBar::new(frac).text(progress));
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
                if st.printer_reachable
                    && self.status_error.is_none()
                    && let Some(metrics) = &st.metrics
                    && let Some((summary, color)) = format_metrics_line(metrics)
                {
                    ui.label(
                        RichText::new(summary)
                            .font(FontId::monospace(10.5))
                            .color(color),
                    );
                    ui.add_space(6.0);
                }
                if st.printer_reachable
                    && self.status_error.is_none()
                    && let Some(health) = &st.health
                    && health.vision_configured
                {
                    let vision_summary = match &health.last_vision_check {
                        Some(v) => format!(
                            "Vision check: {} ({}, {:.0}%) — {}",
                            v.status,
                            v.issue,
                            v.confidence * 100.0,
                            v.summary
                        ),
                        None => "Vision watcher: ready (periodic during active prints)".to_owned(),
                    };
                    let mut run_check = false;
                    ui.horizontal(|ui| {
                        if ui.small_button("Check Print").clicked() {
                            run_check = true;
                        }
                        ui.add(
                            egui::Label::new(
                                RichText::new(vision_summary)
                                    .font(FontId::monospace(10.5))
                                    .color(INK_MUTED),
                            )
                            .truncate(),
                        );
                    });
                    if run_check {
                        self.send_cmd(UiCommand::RunVisionCheck);
                    }
                    ui.add_space(6.0);
                }
            }

            // Rolling temperature plot
            let plot_size = vec2(ui.available_width(), 96.0);
            let (mut rect, _) = ui.allocate_exact_size(plot_size, Sense::hover());
            let painter = ui.painter_at(rect);
            painter.rect_filled(rect, CornerRadius::same(4), BG_INSET);
            painter.rect_stroke(
                rect,
                CornerRadius::same(4),
                Stroke::new(1.0, BORDER_SUBTLE),
                StrokeKind::Inside,
            );

            let legend = painter.text(
                rect.left_top() + vec2(6.0, 6.0),
                Align2::LEFT_TOP,
                "Nozzle (orange) · Bed (teal) · 0–260 °C",
                FontId::monospace(10.0),
                INK_SECONDARY,
            );
            rect.set_top(legend.bottom() + 4.0);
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
        });
    }

    fn render_files_card(&mut self, ui: &mut Ui) {
        let armed = self.status.as_ref().is_some_and(|s| s.safety.armed);
        let bed_clear = self
            .status
            .as_ref()
            .is_some_and(|s| s.safety.bed_clear_confirmed_at_ms.is_some());
        let connecting = self.is_connecting();
        let reachable = self.is_printer_reachable();
        let ready = self
            .status
            .as_ref()
            .is_some_and(|s| s.printer.is_ready_to_start());
        let can_start = armed && bed_clear && ready && reachable;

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
            let trimmed_input = self.upload_path_input.trim().to_owned();
            let input_path = PathBuf::from(&trimmed_input);
            let is_model = !trimmed_input.is_empty() && is_sliceable_model(&input_path);
            let is_3mf = is_model && is_3mf_project(&input_path);
            let effective_cfg = self.effective_slicer_config().map(Path::to_path_buf);
            let effective_bin = self.effective_slicer_bin().map(Path::to_path_buf);
            let embedded_3mf_cfg = if is_3mf && effective_cfg.is_none() {
                self.probe_3mf_has_config_cached(&input_path)
            } else {
                false
            };
            let btn_label = if is_model { "Slice & Upload" } else { "Upload" };
            let btn_reserve = if is_model { 114.0 } else { 78.0 };
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.upload_path_input)
                        .hint_text("/path/to/model.bgcode, .stl, or .3mf")
                        .desired_width((ui.available_width() - btn_reserve).max(80.0)),
                );
                if ui.button(btn_label).clicked() && !trimmed_input.is_empty() {
                    if is_model {
                        let has_usable_cfg = effective_cfg.is_some()
                            || (is_3mf && is_3mf_with_slicer_config(&input_path));
                        if !has_usable_cfg {
                            let msg = if is_3mf {
                                "This .3mf contains geometry only (no embedded PrusaSlicer config). Set a PrusaSlicer config (.ini) in Settings first."
                            } else {
                                "Set a PrusaSlicer config (.ini) in Settings (or PMTTM_SLICER_CONFIG) before slicing STL/OBJ models."
                            };
                            self.action_banner = Some((false, msg.into()));
                        } else {
                            self.action_banner = Some((
                                true,
                                format!("Slicing {} via PrusaSlicer…", input_path.display()),
                            ));
                            self.send_cmd(UiCommand::SliceAndUpload {
                                model_path: input_path.clone(),
                                slicer_bin: effective_bin.clone(),
                                config_paths: effective_cfg.clone().into_iter().collect(),
                            });
                        }
                    } else {
                        let remote_name = input_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("upload.bgcode")
                            .to_owned();
                        self.send_cmd(UiCommand::UploadFile {
                            local_path: input_path.clone(),
                            remote_name,
                        });
                    }
                }
            });
            if is_model {
                ui.add_space(3.0);
                let (hint, col) = if let Some(cfg) = &effective_cfg {
                    let cfg_name = cfg
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("profile.ini");
                    (
                        format!(
                            "PrusaSlicer -> .bgcode using {cfg_name} (uploads only, never auto-starts)."
                        ),
                        TEAL,
                    )
                } else if is_3mf && embedded_3mf_cfg {
                    (
                        "PrusaSlicer -> .bgcode using embedded .3mf project config (uploads only, never auto-starts)."
                            .to_owned(),
                        TEAL,
                    )
                } else if is_3mf {
                    (
                        "Geometry-only .3mf (no embedded PrusaSlicer config): set a .ini in Settings first."
                            .to_owned(),
                        AMBER,
                    )
                } else {
                    (
                        "Configure a PrusaSlicer config (.ini) in Settings before slicing STL/OBJ."
                            .to_owned(),
                        AMBER,
                    )
                };
                ui.label(RichText::new(hint).size(10.5).color(col));
            }

            if !can_start {
                ui.add_space(4.0);
                let hint = if connecting {
                    "Connecting to pmttmd…"
                } else if !reachable {
                    "Printer is offline / unreachable."
                } else if !ready {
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
        // Reconcile native fullscreen state against our ordered queue of
        // pending viewport transitions so delayed OS confirmations never cancel
        // a newer user request. Note: on X11 winit caches fullscreen internally
        // rather than reading external WM _NET_WM_STATE changes, so Exit
        // Fullscreen / Esc / F remain available to recover layout explicitly.
        let now = Instant::now();
        self.prune_expired_os_transitions(now);
        let os_fs = ctx.input(|i| i.viewport().fullscreen);
        if os_fs != self.last_viewport_fullscreen
            && let Some(new_fs) = os_fs
        {
            if self
                .pending_os_transitions
                .front()
                .is_some_and(|(target, _)| *target == new_fs)
            {
                self.pending_os_transitions.pop_front();
            } else if self.pending_os_transitions.is_empty()
                && self.camera_fullscreen
                && self.last_viewport_fullscreen == Some(true)
                && !new_fs
            {
                self.camera_fullscreen = false;
                self.restore_windowed_on_exit = false;
            }
        }
        self.last_viewport_fullscreen = os_fs;

        if !self.settings_open && !ctx.egui_wants_keyboard_input() {
            // Inspect individual non-repeat key events with event-level
            // modifiers so holding F/F11 does not thrash fullscreen and
            // same-frame Ctrl+F / Ctrl release cannot fire an unmodified F.
            let (esc_pressed, toggle_pressed) = ctx.input(|i| {
                let mut esc = false;
                let mut toggle = false;
                for ev in &i.events {
                    if let egui::Event::Key {
                        key,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } = ev
                        && !modifiers.any()
                    {
                        if *key == egui::Key::Escape {
                            esc = true;
                        } else if matches!(*key, egui::Key::F | egui::Key::F11) {
                            toggle = true;
                        }
                    }
                }
                (esc, toggle)
            });
            if self.camera_fullscreen && esc_pressed {
                self.set_camera_fullscreen(&ctx, false);
            } else if self.tab == WorkbenchTab::Live && toggle_pressed {
                self.set_camera_fullscreen(&ctx, !self.camera_fullscreen);
            }
        }

        if let Some(worker) = &self.worker {
            worker.mark_ui_active(self.tab == WorkbenchTab::Live);
        }
        self.drain_worker_events(&ctx);
        let show_chat = self.chat.open && !self.camera_fullscreen;
        if !show_chat {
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

        if show_chat {
            let daemon_url = self.daemon_url.clone();
            let was_open = self.chat.open;
            // Leave room for both workbench columns as the window narrows.
            let workbench_width = MIN_CAMERA_WIDTH
                + MIN_FILES_WIDTH
                + ui.spacing().item_spacing.x
                + 2.0 * f32::from(WORKBENCH_MARGIN);
            egui::Panel::left("pmttm_chat_dock")
                .resizable(true)
                .default_size(445.0)
                .min_size(280.0)
                .max_size((ui.available_width() - workbench_width).clamp(280.0, 640.0))
                .frame(
                    egui::Frame::NONE
                        .fill(BG_PANEL)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .inner_margin(Margin::same(10)),
                )
                .show_inside(ui, |ui| {
                    self.chat.show(ui, &daemon_url);
                });
            if let Some(profile) = self.chat.take_profile_to_persist()
                && self.settings.chat_profile.as_deref() != Some(profile.as_str())
            {
                self.settings.chat_profile = Some(profile);
                self.persist_settings_quietly();
            }
            if self.chat.open != was_open {
                self.settings.chat_open = self.chat.open;
                self.persist_settings_quietly();
            }
        }

        let central_margin = if self.camera_fullscreen {
            Margin::same(8)
        } else {
            Margin::same(WORKBENCH_MARGIN)
        };
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(BG_CANVAS)
                    .inner_margin(central_margin),
            )
            .show_inside(ui, |ui| match self.tab {
                WorkbenchTab::Live if self.camera_fullscreen => {
                    self.render_camera_fullscreen(ui);
                }
                WorkbenchTab::Live => self.render_live_workbench(ui),
                WorkbenchTab::Runs => self.render_runs_tab(ui),
            });

        if self.settings_open {
            self.render_settings_window(&ctx);
        }
    }

    fn render_settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.settings_open;
        let mut want_save = false;
        let mut want_reset = false;
        let mut want_close = false;

        let viewport_h = ctx.input(|i| i.viewport_rect().height());
        let max_window_h = (viewport_h - 24.0).max(320.0);
        let scroll_h = (max_window_h - 236.0).clamp(180.0, 520.0);

        egui::Window::new("Settings")
            .id(egui::Id::new("pmttm_settings_window"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(480.0)
            .max_width(480.0)
            .max_height(max_window_h)
            .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
            .frame(
                egui::Frame::window(&ctx.global_style())
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(14)),
            )
            .show(ctx, |ui| {
                ui.set_width(452.0);
                let path_label = match &self.settings_path {
                    Some(p) => format!("Config file: {}", p.display()),
                    None => "Config file: in-memory (persistence disabled)".to_owned(),
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(&path_label)
                            .font(FontId::monospace(10.5))
                            .color(INK_MUTED),
                    )
                    .truncate(),
                )
                .on_hover_text(&path_label);

                ui.add_space(8.0);
                egui::ScrollArea::vertical()
                    .id_salt("pmttm_settings_scroll")
                    .min_scrolled_height(scroll_h)
                    .max_height(scroll_h)
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("PLAYTIME OPERATOR CHAT")
                                .font(FontId::monospace(11.0))
                                .strong()
                                .color(TEAL),
                        );
                        ui.add_space(4.0);
                        let profile_lbl = ui.label(
                            RichText::new("Default Playtime profile")
                                .size(11.5)
                                .color(INK_SECONDARY),
                        );
                        let profile_resp = ui
                            .add(
                                egui::TextEdit::singleline(&mut self.settings_draft.chat_profile)
                                    .hint_text("e.g. your-vl-profile")
                                    .desired_width(ui.available_width()),
                            )
                            .labelled_by(profile_lbl.id);
                        if profile_resp.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                        {
                            want_save = true;
                        }
                        ui.add_space(4.0);
                        ui.checkbox(
                            &mut self.settings_draft.chat_open,
                            "Open Operator Chat drawer on startup",
                        );
                        if self.chat.is_connected() {
                            ui.label(
                                RichText::new(
                                    "Chat profile and path changes apply the next time you Connect.",
                                )
                                .size(10.5)
                                .color(AMBER),
                            );
                        }

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("PRUSASLICER (STL / 3MF -> BGCODE)")
                                .font(FontId::monospace(11.0))
                                .strong()
                                .color(TEAL),
                        );
                        ui.add_space(4.0);
                        let slicer_cfg_lbl = ui.label(
                            RichText::new("PrusaSlicer config (.ini)")
                                .size(11.5)
                                .color(INK_SECONDARY),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings_draft.slicer_config)
                                .hint_text("/path/to/printer-profile.ini")
                                .desired_width(ui.available_width()),
                        )
                        .labelled_by(slicer_cfg_lbl.id);
                        if let Some(ov) = &self.slicer_config_override {
                            let note = format!(
                                "Active launch override: {} (edit above to replace)",
                                ov.display()
                            );
                            ui.add(
                                egui::Label::new(RichText::new(&note).size(10.5).color(AMBER))
                                    .truncate(),
                            )
                            .on_hover_text(note);
                        }
                        ui.add_space(4.0);
                        let slicer_bin_lbl = ui.label(
                            RichText::new("PrusaSlicer executable (optional)")
                                .size(11.0)
                                .color(INK_SECONDARY),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings_draft.slicer_bin)
                                .hint_text("leave blank to auto-detect on PATH")
                                .desired_width(ui.available_width()),
                        )
                        .labelled_by(slicer_bin_lbl.id);
                        if let Some(ov) = &self.slicer_bin_override {
                            let note = format!(
                                "Active launch override: {} (edit above to replace)",
                                ov.display()
                            );
                            ui.add(
                                egui::Label::new(RichText::new(&note).size(10.5).color(AMBER))
                                    .truncate(),
                            )
                            .on_hover_text(note);
                        }

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("DAEMON & CAMERA")
                                .font(FontId::monospace(11.0))
                                .strong()
                                .color(TEAL),
                        );
                        ui.add_space(4.0);
                        let daemon_url_lbl = ui.label(
                            RichText::new("pmttmd daemon URL")
                                .size(11.5)
                                .color(INK_SECONDARY),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings_draft.daemon_url)
                                .hint_text(DEFAULT_DAEMON_URL)
                                .desired_width(ui.available_width()),
                        )
                        .labelled_by(daemon_url_lbl.id);
                        ui.add_space(4.0);
                        ui.checkbox(
                            &mut self.settings_draft.camera_live,
                            "Start live camera feed on startup",
                        );

                        ui.add_space(10.0);
                        ui.separator();
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("ADVANCED PLAYTIME PATHS (OPTIONAL)")
                                .font(FontId::monospace(11.0))
                                .strong()
                                .color(TEAL),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("Launcher script (run-strata.py)")
                                .size(11.0)
                                .color(INK_SECONDARY),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings_draft.chat_launcher)
                                .hint_text("leave blank to auto-detect")
                                .desired_width(ui.available_width()),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("playtime-chat binary")
                                .size(11.0)
                                .color(INK_SECONDARY),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings_draft.chat_bin)
                                .hint_text("leave blank to auto-detect")
                                .desired_width(ui.available_width()),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("Chat state directory")
                                .size(11.0)
                                .color(INK_SECONDARY),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings_draft.chat_state_dir)
                                .hint_text("leave blank for default XDG state dir")
                                .desired_width(ui.available_width()),
                        );
                    });

                if let Some((ok, msg)) = &self.settings_feedback {
                    ui.add_space(6.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(msg)
                                .size(11.5)
                                .color(if *ok { EMERALD } else { ROSE }),
                        )
                        .truncate(),
                    )
                    .on_hover_text(msg);
                }

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    let save_btn = egui::Button::new(
                        RichText::new("Save Settings")
                            .strong()
                            .color(Color32::from_rgb(16, 26, 24)),
                    )
                    .fill(TEAL);
                    if ui.add(save_btn).clicked() {
                        want_save = true;
                    }
                    if ui
                        .button("Reset Defaults")
                        .on_hover_text(
                            "Reset form fields to defaults (click Save Settings to persist)",
                        )
                        .clicked()
                    {
                        want_reset = true;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            want_close = true;
                        }
                    });
                });
            });

        self.settings_open = open && !want_close;
        if want_reset {
            self.settings_draft = SettingsDraft::from_settings(&DesktopSettings::default());
            self.settings_feedback = None;
        }
        if want_save {
            self.save_settings_from_draft(ctx);
        }
    }
}

impl eframe::App for PmttmApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.render_ui(ui);
    }
}

fn format_job_progress(progress: f64, time_remaining_s: Option<u64>) -> String {
    match time_remaining_s {
        Some(rem) => format!("{progress:.1}% · {}m {:02}s left", rem / 60, rem % 60),
        None => format!("{progress:.1}%"),
    }
}

fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
}

fn pill(ui: &mut Ui, text: &str, color: Color32) -> egui::Response {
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
        })
        .response
}

fn filament_pill_summary(metrics: &LiveMetrics) -> Option<(String, Color32, String)> {
    if metrics.packet_count == 0
        && metrics.filament_loaded.is_none()
        && metrics.side_filament_loaded.is_none()
    {
        return None;
    }

    let loaded_name = metrics
        .loaded_filament
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (label, color) = match (metrics.filament_loaded, metrics.side_filament_loaded) {
        (Some(true), Some(false)) => ("Fil tail".to_owned(), AMBER),
        (Some(true), _) => match loaded_name {
            Some(name) => (format!("Fil {name}"), EMERALD),
            None => ("Fil OK".to_owned(), EMERALD),
        },
        (Some(false), Some(true)) => ("Fil side only".to_owned(), AMBER),
        (Some(false), _) => ("Fil EMPTY".to_owned(), ROSE),
        (None, Some(true)) => ("Side fil OK".to_owned(), EMERALD),
        (None, Some(false)) => ("Side fil EMPTY".to_owned(), ROSE),
        (None, None) => return None,
    };

    let fmt_sensor = |loaded: Option<bool>, state: Option<&str>| -> String {
        match (loaded, state) {
            (Some(true), Some(st)) => format!("loaded ({st})"),
            (Some(true), None) => "loaded".to_owned(),
            (Some(false), Some(st)) => format!("empty ({st})"),
            (Some(false), None) => "empty".to_owned(),
            (None, Some(st)) => st.to_owned(),
            (None, None) => "unknown".to_owned(),
        }
    };

    let mut details = vec![
        format!(
            "Nextruder sensor: {}",
            fmt_sensor(
                metrics.filament_loaded,
                metrics.filament_sensor_state.as_deref()
            )
        ),
        format!(
            "Side sensor: {}",
            fmt_sensor(
                metrics.side_filament_loaded,
                metrics.side_filament_sensor_state.as_deref()
            )
        ),
    ];
    if let Some(name) = loaded_name {
        details.push(format!("Material: {name}"));
    }
    if let Some(loadcell) = metrics.loadcell {
        details.push(format!("Loadcell: {loadcell:.1}"));
    }
    details.push(format!("Buddy UDP packets: {}", metrics.packet_count));

    Some((label, color, details.join("\n")))
}

fn format_metrics_line(metrics: &LiveMetrics) -> Option<(String, Color32)> {
    if !metrics.configured && metrics.packet_count == 0 {
        return None;
    }
    if metrics.packet_count == 0
        && metrics.filament_loaded.is_none()
        && metrics.side_filament_loaded.is_none()
    {
        return Some((
            "UDP metrics: listening (0 pkts — enable Settings -> Network -> Metrics on printer)"
                .to_owned(),
            INK_MUTED,
        ));
    }

    let mut parts = Vec::new();
    if let Some(loaded) = metrics.filament_loaded {
        let mut text = if loaded {
            "Filament: loaded".to_owned()
        } else {
            "Filament: empty".to_owned()
        };
        if let Some(mat) = metrics
            .loaded_filament
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            text.push_str(&format!(" ({mat})"));
        }
        parts.push(text);
    }
    if let Some(side) = metrics.side_filament_loaded {
        parts.push(format!("Side: {}", if side { "loaded" } else { "empty" }));
    }
    if let Some(loadcell) = metrics.loadcell {
        parts.push(format!("Loadcell: {loadcell:.1}"));
    }
    parts.push(format!("UDP: {} pkts", metrics.packet_count));

    let color = if metrics.filament_loaded == Some(false) {
        ROSE
    } else if metrics.filament_loaded == Some(true) && metrics.side_filament_loaded == Some(false) {
        AMBER
    } else {
        INK_SECONDARY
    };
    Some((parts.join(" · "), color))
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

    #[test]
    fn offline_status_updates_do_not_append_stale_temperatures() {
        let mut app = PmttmApp::new(
            &egui::Context::default(),
            DesktopConfig {
                offline_test: true,
                ..Default::default()
            },
        );
        let mk_status = |reachable: bool, noz: f64, bed: f64| StatusResponse {
            timestamp_ms: 1,
            backend: "prusalink".into(),
            printer_reachable: reachable,
            last_printer_error: (!reachable).then(|| "timeout".into()),
            printer: pmttm_core::PrinterStatus {
                state: "FINISHED".into(),
                temp_nozzle: Some(noz),
                temp_bed: Some(bed),
                ..Default::default()
            },
            job: None,
            storage: pmttm_core::StorageInfo::default(),
            camera: pmttm_core::CameraStatus::default(),
            recording: None,
            safety: pmttm_core::SafetyState::default(),
            metrics: None,
            health: None,
        };

        app.apply_status_update(mk_status(true, 210.0, 60.0));
        app.apply_status_update(mk_status(true, 212.0, 60.0));
        assert_eq!(app.temp_history.len(), 2);

        // Repeated offline polls with cached temps must not pollute temp_history.
        app.apply_status_update(mk_status(false, 212.0, 60.0));
        app.apply_status_update(mk_status(false, 212.0, 60.0));
        assert_eq!(app.temp_history.len(), 2);

        // Recovery resumes recording live samples.
        app.apply_status_update(mk_status(true, 200.0, 58.0));
        assert_eq!(app.temp_history.len(), 3);
    }
}
