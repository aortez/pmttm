use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use pmttm_core::{DEFAULT_BIND, DEFAULT_PRINTER_URL, default_api_key_file, default_data_dir};
use pmttmd::backend::{MockPrinterBackend, PrinterBackend, PrusaLinkBackend};
use pmttmd::camera::{CameraHub, CameraSource};
use pmttmd::health::{HealthWatchConfig, HealthWatcher, VisionCheckConfig};
use pmttmd::metrics::MetricsHub;
use pmttmd::recorder::RunRecorder;
use pmttmd::server::{AppState, router};
use pmttmd::video::VideoRecordConfig;
use tokio::net::TcpListener;
use tracing::info;

#[derive(Parser, Debug)]
#[command(
    name = "pmttmd",
    about = "Local daemon and print-run recorder for Prusa CORE One+"
)]
struct Args {
    /// Address to bind the HTTP API server on.
    #[arg(long, env = "PMTTM_BIND", default_value = DEFAULT_BIND)]
    bind: SocketAddr,

    /// PrusaLink base URL (e.g. http://prusalink.local).
    #[arg(long, env = "PMTTM_PRINTER_URL", default_value = DEFAULT_PRINTER_URL)]
    printer_url: String,

    /// Path to file containing the PrusaLink password / API key.
    #[arg(long, env = "PMTTM_API_KEY_FILE")]
    api_key_file: Option<PathBuf>,

    /// Optional Buddy3D Camera RTSP stream URL (e.g. rtsp://camera.local:554/live, without trailing slash).
    #[arg(long, env = "PMTTM_CAMERA_RTSP")]
    camera_rtsp: Option<String>,

    /// Disable camera capture completely.
    #[arg(long)]
    no_camera: bool,

    /// Frame rate for the on-demand RTSP camera pump when active.
    #[arg(long, env = "PMTTM_CAMERA_FPS", default_value_t = 5)]
    camera_fps: u32,

    /// Idle seconds before disconnecting from RTSP when no print or viewer is active.
    #[arg(long, env = "PMTTM_CAMERA_IDLE_SECS", default_value_t = 60)]
    camera_idle_secs: u64,

    /// Directory where print runs, snapshots, telemetry, and timelapses are saved.
    #[arg(long, env = "PMTTM_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Printer poll interval in milliseconds.
    #[arg(long, env = "PMTTM_POLL_MS", default_value_t = 2000)]
    poll_ms: u64,

    /// Optional UDP bind address for Prusa-Firmware-Buddy InfluxDB metrics (e.g. 0.0.0.0:8514).
    #[arg(long, env = "PMTTM_METRICS_BIND")]
    metrics_bind: Option<SocketAddr>,

    /// Opt-in: record stall-resilient normal-speed MP4 video segments during prints.
    #[arg(long, env = "PMTTM_RECORD_VIDEO", default_value_t = false)]
    record_video: bool,

    /// Target frame rate for recorded normal-speed video segments (1..=15).
    #[arg(long, env = "PMTTM_RECORD_VIDEO_FPS", default_value_t = 5)]
    record_video_fps: u32,

    /// Seconds without a fresh camera frame before closing a video segment cleanly on stall.
    #[arg(long, env = "PMTTM_RECORD_VIDEO_STALL_SECS", default_value_t = 5)]
    record_video_stall_secs: u64,

    /// Opt-in: automatically pause (never cancel) an active print on confirmed critical health alerts.
    #[arg(long, env = "PMTTM_AUTO_PAUSE_ON_CRITICAL", default_value_t = false)]
    auto_pause_on_critical: bool,

    /// Optional OpenAI-compatible vision endpoint URL for periodic print-failure checks.
    #[arg(long, env = "PMTTM_VISION_CHECK_URL")]
    vision_check_url: Option<String>,

    /// Model name to pass to --vision-check-url.
    #[arg(long, env = "PMTTM_VISION_CHECK_MODEL")]
    vision_check_model: Option<String>,

    /// Optional file containing a Bearer API key for --vision-check-url.
    #[arg(long, env = "PMTTM_VISION_CHECK_API_KEY_FILE")]
    vision_check_api_key_file: Option<PathBuf>,

    /// Interval in seconds between automated periodic vision health checks during active prints.
    #[arg(long, env = "PMTTM_VISION_CHECK_INTERVAL_SECS", default_value_t = 180)]
    vision_check_interval_secs: u64,

    /// Run against an in-memory simulated printer & mock camera (no hardware required).
    #[arg(long)]
    mock: bool,

    /// Progress increment per poll in `--mock` mode.
    #[arg(long, default_value_t = 5.0)]
    mock_step: f64,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "pmttmd=info,tower_http=info".into()),
        )
        .init();

    let args = Args::parse();
    let data_dir = args.data_dir.unwrap_or_else(default_data_dir);
    let video_config = VideoRecordConfig {
        enabled: args.record_video,
        fps: args.record_video_fps,
        stall_timeout: Duration::from_secs(args.record_video_stall_secs.max(1)),
        encoder_program: None,
    };
    let recorder = RunRecorder::with_video(&data_dir, video_config)?;

    let (backend, camera_source): (Arc<dyn PrinterBackend>, CameraSource) = if args.mock {
        let cam = if args.no_camera {
            CameraSource::Disabled
        } else {
            CameraSource::Mock {
                fps: args.camera_fps,
            }
        };
        (Arc::new(MockPrinterBackend::new(args.mock_step)), cam)
    } else {
        let key_path = args.api_key_file.unwrap_or_else(default_api_key_file);
        let api_key = fs::read_to_string(&key_path)
            .map_err(|e| {
                format!(
                    "failed to read PrusaLink API key from {}: {e}",
                    key_path.display()
                )
            })?
            .trim()
            .to_owned();
        if api_key.is_empty() {
            return Err(format!("PrusaLink API key file {} is empty", key_path.display()).into());
        }
        let cam = if args.no_camera {
            CameraSource::Disabled
        } else if let Some(url) = args
            .camera_rtsp
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            CameraSource::Rtsp {
                url: url.to_owned(),
                fps: args.camera_fps,
            }
        } else {
            CameraSource::Disabled
        };
        (
            Arc::new(PrusaLinkBackend::new(&args.printer_url, api_key)?),
            cam,
        )
    };

    let camera = CameraHub::new(camera_source, Duration::from_secs(args.camera_idle_secs));
    let metrics = match args.metrics_bind {
        Some(addr) => MetricsHub::bind(addr).await?,
        None => MetricsHub::disabled(),
    };
    let vision = match args
        .vision_check_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        Some(url) => {
            let model = args
                .vision_check_model
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .ok_or("--vision-check-model is required when --vision-check-url is set")?
                .to_owned();
            let api_key = match args.vision_check_api_key_file {
                Some(path) => {
                    let key = fs::read_to_string(&path)
                        .map_err(|e| {
                            format!("failed to read vision API key from {}: {e}", path.display())
                        })?
                        .trim()
                        .to_owned();
                    (!key.is_empty()).then_some(key)
                }
                None => None,
            };
            Some(VisionCheckConfig {
                endpoint_url: url.to_owned(),
                model,
                api_key,
                interval: Duration::from_secs(args.vision_check_interval_secs.max(15)),
                min_progress: 2.0,
                min_confidence: 0.7,
                confirm_count: 2,
            })
        }
        None => None,
    };
    let health = Arc::new(HealthWatcher::new(HealthWatchConfig {
        auto_pause_on_critical: args.auto_pause_on_critical,
        vision,
        ..Default::default()
    })?);
    let state = AppState::with_all(backend, camera, recorder, metrics, health);

    // Perform an initial poll before accepting traffic, then run background poller.
    let _ = state.refresh_poll().await;
    let poller_handle =
        Arc::clone(&state).spawn_poller(Duration::from_millis(args.poll_ms.max(250)));
    let vision_handle = Arc::clone(&state).spawn_vision_watcher();

    let listener = TcpListener::bind(args.bind).await?;
    info!(
        bind = %args.bind,
        backend = state.backend.kind(),
        data_dir = %data_dir.display(),
        "pmttmd listening"
    );

    let shutdown_state = Arc::clone(&state);
    axum::serve(listener, router(Arc::clone(&state)))
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            // Immediately stop polling and close long-lived streaming HTTP responses
            // so Axum can drain promptly and recorder finalization can complete.
            shutdown_state.trigger_shutdown();
        })
        .await?;
    let _ = poller_handle.await;
    let _ = vision_handle.await;
    state.recorder.shutdown().await;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    info!("pmttmd shutting down");
}
