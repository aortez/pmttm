//! Offline print reviews shared by the recorder, CLI and desktop.
mod content;
mod render;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use pmttm_core::{
    AlertSeverity, FrameTime, HealthAlert, RunMetadata, TIMELAPSE_FPS, TelemetryPoint, VideoSegment,
};
use serde::{Serialize, de::DeserializeOwned};

use content::Content;
pub use content::set_content;

pub const REVIEW_FILE: &str = "pmttm-review.html";

#[derive(Serialize)]
pub struct Report {
    pub id: String,
    pub path: PathBuf,
    pub warnings: Vec<String>,
}

#[derive(Serialize)]
struct Review {
    run: RunMetadata,
    samples: Vec<TelemetryPoint>,
    frames: Vec<Frame>,
    estimated_times: bool,
    timelapse_fps: Option<u32>,
    videos: Vec<RecordedVideo>,
    video_markers: Vec<VideoMarker>,
    alert_markers: Vec<VideoMarker>,
    content: Content,
    warnings: Vec<String>,
}

#[derive(Serialize)]
struct Frame {
    path: String,
    at_s: f64,
}

#[derive(Serialize)]
struct RecordedVideo {
    label: String,
    path: String,
    caption: String,
    start_s: f64,
    duration_s: f64,
    fps: u32,
    frame_count: u64,
    end_reason: String,
}

#[derive(Serialize)]
struct VideoMarker {
    at_s: f64,
    label: String,
    text: String,
}

fn invalid(message: impl ToString) -> Error {
    Error::new(ErrorKind::InvalidData, message.to_string())
}

fn metadata(dir: &Path) -> io::Result<RunMetadata> {
    let path = dir.join("run.json");
    if path.is_symlink() || !path.is_file() {
        return Err(invalid(format!("missing or invalid {}", path.display())));
    }
    let run: RunMetadata = serde_json::from_reader(File::open(&path)?)
        .map_err(|e| invalid(format!("{}: {e}", path.display())))?;
    if dir.file_name() != Some(run.id.as_ref()) {
        return Err(invalid("run ID does not match its directory"));
    }
    Ok(run)
}

/// Choose the newest recorded start time, regardless of the file name or last edit.
pub fn find_run(data_dir: &Path, id: &str) -> io::Result<PathBuf> {
    let root = data_dir.join("runs").canonicalize().map_err(|e| {
        Error::new(
            e.kind(),
            format!("{}: {e}", data_dir.join("runs").display()),
        )
    })?;
    if id == "latest" {
        let mut newest = None;
        for item in fs::read_dir(&root)? {
            let item = item?;
            if item.file_type()?.is_dir()
                && let Ok(run) = metadata(&item.path())
            {
                let key = (run.started_at_ms, item.path());
                if newest.as_ref().is_none_or(|old| key > *old) {
                    newest = Some(key);
                }
            }
        }
        return newest
            .map(|(_, path)| path)
            .ok_or_else(|| invalid("no recorded runs found"));
    }
    if id.is_empty() || id == "." || id.contains("..") || id.contains(['/', '\\', ':']) {
        return Err(invalid("expected a run ID"));
    }
    let path = root.join(id);
    if !path.is_dir() || path.is_symlink() {
        return Err(invalid(format!("local run '{id}' not found")));
    }
    metadata(&path)?;
    Ok(path)
}

/// Assets always resolve inside this run, including for the portable export.
fn asset(dir: &Path, name: &str, kind: &str) -> io::Result<&'static str> {
    let mut path = dir.to_owned();
    for part in name.split('/') {
        if matches!(part, "" | "." | "..") || part.contains(['\\', ':']) {
            return Err(invalid(format!("invalid media path '{name}'")));
        }
        path.push(part);
        if path.is_symlink() {
            return Err(invalid(format!("symlink in media path '{name}'")));
        }
    }
    if !path.is_file() {
        return Err(invalid(format!("missing media '{name}'")));
    }
    let ext = path
        .extension()
        .and_then(|x| x.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "gif" => "image/gif",
        "webm" => "video/webm",
        "mp4" => "video/mp4",
        _ => return Err(invalid(format!("unsupported media '{name}'"))),
    };
    if !mime.starts_with(kind) {
        return Err(invalid(format!("wrong media type for '{name}'")));
    }
    Ok(mime)
}

fn records<T: DeserializeOwned>(
    dir: &Path,
    name: &str,
    warnings: &mut Vec<String>,
) -> io::Result<Vec<T>> {
    let path = dir.join(name);
    if !path.try_exists()? {
        return Ok(Vec::new());
    }
    if path.is_symlink() || !path.is_file() {
        return Err(invalid(format!("expected a regular file for {name}")));
    }
    let mut rows = Vec::new();
    let mut skipped = 0;
    for line in BufReader::new(File::open(path)?).lines() {
        let line = line?;
        if !line.trim().is_empty() {
            match serde_json::from_str(&line) {
                Ok(pt) => rows.push(pt),
                Err(_) => skipped += 1,
            }
        }
    }
    if skipped > 0 {
        warnings.push(format!("Skipped {skipped} unreadable rows in {name}."));
    }
    Ok(rows)
}

impl Review {
    fn read(dir: &Path) -> io::Result<Self> {
        let run = metadata(dir)?;
        let mut warnings = Vec::new();
        let mut samples = records::<TelemetryPoint>(dir, "telemetry.ndjson", &mut warnings)?;
        samples.sort_by_key(|x| x.timestamp_ms);
        if (samples.len() as u64) < run.sample_count {
            warnings.push(format!(
                "Found {} of {} recorded samples.",
                samples.len(),
                run.sample_count
            ));
        }
        let times: BTreeMap<_, _> = records::<FrameTime>(dir, "frames.ndjson", &mut warnings)?
            .into_iter()
            .map(|f| (f.name, f.timestamp_ms))
            .collect();
        let mut frames = Vec::new();
        let mut estimated_times = false;
        let photos = dir.join("frames");
        if photos.is_dir() && !photos.is_symlink() {
            for entry in fs::read_dir(&photos)? {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if !entry.file_type()?.is_file()
                    || !name.starts_with("frame_")
                    || !name.ends_with(".jpg")
                {
                    continue;
                }
                let at_ms = match times.get(&name) {
                    Some(t) => *t,
                    None => {
                        estimated_times = true;
                        entry
                            .metadata()?
                            .modified()?
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as i64
                    }
                };
                let end = run.ended_at_ms.unwrap_or(i64::MAX).max(run.started_at_ms);
                frames.push(Frame {
                    path: format!("frames/{name}"),
                    at_s: at_ms
                        .clamp(run.started_at_ms, end)
                        .saturating_sub(run.started_at_ms) as f64
                        / 1000.0,
                });
            }
        }
        frames.sort_by(|a, b| a.path.cmp(&b.path));
        if frames.len() as u64 != run.frame_count {
            warnings.push(format!(
                "Found {} of {} recorded frames.",
                frames.len(),
                run.frame_count
            ));
        }
        let timelapse_fps = if run.timelapse_ready {
            match asset(dir, "timelapse.mp4", "video/") {
                Ok(_) => Some(TIMELAPSE_FPS),
                Err(e) => {
                    warnings.push(e.to_string());
                    None
                }
            }
        } else {
            None
        };

        let end = run.ended_at_ms.unwrap_or(i64::MAX).max(run.started_at_ms);
        let mut raw_videos = records::<VideoSegment>(dir, "video.ndjson", &mut warnings)?;
        raw_videos.sort_by_key(|v| v.started_at_ms);
        let mut valid_segments = Vec::new();
        for seg in raw_videos {
            if !seg.duration_s.is_finite() || seg.duration_s <= 0.0 {
                warnings.push(format!(
                    "Skipped video segment '{}' with invalid duration.",
                    seg.path
                ));
                continue;
            }
            match asset(dir, &seg.path, "video/") {
                Ok(_) => valid_segments.push(seg),
                Err(e) => warnings.push(e.to_string()),
            }
        }
        let multi_video = valid_segments.len() > 1;
        let videos: Vec<RecordedVideo> = valid_segments
            .iter()
            .enumerate()
            .map(|(i, seg)| {
                let label = if multi_video {
                    format!("Video {}", i + 1)
                } else {
                    "Video".to_owned()
                };
                let start_s = seg
                    .started_at_ms
                    .clamp(run.started_at_ms, end)
                    .saturating_sub(run.started_at_ms) as f64
                    / 1000.0;
                let mut caption = format!("{} fps · {} frames", seg.fps, seg.frame_count);
                if seg.end_reason == "camera_stall" {
                    caption.push_str(" · closed on camera stall");
                }
                RecordedVideo {
                    label,
                    path: seg.path.clone(),
                    caption,
                    start_s,
                    duration_s: seg.duration_s,
                    fps: seg.fps,
                    frame_count: seg.frame_count,
                    end_reason: seg.end_reason.clone(),
                }
            })
            .collect();

        let mut video_markers = Vec::new();
        for pair in valid_segments.windows(2).enumerate() {
            let (i, win) = pair;
            let (prev, next) = (&win[0], &win[1]);
            let gap_ms = next.started_at_ms.saturating_sub(prev.ended_at_ms);
            if prev.end_reason == "camera_stall" || gap_ms >= 2_000 {
                let at_s = prev
                    .ended_at_ms
                    .clamp(run.started_at_ms, end)
                    .saturating_sub(run.started_at_ms) as f64
                    / 1000.0;
                let gap_s = (gap_ms.max(0) as f64) / 1000.0;
                video_markers.push(VideoMarker {
                    at_s,
                    label: "Camera gap".to_owned(),
                    text: format!(
                        "Camera feed stalled for {:.1} s between {} and {}.",
                        gap_s,
                        videos[i].label,
                        videos[i + 1].label
                    ),
                });
            }
        }
        if let Some(last) = valid_segments.last()
            && last.end_reason == "camera_stall"
            && let Some(run_end) = run.ended_at_ms
            && run_end.saturating_sub(last.ended_at_ms) >= 2_000
        {
            let at_s = last
                .ended_at_ms
                .clamp(run.started_at_ms, end)
                .saturating_sub(run.started_at_ms) as f64
                / 1000.0;
            let last_label = videos.last().map(|v| v.label.as_str()).unwrap_or("Video");
            video_markers.push(VideoMarker {
                at_s,
                label: "Camera gap".to_owned(),
                text: format!(
                    "Camera feed stalled at the end of {last_label} and did not resume before the run ended."
                ),
            });
        }

        let mut raw_alerts = records::<HealthAlert>(dir, "alerts.ndjson", &mut warnings)?;
        raw_alerts.sort_by_key(|a| (a.updated_at_ms, a.detected_at_ms));
        let mut alert_markers = Vec::new();
        let mut last_seen: BTreeMap<String, (AlertSeverity, bool, bool, String)> = BTreeMap::new();
        for alert in raw_alerts {
            let sig = (
                alert.severity,
                alert.auto_paused,
                alert.acknowledged,
                alert.message.clone(),
            );
            let prev = last_seen.get(&alert.id);
            let ack_only = prev.is_some_and(|(sev, paused, ack, msg)| {
                *sev == alert.severity
                    && *paused == alert.auto_paused
                    && *msg == alert.message
                    && !*ack
                    && alert.acknowledged
            });
            last_seen.insert(alert.id.clone(), sig);
            // Acknowledgment updates are retained in alerts.ndjson without
            // adding noisy duplicate timeline markers in the review page.
            if ack_only {
                continue;
            }
            let event_ms = alert.updated_at_ms.max(alert.detected_at_ms);
            let at_s = event_ms
                .clamp(run.started_at_ms, end)
                .saturating_sub(run.started_at_ms) as f64
                / 1000.0;
            let sev = match alert.severity {
                AlertSeverity::Critical => "Critical alert",
                AlertSeverity::Warning => "Warning alert",
                AlertSeverity::Info => "Health note",
            };
            let mut text = alert.message;
            if alert.auto_paused {
                text.push_str(" (auto-paused)");
            }
            alert_markers.push(VideoMarker {
                at_s,
                label: sev.to_owned(),
                text,
            });
        }

        let content = Content::load(dir, &mut warnings)?;
        Ok(Self {
            run,
            samples,
            frames,
            estimated_times,
            timelapse_fps,
            videos,
            video_markers,
            alert_markers,
            content,
            warnings,
        })
    }
}

/// With no output override, only replace our own generated sibling of run.json.
/// An explicit destination is a new, portable snapshot containing the media too.
pub fn generate(dir: &Path, output: Option<&Path>) -> io::Result<Report> {
    // A background stitch, a note and an interactive rebuild can finish together.
    // Lock the stable directory rather than a file replaced by atomic rename.
    #[cfg(unix)]
    let _lock = if output.is_none() {
        let directory = File::open(dir)?;
        directory.lock()?;
        Some(directory)
    } else {
        None
    };
    let review = Review::read(dir)?;
    let path = render::write(dir, output, &review)?;
    Ok(Report {
        id: review.run.id,
        path,
        warnings: review.warnings,
    })
}

pub fn open(path: &Path) -> io::Result<()> {
    let status = std::process::Command::new("xdg-open")
        .arg(path.canonicalize()?)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::other(format!("xdg-open exited with {status}")))
    }
}
