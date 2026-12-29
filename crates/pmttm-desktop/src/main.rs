use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use eframe::egui;
use pmttm_core::default_desktop_settings_path;
use pmttm_desktop::app::{DesktopConfig, PmttmApp};
use pmttm_desktop::chat_dock::ChatDockConfig;
use pmttm_desktop::settings::DesktopSettings;

#[derive(Parser, Debug)]
#[command(
    name = "pmttm-desktop",
    about = "Native workbench for Prusa CORE One+ (pmttmd) with embedded Playtime Operator Chat"
)]
struct Args {
    /// Path to persistent desktop settings JSON file.
    #[arg(long, env = "PMTTM_DESKTOP_CONFIG")]
    config: Option<PathBuf>,

    /// Base URL of the local pmttmd daemon (overrides saved setting).
    #[arg(long, env = "PMTTM_URL")]
    url: Option<String>,

    /// Managed Playtime profile for docked Operator Chat (overrides saved setting).
    #[arg(long, env = "PMTTM_CHAT_PROFILE")]
    chat_profile: Option<String>,

    /// Direct verified inference endpoint URL for Operator Chat.
    #[arg(long, env = "PMTTM_CHAT_ENDPOINT")]
    chat_endpoint: Option<String>,

    /// Reviewed model lock file matching --chat-endpoint.
    #[arg(long, env = "PMTTM_CHAT_MODEL_LOCK")]
    chat_model_lock: Option<PathBuf>,

    /// Path to Playtime run-strata.py launcher script (overrides saved setting).
    #[arg(long, env = "PMTTM_CHAT_LAUNCHER")]
    chat_launcher: Option<PathBuf>,

    /// Path to playtime-chat binary (overrides saved setting).
    #[arg(long, env = "PLAYTIME_CHAT_BIN")]
    chat_bin: Option<PathBuf>,

    /// Private UI state directory for Operator Chat sessions (overrides saved setting).
    #[arg(long, env = "PMTTM_CHAT_STATE_DIR")]
    chat_state_dir: Option<PathBuf>,

    /// PrusaSlicer executable path or name for Slice & Upload (overrides saved setting).
    #[arg(long, env = "PMTTM_SLICER_BIN")]
    slicer_bin: Option<PathBuf>,

    /// PrusaSlicer .ini config file for Slice & Upload (overrides saved setting).
    #[arg(long, env = "PMTTM_SLICER_CONFIG")]
    slicer_config: Option<PathBuf>,

    /// Start the docked Operator Chat drawer in offline demo mode.
    #[arg(long)]
    chat_demo: bool,

    /// Start with the Operator Chat drawer collapsed instead of open.
    #[arg(long)]
    chat_closed: bool,

    /// Start with live camera polling paused.
    #[arg(long)]
    no_camera: bool,

    /// Initial window size as WxH.
    #[arg(long, default_value = "1440x900")]
    size: String,
}

fn parse_size(raw: &str) -> [f32; 2] {
    if let Some((w, h)) = raw.split_once('x')
        && let (Ok(w), Ok(h)) = (w.parse::<f32>(), h.parse::<f32>())
        && w >= 640.0
        && h >= 480.0
    {
        return [w, h];
    }
    [1440.0, 900.0]
}

fn main() -> ExitCode {
    let args = Args::parse();
    let size = parse_size(&args.size);

    let settings_path = args.config.unwrap_or_else(default_desktop_settings_path);
    let (saved, startup_warning, settings_load_failed) = match DesktopSettings::load(&settings_path)
    {
        Ok(saved) => (saved, None, false),
        Err(err) => {
            eprintln!("pmttm-desktop warning: {err}");
            (
                DesktopSettings::default(),
                Some(format!(
                    "Could not load settings ({err}); using defaults until saved."
                )),
                true,
            )
        }
    };

    let daemon_url = args
        .url
        .map(|u| u.trim().to_owned())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| saved.daemon_url.clone());
    let camera_live = if args.no_camera {
        false
    } else {
        saved.camera_live
    };
    let chat_open = if args.chat_closed {
        false
    } else {
        saved.chat_open
    };

    let slicer_bin = args
        .slicer_bin
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| saved.slicer_bin.clone());
    let slicer_config = args
        .slicer_config
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| saved.slicer_config.clone());

    let config = DesktopConfig {
        daemon_url,
        camera_live,
        slicer_bin,
        slicer_config,
        chat: ChatDockConfig {
            profile: args.chat_profile.or_else(|| saved.chat_profile.clone()),
            endpoint: args.chat_endpoint,
            model_lock: args.chat_model_lock,
            launcher: args.chat_launcher.or_else(|| saved.chat_launcher.clone()),
            playtime_chat_bin: args.chat_bin.or_else(|| saved.chat_bin.clone()),
            state_dir: args.chat_state_dir.or_else(|| saved.chat_state_dir.clone()),
            demo: args.chat_demo,
            open_on_start: chat_open,
        },
        settings: saved,
        settings_path: Some(settings_path),
        settings_load_failed,
        startup_warning,
        offline_test: false,
    };

    let res = eframe::run_native(
        "PMTTM — Prusa CORE One+ Workbench",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size(size)
                .with_min_inner_size([920.0, 620.0]),
            ..Default::default()
        },
        Box::new(move |cc| Ok(Box::new(PmttmApp::new(&cc.egui_ctx, config)))),
    );
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("pmttm-desktop error: {err}");
            ExitCode::FAILURE
        }
    }
}
