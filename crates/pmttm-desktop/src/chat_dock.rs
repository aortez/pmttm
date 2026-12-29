//! Left-side docked Playtime Operator Chat drawer for `pmttm-desktop`.
//!
//! Mirrors `mouse-desktop`'s lazy GPU-hold lifecycle: opening the drawer does
//! not touch any model server until the user clicks **Connect** (or **Demo**).
//! Clicking **Disconnect** or closing the window drops [`PlaytimeRunner`],
//! immediately releasing any active `run-strata.py --hold`.

use std::path::PathBuf;

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Layout, Margin, RichText, Stroke, Ui,
};
use playtime_chat_ui::{
    ChatBackend, ChatCommand, ChatConfigView, ChatEvent, ChatPanel, ChatPreset, ChatTheme,
    EndpointSource, MotionMode, MouseRunnerConfig, PlaytimeRunner, RunnerConfig, default_state_dir,
    derive_lock_label, resolve_launcher, resolve_playtime_chat_bin,
};

#[derive(Clone, Debug, Default)]
pub struct ChatDockConfig {
    pub profile: Option<String>,
    pub endpoint: Option<String>,
    pub model_lock: Option<PathBuf>,
    pub launcher: Option<PathBuf>,
    pub playtime_chat_bin: Option<PathBuf>,
    pub state_dir: Option<PathBuf>,
    pub demo: bool,
    pub open_on_start: bool,
}

pub fn pmttm_chat_theme() -> ChatTheme {
    ChatTheme {
        bg_sidebar: Color32::from_rgb(10, 17, 24),
        bg_canvas: Color32::from_rgb(13, 22, 32),
        bg_inset: Color32::from_rgb(10, 17, 24),
        bg_card: Color32::from_rgb(17, 28, 39),
        bg_box: Color32::from_rgb(22, 36, 49),
        bg_box_hover: Color32::from_rgb(30, 48, 64),
        bg_button: Color32::from_rgb(24, 39, 54),
        bg_button_hover: Color32::from_rgb(35, 58, 78),
        border_subtle: Color32::from_rgb(36, 52, 66),
        border_strong: Color32::from_rgb(56, 80, 100),
        teal: Color32::from_rgb(105, 227, 206),
        ..ChatTheme::default()
    }
}

pub struct ChatDock {
    pub open: bool,
    profile: String,
    direct_endpoint: Option<(String, PathBuf)>,
    launcher: Option<PathBuf>,
    playtime_chat_bin: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    autostart_demo: bool,
    theme: ChatTheme,
    panel: ChatPanel,
    runner: Option<PlaytimeRunner>,
    active_target_label: Option<String>,
    connect_error: Option<String>,
    pending_prompt: Option<String>,
    profile_to_persist: Option<String>,
}

impl ChatDock {
    pub fn new(config: ChatDockConfig) -> Self {
        let theme = pmttm_chat_theme();
        let direct_endpoint = config.endpoint.zip(config.model_lock);
        Self {
            open: config.open_on_start || config.demo,
            profile: config.profile.unwrap_or_default(),
            direct_endpoint,
            launcher: config.launcher,
            playtime_chat_bin: config.playtime_chat_bin,
            state_dir: config.state_dir,
            autostart_demo: config.demo,
            theme,
            panel: ChatPanel::new(ChatConfigView::default()).with_theme(theme),
            runner: None,
            active_target_label: None,
            connect_error: None,
            pending_prompt: None,
            profile_to_persist: None,
        }
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    pub fn take_profile_to_persist(&mut self) -> Option<String> {
        self.profile_to_persist.take()
    }

    pub fn apply_settings(
        &mut self,
        profile: Option<String>,
        launcher: Option<PathBuf>,
        playtime_chat_bin: Option<PathBuf>,
        state_dir: Option<PathBuf>,
    ) {
        self.profile = profile.unwrap_or_default();
        self.launcher = launcher;
        self.playtime_chat_bin = playtime_chat_bin;
        self.state_dir = state_dir;
    }

    pub fn is_connected(&self) -> bool {
        self.runner.is_some()
    }

    pub fn live_status(&self) -> Option<&str> {
        self.runner
            .is_some()
            .then(|| self.panel.live_status())
            .flatten()
    }

    pub fn queue_prompt(&mut self, prompt: String) {
        self.open = true;
        if self.runner.is_some() {
            self.panel.insert_prompt(&prompt);
        } else {
            self.pending_prompt = Some(prompt);
        }
    }

    #[doc(hidden)]
    pub fn apply_panel_event(&mut self, event: ChatEvent) {
        self.panel.apply_event(event);
    }

    pub fn maybe_autostart(&mut self, ctx: &egui::Context, daemon_url: &str) {
        if self.autostart_demo && self.runner.is_none() {
            self.autostart_demo = false;
            self.connect_demo(ctx, daemon_url);
        }
    }

    pub fn poll_background(&mut self, ctx: &egui::Context) {
        if let Some(runner) = self.runner.as_mut() {
            for ev in runner.poll(ctx) {
                self.panel.apply_event(ev);
            }
        }
    }

    pub fn disconnect(&mut self) {
        self.runner = None;
        self.active_target_label = None;
        self.connect_error = None;
        self.panel = ChatPanel::new(ChatConfigView::default()).with_theme(self.theme);
    }

    fn connect_demo(&mut self, ctx: &egui::Context, daemon_url: &str) {
        self.connect_error = None;
        let runner_cfg = RunnerConfig {
            preset: ChatPreset::Pmttm,
            endpoint_source: EndpointSource::Demo,
            playtime_chat_bin: resolve_playtime_chat_bin(self.playtime_chat_bin.clone()),
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            state_dir: self.state_dir.clone().unwrap_or_else(default_state_dir),
            mouse: MouseRunnerConfig {
                initial_motion_mode: MotionMode::ReadOnly,
                ..Default::default()
            },
            spacewars: Default::default(),
            extra_args: vec!["--pmttm-url".into(), daemon_url.to_owned()],
            show_close_button: false,
        };
        self.panel = ChatPanel::new(ChatConfigView::default()).with_theme(self.theme);
        if let Some(prompt) = self.pending_prompt.take() {
            self.panel.insert_prompt(&prompt);
        }
        self.runner = Some(PlaytimeRunner::start(runner_cfg, Some(ctx.clone())));
        self.active_target_label = Some("Demo (offline preview)".to_owned());
    }

    fn connect(&mut self, ctx: &egui::Context, daemon_url: &str) {
        self.connect_error = None;
        let endpoint_source = if let Some((endpoint, model_lock)) = &self.direct_endpoint {
            EndpointSource::Direct {
                endpoint: endpoint.clone(),
                model_lock: model_lock.clone(),
                profile_label: derive_lock_label(model_lock),
            }
        } else {
            let profile = self.profile.trim().to_owned();
            if profile.is_empty() {
                self.connect_error = Some(
                    "Enter a Playtime profile name (or set PMTTM_CHAT_PROFILE / --chat-profile), or click Demo."
                        .to_owned(),
                );
                return;
            }
            self.profile = profile.clone();
            self.profile_to_persist = Some(profile.clone());
            match resolve_launcher(self.launcher.clone()) {
                Ok(launcher) => EndpointSource::ProfileHold { profile, launcher },
                Err(err) => {
                    self.connect_error = Some(err);
                    return;
                }
            }
        };

        let runner_cfg = RunnerConfig {
            preset: ChatPreset::Pmttm,
            endpoint_source,
            playtime_chat_bin: resolve_playtime_chat_bin(self.playtime_chat_bin.clone()),
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            state_dir: self.state_dir.clone().unwrap_or_else(default_state_dir),
            mouse: MouseRunnerConfig {
                initial_motion_mode: MotionMode::ReadOnly,
                ..Default::default()
            },
            spacewars: Default::default(),
            extra_args: vec!["--pmttm-url".into(), daemon_url.to_owned()],
            show_close_button: false,
        };
        self.panel = ChatPanel::new(ChatConfigView::default()).with_theme(self.theme);
        if let Some(prompt) = self.pending_prompt.take() {
            self.panel.insert_prompt(&prompt);
        }
        self.runner = Some(PlaytimeRunner::start(runner_cfg, Some(ctx.clone())));
        self.active_target_label = Some(format!("Live: {daemon_url}"));
    }

    pub fn show(&mut self, ui: &mut Ui, daemon_url: &str) {
        ui.set_max_width(ui.available_width().max(240.0));
        let ctx = ui.ctx().clone();
        self.maybe_autostart(&ctx, daemon_url);

        let mut want_disconnect = false;
        let mut want_hide = false;

        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), ui.spacing().interact_size.y),
            Layout::right_to_left(Align::Center),
            |ui| {
                if ui
                    .small_button("Hide")
                    .on_hover_text("Collapse the chat drawer without dropping the model hold")
                    .clicked()
                {
                    want_hide = true;
                }
                if self.runner.is_some()
                    && ui
                        .add(
                            egui::Button::new(
                                RichText::new("Disconnect")
                                    .size(11.0)
                                    .color(self.theme.amber),
                            )
                            .small(),
                        )
                        .on_hover_text("Stop chat session and release any active GPU hold")
                        .clicked()
                {
                    want_disconnect = true;
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.label(
                        RichText::new("OPERATOR CHAT")
                            .font(FontId::monospace(11.0))
                            .color(self.theme.teal)
                            .strong(),
                    );
                    if let Some(target) = &self.active_target_label {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("· {target}"))
                                    .font(FontId::monospace(10.5))
                                    .color(Color32::from_rgb(156, 176, 194)),
                            )
                            .truncate(),
                        );
                    }
                });
            },
        );

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);

        if want_disconnect {
            self.disconnect();
        }
        if want_hide {
            self.open = false;
            return;
        }

        if let Some(runner) = self.runner.as_mut() {
            let cmds = self.panel.show(ui, runner);
            if cmds
                .iter()
                .any(|cmd| matches!(cmd, ChatCommand::ClosePanel))
            {
                self.open = false;
            }
        } else {
            self.render_disconnected_setup(ui, &ctx, daemon_url);
        }
    }

    fn render_disconnected_setup(&mut self, ui: &mut Ui, ctx: &egui::Context, daemon_url: &str) {
        let mut want_connect = false;
        let mut want_demo = false;

        egui::Frame::new()
            .fill(self.theme.bg_card)
            .stroke(Stroke::new(1.0_f32, self.theme.border_subtle))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new("PMTTM Printer Chat")
                        .size(15.0)
                        .strong()
                        .color(self.theme.ink_primary),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Idle — no model server is running yet. Click Connect to hold a Playtime profile on demand; Disconnect or closing the window releases it automatically.",
                    )
                    .size(12.0)
                    .color(self.theme.ink_secondary),
                );
                ui.add_space(10.0);

                if let Some((endpoint, lock)) = &self.direct_endpoint {
                    ui.label(
                        RichText::new(format!("Direct endpoint: {endpoint}"))
                            .font(FontId::monospace(11.0))
                            .color(self.theme.teal),
                    );
                    ui.label(
                        RichText::new(format!("Model lock: {}", lock.display()))
                            .font(FontId::monospace(10.5))
                            .color(self.theme.ink_muted),
                    );
                } else {
                    let profile_lbl = ui.label(
                        RichText::new("Playtime profile")
                            .size(11.5)
                            .color(self.theme.ink_secondary),
                    );
                    let resp = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.profile)
                                .hint_text("e.g. your-vl-profile")
                                .desired_width(ui.available_width()),
                        )
                        .labelled_by(profile_lbl.id);
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        want_connect = true;
                    }
                    ui.label(
                        RichText::new("Remembered automatically on Connect (or edit in Settings).")
                            .size(10.5)
                            .color(self.theme.ink_muted),
                    );
                }

                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!("Daemon target: {daemon_url}"))
                        .font(FontId::monospace(11.0))
                        .color(self.theme.emerald),
                );

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    let can_connect =
                        self.direct_endpoint.is_some() || !self.profile.trim().is_empty();
                    let connect_btn = egui::Button::new(
                        RichText::new("Connect")
                            .strong()
                            .color(Color32::from_rgb(236, 250, 245)),
                    )
                    .fill(self.theme.primary_button_fill);
                    if ui
                        .add_enabled(can_connect, connect_btn)
                        .on_hover_text("Hold the Playtime model profile and connect Printer Chat")
                        .clicked()
                    {
                        want_connect = true;
                    }
                    if ui
                        .button("Demo")
                        .on_hover_text("Open an offline preview conversation with zero GPU hold")
                        .clicked()
                    {
                        want_demo = true;
                    }
                });

                if let Some(queued) = self.pending_prompt.clone() {
                    ui.add_space(8.0);
                    let mut clear = false;
                    egui::Frame::new()
                        .fill(self.theme.bg_inset)
                        .stroke(Stroke::new(1.0_f32, self.theme.teal.linear_multiply(0.5)))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::same(8))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Queued prompt (connect to send)")
                                        .size(10.5)
                                        .strong()
                                        .color(self.theme.teal),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui.small_button("Clear").clicked() {
                                        clear = true;
                                    }
                                });
                            });
                            ui.label(
                                RichText::new(&queued)
                                    .size(11.5)
                                    .color(self.theme.ink_secondary),
                            );
                        });
                    if clear {
                        self.pending_prompt = None;
                    }
                }

                if let Some(err) = &self.connect_error {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(err)
                            .size(11.5)
                            .color(Color32::from_rgb(235, 92, 102)),
                    );
                }
            });

        if want_connect {
            self.connect(ctx, daemon_url);
        } else if want_demo {
            self.connect_demo(ctx, daemon_url);
        }
    }
}
