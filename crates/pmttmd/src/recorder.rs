use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pmttm_core::{
    ActiveRecording, AddNoteRequest, HealthAlert, RunDetailResponse, RunMetadata, RunNote,
    RunOutcome, TelemetryPoint, sanitize_slug,
};
use time::OffsetDateTime;
use time::format_description::parse_borrowed;
use tokio::process::Command;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::backend::PrinterPoll;
use crate::camera::{CameraHub, FrameData, now_ms};
use crate::video::{VideoRecordConfig, VideoSession, load_video_segments};

const TELEMETRY_INTERVAL_MS: i64 = 5_000;
const HEARTBEAT_FRAME_INTERVAL_MS: i64 = 60_000;
const MIN_LAYER_FRAME_GAP_MS: i64 = 2_000;
const MIN_Z_STEP_MM: f64 = 0.05;
/// Ignore sudden large Z jumps (e.g. end-of-print bed parking to Z=168 mm).
const MAX_SINGLE_LAYER_JUMP_MM: f64 = 20.0;
/// Z heights at or below this threshold indicate the nozzle is down on early print layers.
const FIRST_LAYER_CEILING_MM: f64 = 1.0;
/// Drop size that indicates an initial seed caught preheat/purge clearance instead of layer 1.
const PURGE_RESEED_DROP_MM: f64 = 1.0;

struct ActiveRun {
    meta: RunMetadata,
    dir: PathBuf,
    last_telemetry_ms: i64,
    last_state: String,
    last_frame_ms: i64,
    layer_tracking_active: bool,
    layer_advances: u64,
    prev_poll_z: Option<f64>,
    max_layer_z: Option<f64>,
    last_captured_layer_z: Option<f64>,
    last_meta_flush_ms: i64,
    video_session: Option<VideoSession>,
}

pub const INSPECT_BED_FILENAME: &str = "pmttm_inspect_bed.gcode";

/// Snapshot of recorder state produced by [`RunRecorder::on_poll`].
#[derive(Clone, Debug, Default)]
pub struct PollRecordState {
    pub active_run_id: Option<String>,
    pub suppressed_utility: bool,
}

struct UtilitySuppression {
    remote_path: String,
    expires_at_ms: i64,
}

pub struct RunRecorder {
    runs_dir: PathBuf,
    video_config: VideoRecordConfig,
    shutting_down: AtomicBool,
    active: Mutex<Option<ActiveRun>>,
    finalizers: Mutex<Vec<JoinHandle<()>>>,
    utility_suppression: Mutex<Option<UtilitySuppression>>,
}

impl RunRecorder {
    pub fn new(data_dir: &Path) -> std::io::Result<Arc<Self>> {
        Self::with_video(data_dir, VideoRecordConfig::default())
    }

    pub fn with_video(
        data_dir: &Path,
        video_config: VideoRecordConfig,
    ) -> std::io::Result<Arc<Self>> {
        let runs_dir = data_dir.join("runs");
        fs::create_dir_all(&runs_dir)?;
        let recorder = Arc::new(Self {
            runs_dir,
            video_config,
            shutting_down: AtomicBool::new(false),
            active: Mutex::new(None),
            finalizers: Mutex::new(Vec::new()),
            utility_suppression: Mutex::new(None),
        });
        recorder.close_orphaned_runs();
        Ok(recorder)
    }

    /// Suppress automatic run creation for a short-lived utility job (such as
    /// zero-heat `inspect-bed`) so it does not pollute recorded print runs.
    pub async fn suppress_utility_job(&self, remote_path: &str, ttl: Duration) {
        let mut guard = self.utility_suppression.lock().await;
        *guard = Some(UtilitySuppression {
            remote_path: remote_path.to_owned(),
            expires_at_ms: now_ms() + ttl.as_millis() as i64,
        });
    }

    async fn is_suppressed_utility_job(&self, poll: &PrinterPoll, now: i64) -> bool {
        let is_named_utility = poll.job.as_ref().is_some_and(|job| {
            [
                job.file_name.as_deref(),
                job.display_name.as_deref(),
                job.file_path.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|name| {
                let lower = name.to_ascii_lowercase();
                lower.contains("pmttm_inspect_bed") || lower.ends_with(INSPECT_BED_FILENAME)
            })
        });
        if is_named_utility {
            return true;
        }
        let mut guard = self.utility_suppression.lock().await;
        if let Some(sup) = guard.as_ref() {
            if now > sup.expires_at_ms {
                *guard = None;
                return false;
            }
            if !poll.printer.is_active_print() {
                return false;
            }
            let path_matches = poll.job.as_ref().is_none_or(|job| {
                let target = sup.remote_path.to_ascii_lowercase();
                [
                    job.file_name.as_deref(),
                    job.display_name.as_deref(),
                    job.file_path.as_deref(),
                ]
                .into_iter()
                .flatten()
                .any(|name| {
                    let lower = name.to_ascii_lowercase();
                    lower == target || lower.ends_with(&target) || lower.starts_with("pmttm_")
                })
            });
            return path_matches;
        }
        false
    }

    fn close_orphaned_runs(&self) {
        let Ok(entries) = fs::read_dir(&self.runs_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let meta_path = entry.path().join("run.json");
            let Ok(text) = fs::read_to_string(&meta_path) else {
                continue;
            };
            let Ok(mut meta) = serde_json::from_str::<RunMetadata>(&text) else {
                continue;
            };
            if meta.outcome == RunOutcome::InProgress {
                meta.outcome = RunOutcome::Unknown;
                meta.ended_at_ms.get_or_insert_with(now_ms);
                if let Some(end) = meta.ended_at_ms {
                    meta.duration_s = Some(((end - meta.started_at_ms).max(0) / 1000) as u64);
                }
                let segments = load_video_segments(&entry.path());
                if !segments.is_empty() {
                    meta.video_ready = true;
                    meta.video_segments = segments.len() as u32;
                }
                let alerts = load_alerts(&entry.path());
                if !alerts.is_empty() {
                    meta.alert_count = meta.alert_count.max(alerts.len() as u32);
                }
                let _ = write_json_atomic(&meta_path, &meta);
            }
        }
    }

    /// Gracefully flush any in-progress video segment, close any active run,
    /// and await all in-flight background finalizers when `pmttmd` shuts down.
    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);

        let active = {
            let mut guard = self.active.lock().await;
            let mut run = guard.take();
            if let Some(r) = run.as_mut()
                && let Some(vs) = r.video_session.as_ref()
            {
                vs.request_stop(now_ms());
            }
            run
        };
        if let Some(mut run) = active {
            let end_ms = now_ms();
            let segments = match run.video_session.take() {
                Some(session) => session.finish(end_ms).await,
                None => load_video_segments(&run.dir),
            };
            run.meta.outcome = RunOutcome::Unknown;
            run.meta.ended_at_ms = Some(end_ms);
            run.meta.duration_s = Some(((end_ms - run.meta.started_at_ms).max(0) / 1000) as u64);
            if !segments.is_empty() {
                run.meta.video_ready = true;
                run.meta.video_segments = segments.len() as u32;
            }
            let _ = write_json_atomic(&run.dir.join("run.json"), &run.meta);
            refresh_review_async(run.dir).await;
        }

        // Wait for any already-completed run finalizers (video flush, timelapse,
        // review rebuild) so completed recordings are never left half-published.
        loop {
            let pending: Vec<JoinHandle<()>> = {
                let mut guard = self.finalizers.lock().await;
                std::mem::take(&mut *guard)
            };
            if pending.is_empty() {
                break;
            }
            for handle in pending {
                let _ = handle.await;
            }
        }
    }

    async fn track_finalizer(&self, handle: JoinHandle<()>) {
        let mut guard = self.finalizers.lock().await;
        guard.retain(|h| !h.is_finished());
        guard.push(handle);
    }

    /// Persist a health alert into the matching active run's `alerts.ndjson`
    /// so it appears in `GET /api/v1/runs/{id}` and `pmttm-review.html`.
    /// When `expected_run_id` is supplied, stale alerts from an earlier run are ignored.
    pub async fn record_alert_for_run(&self, expected_run_id: Option<&str>, alert: &HealthAlert) {
        let mut guard = self.active.lock().await;
        let Some(run) = guard.as_mut() else {
            return;
        };
        if let Some(expected) = expected_run_id
            && run.meta.id != expected
        {
            return;
        }
        if let Err(err) = append_record(&run.dir.join("alerts.ndjson"), alert) {
            warn!(error = %err, dir = %run.dir.display(), "failed to append alerts.ndjson");
            return;
        }
        run.meta.alert_count += 1;
        let _ = write_json_atomic(&run.dir.join("run.json"), &run.meta);
    }

    pub async fn active_summary(&self) -> Option<ActiveRecording> {
        let guard = self.active.lock().await;
        guard.as_ref().map(|r| ActiveRecording {
            run_id: r.meta.id.clone(),
            started_at_ms: r.meta.started_at_ms,
            frame_count: r.meta.frame_count,
            sample_count: r.meta.sample_count,
            video_recording: r.video_session.is_some(),
            video_segments: r
                .video_session
                .as_ref()
                .map_or(0, VideoSession::completed_segment_count),
        })
    }

    pub async fn on_poll(
        self: &Arc<Self>,
        poll: &PrinterPoll,
        camera: &Arc<CameraHub>,
    ) -> PollRecordState {
        if self.shutting_down.load(Ordering::SeqCst) {
            return PollRecordState::default();
        }
        let state = poll.printer.normalized_state();
        let is_active = poll.printer.is_active_print();
        // Standalone ATTENTION/PAUSED without a job (e.g. heating the nozzle for
        // cleaning) must not open a bogus print run; keep already-open runs active.
        let can_start_run = state == "PRINTING" || (is_active && poll.job.is_some());
        let incoming_job_id = poll.job.as_ref().map(|j| j.id);
        let now = now_ms();

        if is_active && self.is_suppressed_utility_job(poll, now).await {
            let guard = self.active.lock().await;
            if guard.is_none() {
                return PollRecordState {
                    active_run_id: None,
                    suppressed_utility: true,
                };
            }
        }
        if !is_active {
            let mut sup = self.utility_suppression.lock().await;
            if sup.as_ref().is_some_and(|s| now > s.expires_at_ms) {
                *sup = None;
            }
        }

        let mut to_finalize: Option<(RunMetadata, PathBuf, i64, Option<VideoSession>)> = None;
        let mut need_frame_capture: Option<(PathBuf, u64, Option<f64>)> = None;
        let active_run_id: Option<String>;

        {
            let mut guard = self.active.lock().await;
            if self.shutting_down.load(Ordering::SeqCst) {
                return PollRecordState::default();
            }

            // If a different job started while a previous run was still open, close the old one.
            let job_switched = guard.as_ref().is_some_and(|r| {
                is_active
                    && incoming_job_id.is_some()
                    && r.meta.job_id.is_some()
                    && r.meta.job_id != incoming_job_id
            });

            if (!is_active || job_switched)
                && let Some(mut old) = guard.take()
            {
                // Signal the previous video session synchronously at the exact run
                // boundary before any snapshot awaits or new run creation.
                let video_session = old.video_session.take();
                if let Some(vs) = video_session.as_ref() {
                    vs.request_stop(now);
                }
                let outcome = infer_outcome(&state, old.meta.final_progress);
                old.meta.outcome = outcome;
                old.meta.ended_at_ms = Some(now);
                old.meta.duration_s = Some(((now - old.meta.started_at_ms).max(0) / 1000) as u64);
                let _ = append_telemetry(&old.dir, &telemetry_point(now, poll));
                old.meta.sample_count += 1;
                let _ = write_json_atomic(&old.dir.join("run.json"), &old.meta);
                to_finalize = Some((old.meta, old.dir, now, video_session));
            }

            if is_active {
                if guard.is_none() && can_start_run {
                    // When switching directly from a closed run, ensure the new run's
                    // start timestamp is strictly after the old run's stop cutoff so
                    // boundary frames never belong to both runs.
                    let run_start_ms = if job_switched { now + 1 } else { now };
                    match create_run(&self.runs_dir, run_start_ms, poll) {
                        Ok(mut new_run) => {
                            info!(run_id = %new_run.meta.id, file = %new_run.meta.display_name, "started recording print run");
                            camera.set_recording_active(true);
                            if self.video_config.enabled && camera.is_configured() {
                                new_run.video_session = Some(VideoSession::start(
                                    new_run.dir.clone(),
                                    Arc::clone(camera),
                                    self.video_config.clone(),
                                    new_run.meta.started_at_ms,
                                ));
                            }
                            need_frame_capture =
                                Some((new_run.dir.clone(), 1, new_run.max_layer_z));
                            *guard = Some(new_run);
                        }
                        Err(err) => {
                            warn!(error = %err, dir = %self.runs_dir.display(), "failed to create run directory");
                        }
                    }
                }

                if let Some(run) = guard.as_mut() {
                    if let Some(job) = &poll.job {
                        run.meta.job_id = Some(job.id);
                        run.meta.final_progress = job.progress;
                        if let Some(dn) = &job.display_name
                            && !dn.is_empty()
                        {
                            run.meta.display_name = dn.clone();
                        }
                        if let Some(fnm) = &job.file_name
                            && !fnm.is_empty()
                        {
                            run.meta.file_name = fnm.clone();
                        }
                        if job.file_path.is_some() {
                            run.meta.file_path = job.file_path.clone();
                        }
                    }

                    // Skip Z-based layer tracking during pre-print warmup, homing, mesh
                    // bed leveling (progress == 0%), purge descent (e.g. Z=15 -> 7 -> 0.2
                    // right as progress ticks to 1%), and end-of-print cooldown lift/park.
                    let in_printing_layers = poll.job.as_ref().is_none_or(|j| j.progress > 0.0);
                    let cooling_finish = poll.job.as_ref().is_some_and(|j| j.progress >= 99.0)
                        && poll.printer.target_nozzle.is_some_and(|t| t <= 0.0);
                    let current_z = poll.printer.axis_z.filter(|z| *z >= 0.0);

                    if !run.layer_tracking_active && in_printing_layers && !cooling_finish {
                        let descending_from_clearance = current_z.is_some_and(|z| {
                            z > FIRST_LAYER_CEILING_MM
                                && run.prev_poll_z.is_some_and(|prev| z < prev - MIN_Z_STEP_MM)
                        });
                        if !descending_from_clearance {
                            run.layer_tracking_active = true;
                            if let Some(z) = current_z {
                                run.max_layer_z = Some(z);
                                run.meta.max_z = Some(z);
                            }
                        }
                    }

                    let mut z_advanced = false;
                    if run.layer_tracking_active
                        && !cooling_finish
                        && let Some(z) = current_z
                    {
                        match run.max_layer_z {
                            Some(prev_max) => {
                                if run.layer_advances == 0
                                    && z <= FIRST_LAYER_CEILING_MM
                                    && z < prev_max - PURGE_RESEED_DROP_MM
                                {
                                    // Initial seed caught a paused preheat/purge height
                                    // before descending to layer 1; re-seed at layer 1.
                                    run.max_layer_z = Some(z);
                                    run.meta.max_z = Some(z);
                                    run.last_captured_layer_z = None;
                                } else {
                                    let delta = z - prev_max;
                                    if (MIN_Z_STEP_MM..=MAX_SINGLE_LAYER_JUMP_MM).contains(&delta) {
                                        z_advanced = true;
                                        run.layer_advances += 1;
                                        run.max_layer_z = Some(z);
                                        run.meta.max_z =
                                            Some(run.meta.max_z.map_or(z, |m| m.max(z)));
                                    }
                                }
                            }
                            None => {
                                run.max_layer_z = Some(z);
                                run.meta.max_z = Some(z);
                                z_advanced = z > 0.0;
                            }
                        }
                    }
                    if let Some(z) = poll.printer.axis_z {
                        run.prev_poll_z = Some(z);
                    }

                    let state_changed = run.last_state != state;

                    if state_changed
                        || z_advanced
                        || now - run.last_telemetry_ms >= TELEMETRY_INTERVAL_MS
                    {
                        if append_telemetry(&run.dir, &telemetry_point(now, poll)).is_ok() {
                            run.meta.sample_count += 1;
                            run.last_telemetry_ms = now;
                        }
                        run.last_state = state.clone();
                    }

                    if need_frame_capture.is_none() {
                        let layer_frame_due = match (run.max_layer_z, run.last_captured_layer_z) {
                            (Some(max_z), Some(captured_z)) => max_z >= captured_z + MIN_Z_STEP_MM,
                            (Some(max_z), None) => run.layer_tracking_active && max_z > 0.0,
                            _ => false,
                        };
                        let layer_trigger =
                            layer_frame_due && (now - run.last_frame_ms >= MIN_LAYER_FRAME_GAP_MS);
                        let heartbeat_trigger =
                            now - run.last_frame_ms >= HEARTBEAT_FRAME_INTERVAL_MS;
                        if layer_trigger || heartbeat_trigger {
                            let next_idx = run.meta.frame_count + 1;
                            need_frame_capture = Some((run.dir.clone(), next_idx, run.max_layer_z));
                        }
                    }

                    if let Some(vs) = run.video_session.as_ref() {
                        let segs = vs.completed_segment_count();
                        if segs > run.meta.video_segments {
                            run.meta.video_segments = segs;
                            run.meta.video_ready = true;
                        }
                    }

                    if now - run.last_meta_flush_ms >= 15_000 {
                        let _ = write_json_atomic(&run.dir.join("run.json"), &run.meta);
                        run.last_meta_flush_ms = now;
                    }
                }
            }

            if guard.is_none() {
                camera.set_recording_active(false);
            }
            active_run_id = guard.as_ref().map(|r| r.meta.id.clone());
        }

        // Capture frame outside the mutex so camera I/O never blocks HTTP handlers.
        if let Some((dir, idx, frame_layer_z)) = need_frame_capture
            && let Ok(frame) = camera.snapshot(Duration::from_secs(4)).await
            && save_frame(&dir, idx, &frame).is_ok()
        {
            let mut guard = self.active.lock().await;
            if let Some(run) = guard.as_mut()
                && run.dir == dir
            {
                run.meta.frame_count = idx;
                run.last_frame_ms = now;
                if let Some(z) = frame_layer_z {
                    run.last_captured_layer_z = Some(z);
                }
                let _ = write_json_atomic(&run.dir.join("run.json"), &run.meta);
                run.last_meta_flush_ms = now;
            }
        }

        if let Some((mut meta, dir, cutoff_ms, video_session)) = to_finalize {
            // Best-effort final snapshot of the finished bed.
            if let Ok(frame) = camera.snapshot(Duration::from_secs(3)).await {
                let idx = meta.frame_count + 1;
                if save_frame(&dir, idx, &frame).is_ok() {
                    meta.frame_count = idx;
                    self.update_media(&dir, |m| m.frame_count = idx).await;
                }
            }
            info!(
                run_id = %meta.id,
                outcome = ?meta.outcome,
                frames = meta.frame_count,
                "finished recording print run"
            );
            let recorder = Arc::clone(self);
            let handle = tokio::spawn(async move {
                if let Some(session) = video_session {
                    let segments = session.finish(cutoff_ms).await;
                    if !segments.is_empty() {
                        let count = segments.len() as u32;
                        recorder
                            .update_media(&dir, |m| {
                                m.video_ready = true;
                                m.video_segments = count;
                            })
                            .await;
                        info!(run_id = %meta.id, segments = count, "finalized run video segments");
                    }
                }
                if meta.frame_count >= 2 && stitch_timelapse(&dir).await {
                    recorder
                        .update_media(&dir, |m| m.timelapse_ready = true)
                        .await;
                    info!(run_id = %meta.id, "stitched timelapse.mp4");
                }
                refresh_review_async(dir).await;
            });
            self.track_finalizer(handle).await;
        }

        PollRecordState {
            active_run_id,
            suppressed_utility: false,
        }
    }

    // An operator may add a note while the final snapshot or ffmpeg is in flight.
    async fn update_media(&self, dir: &Path, update: impl FnOnce(&mut RunMetadata)) {
        let _guard = self.active.lock().await;
        let path = dir.join("run.json");
        let save = || -> std::io::Result<()> {
            let mut current = serde_json::from_slice(&fs::read(&path)?)?;
            update(&mut current);
            write_json_atomic(&path, &current)
        };
        if let Err(e) = save() {
            warn!(error = %e, dir = %dir.display(), "failed to update run media");
        }
    }

    pub fn list_runs(&self) -> Vec<RunMetadata> {
        let Ok(entries) = fs::read_dir(&self.runs_dir) else {
            return Vec::new();
        };
        let mut runs = Vec::new();
        for entry in entries.flatten() {
            let meta_path = entry.path().join("run.json");
            if let Ok(text) = fs::read_to_string(&meta_path)
                && let Ok(mut meta) = serde_json::from_str::<RunMetadata>(&text)
            {
                let indexed = load_video_segments(&entry.path()).len() as u32;
                if indexed > meta.video_segments {
                    meta.video_segments = indexed;
                    meta.video_ready = true;
                }
                let alert_n = load_alerts(&entry.path()).len() as u32;
                if alert_n > meta.alert_count {
                    meta.alert_count = alert_n;
                }
                runs.push(meta);
            }
        }
        runs.sort_by(|a, b| b.started_at_ms.cmp(&a.started_at_ms));
        runs
    }

    pub fn get_run(&self, run_id: &str) -> Result<RunDetailResponse, String> {
        let dir = self.run_dir(run_id)?;
        let text = fs::read_to_string(dir.join("run.json"))
            .map_err(|_| format!("run '{run_id}' not found"))?;
        let mut run: RunMetadata =
            serde_json::from_str(&text).map_err(|e| format!("corrupt run.json: {e}"))?;
        let mut frames = Vec::new();
        if let Ok(entries) = fs::read_dir(dir.join("frames")) {
            for e in entries.flatten() {
                if let Some(name) = e.file_name().to_str()
                    && name.ends_with(".jpg")
                {
                    frames.push(name.to_owned());
                }
            }
        }
        frames.sort();
        let video_segments = load_video_segments(&dir);
        let indexed = video_segments.len() as u32;
        if indexed > run.video_segments {
            run.video_segments = indexed;
            run.video_ready = true;
        }
        let alerts = load_alerts(&dir);
        let alert_n = alerts.len() as u32;
        if alert_n > run.alert_count {
            run.alert_count = alert_n;
        }
        Ok(RunDetailResponse {
            run,
            frames,
            video_segments,
            alerts,
        })
    }

    pub fn get_telemetry(&self, run_id: &str) -> Result<Vec<TelemetryPoint>, String> {
        let dir = self.run_dir(run_id)?;
        let path = dir.join("telemetry.ndjson");
        let Ok(text) = fs::read_to_string(&path) else {
            return Ok(Vec::new());
        };
        let mut points = Vec::new();
        for line in text.lines() {
            if let Ok(pt) = serde_json::from_str::<TelemetryPoint>(line) {
                points.push(pt);
            }
        }
        Ok(points)
    }

    pub fn frame_path(&self, run_id: &str, frame_name: &str) -> Result<PathBuf, String> {
        validate_safe_name(frame_name)?;
        let path = self.run_dir(run_id)?.join("frames").join(frame_name);
        if path.is_file() {
            Ok(path)
        } else {
            Err(format!("frame '{frame_name}' not found"))
        }
    }

    pub fn timelapse_path(&self, run_id: &str) -> Result<PathBuf, String> {
        let path = self.run_dir(run_id)?.join("timelapse.mp4");
        if path.is_file() {
            Ok(path)
        } else {
            Err(format!("timelapse not ready for run '{run_id}'"))
        }
    }

    pub fn video_segment_path(&self, run_id: &str, segment_name: &str) -> Result<PathBuf, String> {
        validate_safe_name(segment_name)?;
        if !segment_name.ends_with(".mp4") || segment_name.starts_with('.') {
            return Err(format!("invalid video segment '{segment_name}'"));
        }
        let run_dir = self.run_dir(run_id)?;
        if fs::symlink_metadata(&run_dir).map_or(true, |m| m.file_type().is_symlink()) {
            return Err(format!("invalid run directory for '{run_id}'"));
        }
        let expected_rel = format!("video/{segment_name}");
        let indexed = load_video_segments(&run_dir)
            .into_iter()
            .any(|seg| seg.path == expected_rel);
        if !indexed {
            return Err(format!(
                "video segment '{segment_name}' not found for run '{run_id}'"
            ));
        }
        let video_dir = run_dir.join("video");
        let video_dir_meta = fs::symlink_metadata(&video_dir)
            .map_err(|_| format!("video segment '{segment_name}' not found for run '{run_id}'"))?;
        if video_dir_meta.file_type().is_symlink() || !video_dir_meta.is_dir() {
            return Err(format!("invalid video directory for run '{run_id}'"));
        }
        let path = video_dir.join(segment_name);
        let file_meta = fs::symlink_metadata(&path)
            .map_err(|_| format!("video segment '{segment_name}' not found for run '{run_id}'"))?;
        if file_meta.file_type().is_symlink() || !file_meta.is_file() {
            return Err(format!("invalid video segment '{segment_name}'"));
        }
        Ok(path)
    }

    pub async fn add_note(&self, run_id: &str, req: AddNoteRequest) -> Result<RunMetadata, String> {
        if let Some(r) = req.rating
            && !(1..=5).contains(&r)
        {
            return Err("rating must be between 1 and 5".into());
        }
        let dir = self.run_dir(run_id)?;
        let meta_path = dir.join("run.json");
        let note = RunNote {
            timestamp_ms: now_ms(),
            author: req
                .author
                .filter(|a| !a.trim().is_empty())
                .unwrap_or_else(|| "operator".into()),
            text: req.text,
        };

        let mut guard = self.active.lock().await;
        if let Some(active) = guard.as_mut()
            && active.meta.id == run_id
        {
            active.meta.notes.push(note);
            if let Some(outcome) = req.outcome {
                active.meta.outcome = outcome;
            }
            if let Some(rating) = req.rating {
                active.meta.rating = Some(rating);
            }
            write_json_atomic(&meta_path, &active.meta)
                .map_err(|e| format!("failed to write run.json: {e}"))?;
            return Ok(active.meta.clone());
        }

        let text =
            fs::read_to_string(&meta_path).map_err(|_| format!("run '{run_id}' not found"))?;
        let mut meta: RunMetadata =
            serde_json::from_str(&text).map_err(|e| format!("corrupt run.json: {e}"))?;
        meta.notes.push(note);
        if let Some(outcome) = req.outcome {
            meta.outcome = outcome;
        }
        if let Some(rating) = req.rating {
            meta.rating = Some(rating);
        }
        write_json_atomic(&meta_path, &meta)
            .map_err(|e| format!("failed to write run.json: {e}"))?;
        refresh_review(dir);
        Ok(meta)
    }

    fn run_dir(&self, run_id: &str) -> Result<PathBuf, String> {
        validate_safe_name(run_id)?;
        let dir = self.runs_dir.join(run_id);
        if dir.is_dir() {
            Ok(dir)
        } else {
            Err(format!("run '{run_id}' not found"))
        }
    }
}

fn refresh_review(dir: PathBuf) {
    tokio::task::spawn_blocking(move || run_refresh_review(&dir));
}

async fn refresh_review_async(dir: PathBuf) {
    let _ = tokio::task::spawn_blocking(move || run_refresh_review(&dir)).await;
}

fn run_refresh_review(dir: &Path) {
    match pmttm_review::generate(dir, None) {
        Ok(report) => {
            for message in report.warnings {
                warn!(run_id = %report.id, %message, "print review warning");
            }
        }
        Err(e) => warn!(error = %e, dir = %dir.display(), "could not build print review"),
    }
}

fn save_frame(dir: &Path, idx: u64, frame: &FrameData) -> std::io::Result<()> {
    let name = format!("frame_{idx:06}.jpg");
    fs::create_dir_all(dir.join("frames"))?;
    fs::write(dir.join("frames").join(&name), &frame.bytes)?;
    let timing = pmttm_core::FrameTime {
        name,
        timestamp_ms: frame.captured_at_ms,
    };
    if let Err(e) = append_record(&dir.join("frames.ndjson"), &timing) {
        warn!(error = %e, dir = %dir.display(), "missing frame timestamp");
    }
    Ok(())
}

fn validate_safe_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        Err(format!("invalid identifier '{name}'"))
    } else {
        Ok(())
    }
}

fn create_run(runs_dir: &Path, now: i64, poll: &PrinterPoll) -> std::io::Result<ActiveRun> {
    let display_name = poll
        .job
        .as_ref()
        .and_then(|j| j.display_name.clone().or_else(|| j.file_name.clone()))
        .unwrap_or_else(|| "print".into());
    let file_name = poll
        .job
        .as_ref()
        .and_then(|j| j.file_name.clone())
        .unwrap_or_else(|| display_name.clone());
    let slug = sanitize_slug(&display_name);
    let ts = format_utc_stamp();
    let mut id = format!("{ts}-{slug}");
    let mut dir = runs_dir.join(&id);
    let mut suffix = 2u32;
    while dir.exists() {
        id = format!("{ts}-{slug}-{suffix}");
        dir = runs_dir.join(&id);
        suffix += 1;
    }
    fs::create_dir_all(dir.join("frames"))?;

    let layer_tracking_active = poll.job.as_ref().is_none_or(|j| j.progress > 0.0);
    let initial_layer_z = if layer_tracking_active {
        poll.printer.axis_z.filter(|z| *z >= 0.0)
    } else {
        None
    };

    let meta = RunMetadata {
        id,
        job_id: poll.job.as_ref().map(|j| j.id),
        file_name,
        display_name,
        file_path: poll.job.as_ref().and_then(|j| j.file_path.clone()),
        started_at_ms: now,
        ended_at_ms: None,
        duration_s: None,
        outcome: RunOutcome::InProgress,
        final_progress: poll.job.as_ref().map_or(0.0, |j| j.progress),
        max_z: initial_layer_z,
        frame_count: 0,
        sample_count: 0,
        timelapse_ready: false,
        video_ready: false,
        video_segments: 0,
        alert_count: 0,
        rating: None,
        notes: Vec::new(),
    };
    write_json_atomic(&dir.join("run.json"), &meta)?;

    let mut run = ActiveRun {
        meta,
        dir,
        last_telemetry_ms: 0,
        last_state: String::new(),
        last_frame_ms: 0,
        layer_tracking_active,
        layer_advances: 0,
        prev_poll_z: poll.printer.axis_z,
        max_layer_z: initial_layer_z,
        last_captured_layer_z: None,
        last_meta_flush_ms: now,
        video_session: None,
    };
    if append_telemetry(&run.dir, &telemetry_point(now, poll)).is_ok() {
        run.meta.sample_count = 1;
        run.last_telemetry_ms = now;
        run.last_state = poll.printer.normalized_state();
        let _ = write_json_atomic(&run.dir.join("run.json"), &run.meta);
    }
    Ok(run)
}

fn telemetry_point(now: i64, poll: &PrinterPoll) -> TelemetryPoint {
    TelemetryPoint {
        timestamp_ms: now,
        state: poll.printer.normalized_state(),
        progress: poll.job.as_ref().map(|j| j.progress),
        temp_nozzle: poll.printer.temp_nozzle,
        target_nozzle: poll.printer.target_nozzle,
        temp_bed: poll.printer.temp_bed,
        target_bed: poll.printer.target_bed,
        axis_z: poll.printer.axis_z,
        fan_hotend: poll.printer.fan_hotend,
        fan_print: poll.printer.fan_print,
    }
}

fn infer_outcome(state: &str, final_progress: f64) -> RunOutcome {
    match state {
        "FINISHED" => RunOutcome::Finished,
        "STOPPED" => RunOutcome::Stopped,
        "ERROR" => RunOutcome::Failed,
        "IDLE" if final_progress >= 99.0 => RunOutcome::Finished,
        "IDLE" => RunOutcome::Stopped,
        _ => RunOutcome::Unknown,
    }
}

fn append_telemetry(dir: &Path, point: &TelemetryPoint) -> std::io::Result<()> {
    append_record(&dir.join("telemetry.ndjson"), point)
}

fn load_alerts(dir: &Path) -> Vec<HealthAlert> {
    let path = dir.join("alerts.ndjson");
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<HealthAlert>(line).ok())
        .collect()
}

fn append_record(path: &Path, point: &impl serde::Serialize) -> std::io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let line = serde_json::to_string(point).map_err(std::io::Error::other)?;
    writeln!(file, "{line}")
}

fn write_json_atomic<T: serde::Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)
}

fn format_utc_stamp() -> String {
    let now = OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc());
    let fmt =
        parse_borrowed::<2>("[year][month][day]-[hour][minute][second]").expect("valid format");
    now.format(&fmt).unwrap_or_else(|_| format!("{}", now_ms()))
}

async fn stitch_timelapse(run_dir: &Path) -> bool {
    let out = run_dir.join("timelapse.mp4");
    let pattern = run_dir.join("frames/frame_%06d.jpg");
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-framerate",
        &pmttm_core::TIMELAPSE_FPS.to_string(),
        "-i",
    ])
    .arg(&pattern)
    .args([
        "-vf",
        "pad=ceil(iw/2)*2:ceil(ih/2)*2",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        "-crf",
        "24",
        "-movflags",
        "+faststart",
        "-y",
    ])
    .arg(&out)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    let output = cmd.output().await;
    match output {
        Ok(res) if res.status.success() => true,
        Ok(res) => {
            let stderr = String::from_utf8_lossy(&res.stderr);
            warn!(
                status = ?res.status,
                dir = %run_dir.display(),
                stderr = %stderr.trim(),
                "ffmpeg timelapse stitch failed"
            );
            false
        }
        Err(e) => {
            warn!(error = %e, "failed to invoke ffmpeg for timelapse");
            false
        }
    }
}
