use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use eframe::egui;
use pmttm_core::DEFAULT_DAEMON_URL;
use pmttm_desktop::app::{DesktopConfig, PmttmApp};
use pmttm_desktop::chat_dock::ChatDockConfig;

#[derive(Parser, Debug)]
#[command(
    name = "pmttm-desktop",
    about = "Native workbench for Prusa CORE One+ (pmttmd) with embedded Playtime Operator Chat"
)]
struct Args {
    /// Base URL of the local pmttmd daemon.
    #[arg(long, env = "PMTTM_URL", default_value = DEFAULT_DAEMON_URL)]
    url: String,

    /// Managed Playtime profile for docked Operator Chat.
    #[arg(long, env = "PMTTM_CHAT_PROFILE")]
    chat_profile: Option<String>,

    /// Direct verified inference endpoint URL for Operator Chat.
    #[arg(long, env = "PMTTM_CHAT_ENDPOINT")]
    chat_endpoint: Option<String>,

    /// Reviewed model lock file matching --chat-endpoint.
    #[arg(long, env = "PMTTM_CHAT_MODEL_LOCK")]
    chat_model_lock: Option<PathBuf>,

    /// Path to Playtime run-strata.py launcher script.
    #[arg(long, env = "PMTTM_CHAT_LAUNCHER")]
    chat_launcher: Option<PathBuf>,

    /// Path to playtime-chat binary.
    #[arg(long, env = "PLAYTIME_CHAT_BIN")]
    chat_bin: Option<PathBuf>,

    /// Private UI state directory for Operator Chat sessions.
    #[arg(long, env = "PMTTM_CHAT_STATE_DIR")]
    chat_state_dir: Option<PathBuf>,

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
    let config = DesktopConfig {
        daemon_url: args.url,
        camera_live: !args.no_camera,
        chat: ChatDockConfig {
            profile: args.chat_profile,
            endpoint: args.chat_endpoint,
            model_lock: args.chat_model_lock,
            launcher: args.chat_launcher,
            playtime_chat_bin: args.chat_bin,
            state_dir: args.chat_state_dir,
            demo: args.chat_demo,
            open_on_start: !args.chat_closed,
        },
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
