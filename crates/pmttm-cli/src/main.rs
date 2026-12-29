use std::fs;
use std::path::PathBuf;

use bytes::Bytes;
use clap::{Parser, Subcommand, ValueEnum};
use pmttm_core::{
    AddNoteRequest, DEFAULT_DAEMON_URL, InspectBedRequest, PmttmClient, RunOutcome,
    SafetyUpdateRequest, StartPrintRequest,
};

#[derive(Parser, Debug)]
#[command(name = "pmttm", about = "CLI for pmttmd (Print Me To The Moon)")]
struct Cli {
    /// Base URL of the pmttmd HTTP API.
    #[arg(long, env = "PMTTM_URL", default_value = DEFAULT_DAEMON_URL)]
    url: String,

    /// Emit raw JSON responses instead of formatted text.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Show daemon health.
    Health,
    /// Show live printer, job, camera, safety, and recording status.
    Status,
    /// List files on printer USB storage.
    Files {
        /// Optional subfolder relative to /usb/.
        #[arg(long)]
        path: Option<String>,
    },
    /// Upload a .bgcode / .gcode file to printer USB storage (does not auto-start).
    Upload {
        /// Local path to the .bgcode file.
        file: PathBuf,
        /// Remote filename/path on USB (defaults to local filename).
        #[arg(long)]
        name: Option<String>,
        /// Fail if the file already exists on USB.
        #[arg(long)]
        no_overwrite: bool,
    },
    /// Arm or disarm print-start/resume safety controls.
    Arm {
        /// Disarm instead of arming.
        #[arg(long)]
        disarm: bool,
        /// Also confirm the build plate is clear.
        #[arg(long)]
        bed_clear: bool,
    },
    /// Start printing an existing file on USB (requires armed + --bed-clear).
    Start {
        /// File path on USB (e.g. SPATUL~1.BGC).
        path: String,
        /// Confirm the build plate is clear and ready for printing.
        #[arg(long)]
        bed_clear: bool,
    },
    /// Move gantry out of camera view without heating or Z-probing (requires armed).
    InspectBed {
        /// Optional target Z clearance in mm (only increases clearance, max 200 mm).
        #[arg(long)]
        target_z: Option<f64>,
        /// Optional printer model check for M862.3 (defaults to COREONE; empty omits).
        #[arg(long)]
        model: Option<String>,
        /// Wait for the move to settle and save a camera snapshot to this path.
        #[arg(short, long)]
        snapshot: Option<PathBuf>,
    },
    /// Pause the active print job.
    Pause,
    /// Resume a paused print job (requires armed).
    Resume,
    /// Emergency stop / cancel the active print job.
    Stop,
    /// Capture a JPEG snapshot from the Buddy3D camera.
    Snapshot {
        /// Output file path.
        #[arg(short, long, default_value = "snapshot.jpg")]
        output: PathBuf,
    },
    /// List recorded print runs.
    Runs,
    /// Show details for a single recorded run.
    Run {
        /// Run ID.
        id: String,
    },
    /// Build an offline review from a local recording (no daemon connection).
    #[command(after_help = r#"Examples
  pmttm review --open
  pmttm review <ID> --set inspection < inspection.json
  pmttm review <ID> --output portable.html

An inspection.json can be as small as
  {"sections":[{"heading":"Fit","text":"The two halves snap together."}]}

Images and clips use paths relative to the run directory. See docs/review.md."#)]
    Review {
        /// Run ID, or "latest" for the most recently started run.
        #[arg(default_value = "latest")]
        id: String,
        /// Directory containing runs/ (defaults to the daemon's local data directory).
        #[arg(long, env = "PMTTM_DATA_DIR")]
        data_dir: Option<PathBuf>,
        /// Save a portable copy with embedded media to a new HTML file.
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Create or replace review.d/NAME.json from standard input, then rebuild.
        #[arg(long, value_name = "NAME", conflicts_with = "output")]
        set: Option<String>,
        /// Open the result in the default browser.
        #[arg(long)]
        open: bool,
    },
    /// Append a note (and optional outcome/rating) to a recorded run.
    Note {
        /// Run ID.
        id: String,
        /// Note text.
        text: String,
        /// Author tag.
        #[arg(long)]
        author: Option<String>,
        /// Optional updated outcome.
        #[arg(long, value_enum)]
        outcome: Option<OutcomeArg>,
        /// Optional 1..5 quality rating.
        #[arg(long)]
        rating: Option<u8>,
    },
    /// Acknowledge an active print-health alert by ID.
    Ack {
        /// Alert ID shown in `pmttm status`.
        id: String,
    },
    /// Run an on-demand vision print-health check (requires --vision-check-url on pmttmd).
    Check,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OutcomeArg {
    Finished,
    Stopped,
    Failed,
    Unknown,
}

impl From<OutcomeArg> for RunOutcome {
    fn from(value: OutcomeArg) -> Self {
        match value {
            OutcomeArg::Finished => RunOutcome::Finished,
            OutcomeArg::Stopped => RunOutcome::Stopped,
            OutcomeArg::Failed => RunOutcome::Failed,
            OutcomeArg::Unknown => RunOutcome::Unknown,
        }
    }
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let client = PmttmClient::new(&cli.url)?;

    match cli.command {
        Command::Health => {
            let h = client.health().await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&h)?);
            } else {
                println!(
                    "status={} backend={} printer_reachable={} camera_streaming={} active_run={}",
                    h.status,
                    h.backend,
                    h.printer_reachable,
                    h.camera_streaming,
                    h.active_run_id.as_deref().unwrap_or("-")
                );
            }
        }
        Command::Status => {
            let s = client.status().await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&s)?);
            } else {
                println!(
                    "Printer: {} ({})  backend={} reachable={}",
                    s.printer.hostname.as_deref().unwrap_or("unknown"),
                    s.printer.firmware.as_deref().unwrap_or("?"),
                    s.backend,
                    s.printer_reachable
                );
                println!("State:   {}", s.printer.state);
                println!(
                    "Temps:   nozzle {:.1}/{:.1} C  bed {:.1}/{:.1} C",
                    s.printer.temp_nozzle.unwrap_or(0.0),
                    s.printer.target_nozzle.unwrap_or(0.0),
                    s.printer.temp_bed.unwrap_or(0.0),
                    s.printer.target_bed.unwrap_or(0.0)
                );
                if let (Some(x), Some(y)) = (s.printer.axis_x, s.printer.axis_y) {
                    println!(
                        "Fans/XYZ: hotend {} RPM  print {} RPM  X={:.1} Y={:.1} Z={:.2} mm",
                        s.printer.fan_hotend.unwrap_or(0),
                        s.printer.fan_print.unwrap_or(0),
                        x,
                        y,
                        s.printer.axis_z.unwrap_or(0.0)
                    );
                } else {
                    println!(
                        "Fans/Z:  hotend {} RPM  print {} RPM  Z={:.2} mm",
                        s.printer.fan_hotend.unwrap_or(0),
                        s.printer.fan_print.unwrap_or(0),
                        s.printer.axis_z.unwrap_or(0.0)
                    );
                }
                if let Some(m) = &s.metrics {
                    let fmt_fs = |loaded: Option<bool>, raw: Option<&str>| match (loaded, raw) {
                        (Some(true), _) => "loaded".to_owned(),
                        (Some(false), _) => "empty".to_owned(),
                        (None, Some(r)) => r.to_owned(),
                        (None, None) => "?".to_owned(),
                    };
                    println!(
                        "Metrics: extruder={} side={} packets={}",
                        fmt_fs(m.filament_loaded, m.filament_sensor_state.as_deref()),
                        fmt_fs(
                            m.side_filament_loaded,
                            m.side_filament_sensor_state.as_deref()
                        ),
                        m.packet_count
                    );
                }
                if let Some(job) = &s.job {
                    println!(
                        "Job #{}:  {}  {:.1}%  remaining={}s",
                        job.id,
                        job.display_name
                            .as_deref()
                            .or(job.file_name.as_deref())
                            .unwrap_or("?"),
                        job.progress,
                        job.time_remaining_s.unwrap_or(0)
                    );
                }
                if let Some(rec) = &s.recording {
                    let video = if rec.video_recording {
                        format!(", video=on (segments={})", rec.video_segments)
                    } else {
                        String::new()
                    };
                    println!(
                        "Record:  {} (frames={}, samples={}{})",
                        rec.run_id, rec.frame_count, rec.sample_count, video
                    );
                }
                println!(
                    "USB:     available={}  Safety: armed={} bed_clear_confirmed={}",
                    s.storage.available,
                    s.safety.armed,
                    s.safety.bed_clear_confirmed_at_ms.is_some()
                );
                if let Some(h) = &s.health {
                    for alert in &h.active_alerts {
                        let ack = if alert.acknowledged { " [ack]" } else { "" };
                        println!(
                            "Alert:   [{:?}] {} ({}){ack}: {}",
                            alert.severity, alert.id, alert.kind, alert.message
                        );
                    }
                    if let Some(v) = &h.last_vision_check {
                        println!(
                            "Vision:  {} (issue={}, conf={:.0}%) — {}",
                            v.status,
                            v.issue,
                            v.confidence * 100.0,
                            v.summary
                        );
                    }
                }
            }
        }
        Command::Files { path } => {
            let list = client.list_files(path.as_deref()).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.files.is_empty() {
                println!("(no files)");
            } else {
                for f in &list.files {
                    println!("{:<16} {:<10} {}", f.path, f.file_type, f.display_name);
                }
            }
        }
        Command::Upload {
            file,
            name,
            no_overwrite,
        } => {
            let remote = name.unwrap_or_else(|| {
                file.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("upload.bgcode")
                    .to_owned()
            });
            let data = Bytes::from(fs::read(&file)?);
            let resp = client.upload_file(&remote, data, !no_overwrite).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("uploaded {} ({} bytes)", resp.remote_path, resp.bytes);
            }
        }
        Command::Arm { disarm, bed_clear } => {
            let req = SafetyUpdateRequest {
                armed: Some(!disarm),
                bed_clear: if bed_clear { Some(true) } else { None },
            };
            let st = client.set_safety(&req).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                println!(
                    "armed={} bed_clear_confirmed={}",
                    st.armed,
                    st.bed_clear_confirmed_at_ms.is_some()
                );
            }
        }
        Command::Start { path, bed_clear } => {
            let resp = client
                .start_print(&StartPrintRequest { path, bed_clear })
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("{}", resp.message);
            }
        }
        Command::InspectBed {
            target_z,
            model,
            snapshot,
        } => {
            let resp = client
                .inspect_bed(&InspectBedRequest { target_z, model })
                .await?;
            if let Some(dst) = snapshot {
                for step in 0..45 {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    if step >= 2
                        && let Ok(st) = client.status().await
                        && st.printer.is_ready_to_start()
                    {
                        break;
                    }
                }
                let bytes = client.snapshot().await?;
                fs::write(&dst, &bytes)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&resp)?);
                } else {
                    println!(
                        "{}; saved snapshot to {} ({} bytes)",
                        resp.message,
                        dst.display(),
                        bytes.len()
                    );
                }
            } else if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("{}", resp.message);
            }
        }
        Command::Pause => {
            let resp = client.pause_job().await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("{}", resp.message);
            }
        }
        Command::Resume => {
            let resp = client.resume_job().await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("{}", resp.message);
            }
        }
        Command::Stop => {
            let resp = client.stop_job().await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("{}", resp.message);
            }
        }
        Command::Snapshot { output } => {
            let bytes = client.snapshot().await?;
            fs::write(&output, &bytes)?;
            println!("saved {} ({} bytes)", output.display(), bytes.len());
        }
        Command::Runs => {
            let list = client.list_runs().await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.runs.is_empty() {
                println!("(no recorded runs yet)");
            } else {
                for r in &list.runs {
                    println!(
                        "{}  {:?}  {:.0}%  frames={}  timelapse={}  {}",
                        r.id,
                        r.outcome,
                        r.final_progress,
                        r.frame_count,
                        r.timelapse_ready,
                        r.display_name
                    );
                }
            }
        }
        Command::Run { id } => {
            let detail = client.get_run(&id).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&detail)?);
            } else {
                let r = &detail.run;
                println!("Run:       {}", r.id);
                println!("File:      {}", r.display_name);
                println!(
                    "Outcome:   {:?}  ({:.1}%  duration={}s)",
                    r.outcome,
                    r.final_progress,
                    r.duration_s.unwrap_or(0)
                );
                println!(
                    "Media:     {} frames  timelapse_ready={}  video_segments={}",
                    r.frame_count, r.timelapse_ready, r.video_segments
                );
                for seg in &detail.video_segments {
                    println!(
                        "Video:     {} ({:.1}s, {} fps, {} frames, reason={})",
                        seg.path, seg.duration_s, seg.fps, seg.frame_count, seg.end_reason
                    );
                }
                for alert in &detail.alerts {
                    println!(
                        "Alert:     [{:?}] {}: {}",
                        alert.severity, alert.kind, alert.message
                    );
                }
                if let Some(rating) = r.rating {
                    println!("Rating:    {rating}/5");
                }
                for n in &r.notes {
                    println!("Note [{}]: {}", n.author, n.text);
                }
            }
        }
        Command::Review {
            id,
            data_dir,
            output,
            set,
            open,
        } => {
            let root = data_dir.unwrap_or_else(pmttm_core::default_data_dir);
            let dir = pmttm_review::find_run(&root, &id)?;
            if let Some(name) = set {
                let data = std::io::read_to_string(std::io::stdin().lock())?;
                pmttm_review::set_content(&dir, &name, data.as_bytes())?;
            }
            let report = pmttm_review::generate(&dir, output.as_deref())?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                for warning in &report.warnings {
                    eprintln!("warning: {warning}");
                }
                println!("{}", report.path.display());
            }
            if open {
                pmttm_review::open(&report.path)?;
            }
        }
        Command::Note {
            id,
            text,
            author,
            outcome,
            rating,
        } => {
            let meta = client
                .add_note(
                    &id,
                    &AddNoteRequest {
                        author,
                        text,
                        outcome: outcome.map(Into::into),
                        rating,
                    },
                )
                .await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&meta)?);
            } else {
                println!("updated run {} (notes={})", meta.id, meta.notes.len());
            }
        }
        Command::Ack { id } => {
            let resp = client.ack_alert(&id).await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                println!("{}", resp.message);
            }
        }
        Command::Check => {
            let summary = client.run_vision_check().await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&summary)?);
            } else {
                println!(
                    "Vision check: {} (issue={}, confidence={:.0}%) — {}",
                    summary.status,
                    summary.issue,
                    summary.confidence * 100.0,
                    summary.summary
                );
            }
        }
    }

    Ok(())
}
