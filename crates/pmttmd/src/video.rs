//! Stall-resilient segmented normal-speed video recording for print runs.
//!
//! Subscribes directly to [`CameraHub`]'s in-process JPEG broadcast stream so
//! recording never opens a second RTSP connection to the camera. Frames are
//! paced against wall-clock timestamps into constant-FPS MP4 segments using
//! `ffmpeg`, and any camera outage longer than `stall_timeout` closes the
//! current segment cleanly at the last fresh frame (avoiding frozen-frame
//! inflation) and opens a fresh segment as soon as frames resume.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use bytes::Bytes;
use pmttm_core::VideoSegment;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;
use tracing::{info, warn};

use crate::camera::{CameraHub, FrameData, now_ms};

const DEFAULT_VIDEO_FPS: u32 = 5;
const DEFAULT_STALL_TIMEOUT_SECS: u64 = 5;
const MIN_SEGMENT_FRAMES: u64 = 2;
const FFMPEG_FINALIZE_TIMEOUT: Duration = Duration::from_secs(20);
const ENCODER_RETRY_BACKOFF: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoRecordConfig {
    pub enabled: bool,
    pub fps: u32,
    pub stall_timeout: Duration,
}

impl Default for VideoRecordConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            fps: DEFAULT_VIDEO_FPS,
            stall_timeout: Duration::from_secs(DEFAULT_STALL_TIMEOUT_SECS),
        }
    }
}

impl VideoRecordConfig {
    pub fn clamped_fps(&self) -> u32 {
        self.fps.clamp(1, 15)
    }

    pub fn clamped_stall_timeout(&self) -> Duration {
        self.stall_timeout
            .clamp(Duration::from_millis(500), Duration::from_secs(60))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PaceAction {
    /// Camera stalled past `stall_timeout` since the previous fresh frame;
    /// close the current segment before starting a new one with this frame.
    SplitOnStall,
    /// Frame arrived faster than the target output cadence; keep latest bytes
    /// without advancing the video timeline so playback stays locked to wall clock.
    DropSubtick,
    /// Write `repeat_prev` copies of the previous frame (filling brief jitter)
    /// followed by the newly arrived frame.
    Write { repeat_prev: u64 },
}

/// Pure wall-clock frame pacer for a single constant-FPS video segment.
#[derive(Debug)]
struct FramePacer {
    fps: u32,
    stall_timeout_ms: i64,
    started_at_ms: i64,
    last_fresh_ms: i64,
    frames_written: u64,
    source_frames: u64,
}

impl FramePacer {
    fn start(first_frame_ms: i64, fps: u32, stall_timeout: Duration) -> Self {
        Self {
            fps: fps.clamp(1, 15),
            stall_timeout_ms: stall_timeout.as_millis().clamp(500, 60_000) as i64,
            started_at_ms: first_frame_ms,
            last_fresh_ms: first_frame_ms,
            frames_written: 1,
            source_frames: 1,
        }
    }

    fn on_frame(&mut self, frame_ts_ms: i64) -> PaceAction {
        if frame_ts_ms.saturating_sub(self.last_fresh_ms) >= self.stall_timeout_ms {
            return PaceAction::SplitOnStall;
        }
        let monotonic_ts = frame_ts_ms.max(self.last_fresh_ms);
        self.last_fresh_ms = monotonic_ts;

        let elapsed_ms = monotonic_ts.saturating_sub(self.started_at_ms) as u128;
        let desired_total = ((elapsed_ms * u128::from(self.fps)) / 1000) as u64 + 1;
        if desired_total <= self.frames_written {
            return PaceAction::DropSubtick;
        }

        let max_fill = ((self.stall_timeout_ms as u64 * u64::from(self.fps)) / 1000).max(1);
        let repeat_prev = (desired_total - self.frames_written)
            .saturating_sub(1)
            .min(max_fill);
        self.frames_written += repeat_prev + 1;
        self.source_frames += 1;
        PaceAction::Write { repeat_prev }
    }

    fn duration_s(&self) -> f64 {
        self.frames_written as f64 / f64::from(self.fps)
    }

    fn ended_at_ms(&self) -> i64 {
        self.started_at_ms + ((self.frames_written * 1000) / u64::from(self.fps)) as i64
    }
}

struct OpenSegment {
    index: u32,
    rel_path: String,
    tmp_path: PathBuf,
    final_path: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    pacer: FramePacer,
    last_jpeg: Bytes,
    last_fresh_instant: Instant,
}

impl OpenSegment {
    async fn start(
        run_dir: &Path,
        index: u32,
        first_frame: &FrameData,
        fps: u32,
        stall_timeout: Duration,
    ) -> Result<Self, String> {
        let video_dir = run_dir.join("video");
        fs::create_dir_all(&video_dir)
            .map_err(|e| format!("failed to create {}: {e}", video_dir.display()))?;

        let rel_path = format!("video/segment_{index:03}.mp4");
        let final_path = run_dir.join(&rel_path);
        let tmp_path = video_dir.join(format!(".segment_{index:03}.tmp.mp4"));
        let _ = fs::remove_file(&tmp_path);

        let mut child = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "mjpeg",
                "-framerate",
                &fps.to_string(),
                "-i",
                "-",
                "-vf",
                "pad=ceil(iw/2)*2:ceil(ih/2)*2",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-pix_fmt",
                "yuv420p",
                "-crf",
                "26",
                "-movflags",
                "+faststart",
                "-y",
            ])
            .arg(&tmp_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("failed to spawn ffmpeg for video segment: {e}"))?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "ffmpeg stdin unavailable".to_owned())?;
        if let Err(err) = stdin.write_all(&first_frame.bytes).await {
            let _ = child.kill().await;
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("failed to write initial video frame: {err}"));
        }

        Ok(Self {
            index,
            rel_path,
            tmp_path,
            final_path,
            child,
            stdin: Some(stdin),
            pacer: FramePacer::start(first_frame.captured_at_ms, fps, stall_timeout),
            last_jpeg: first_frame.bytes.clone(),
            last_fresh_instant: Instant::now(),
        })
    }

    async fn write_frame(&mut self, bytes: &Bytes, repeat_prev: u64) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("ffmpeg stdin already closed".into());
        };
        for _ in 0..repeat_prev {
            stdin
                .write_all(&self.last_jpeg)
                .await
                .map_err(|e| format!("ffmpeg write failed: {e}"))?;
        }
        stdin
            .write_all(bytes)
            .await
            .map_err(|e| format!("ffmpeg write failed: {e}"))?;
        self.last_jpeg = bytes.clone();
        Ok(())
    }

    async fn finish(mut self, run_dir: &Path, end_reason: &str) -> Option<VideoSegment> {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.shutdown().await;
            drop(stdin);
        }

        let mut stderr = self.child.stderr.take();
        let wait_res = tokio::time::timeout(FFMPEG_FINALIZE_TIMEOUT, self.child.wait()).await;
        let status = match wait_res {
            Ok(Ok(status)) => Some(status),
            Ok(Err(err)) => {
                warn!(error = %err, segment = %self.rel_path, "waiting on ffmpeg failed");
                let _ = self.child.kill().await;
                None
            }
            Err(_) => {
                warn!(segment = %self.rel_path, "ffmpeg finalize timed out; killing encoder");
                let _ = self.child.kill().await;
                let _ = self.child.wait().await;
                None
            }
        };

        let ok = status.is_some_and(|s| s.success());
        if !ok {
            let mut err_buf = String::new();
            if let Some(mut se) = stderr.take() {
                let _ = se.read_to_string(&mut err_buf).await;
            }
            warn!(
                segment = %self.rel_path,
                status = ?status,
                stderr = %err_buf.trim(),
                "video segment encoder exited unsuccessfully; discarding partial file"
            );
            let _ = fs::remove_file(&self.tmp_path);
            return None;
        }

        if self.pacer.frames_written < MIN_SEGMENT_FRAMES {
            let _ = fs::remove_file(&self.tmp_path);
            return None;
        }

        if let Err(err) = fs::rename(&self.tmp_path, &self.final_path) {
            warn!(error = %err, segment = %self.rel_path, "failed to publish video segment");
            let _ = fs::remove_file(&self.tmp_path);
            return None;
        }

        let segment = VideoSegment {
            path: self.rel_path,
            started_at_ms: self.pacer.started_at_ms,
            ended_at_ms: self.pacer.ended_at_ms(),
            duration_s: (self.pacer.duration_s() * 1000.0).round() / 1000.0,
            fps: self.pacer.fps,
            frame_count: self.pacer.frames_written,
            source_frame_count: self.pacer.source_frames,
            end_reason: end_reason.to_owned(),
        };
        if let Err(err) = append_video_segment(run_dir, &segment) {
            warn!(error = %err, dir = %run_dir.display(), "failed to append video.ndjson");
        }
        info!(
            segment = %segment.path,
            index = self.index,
            duration_s = segment.duration_s,
            frames = segment.frame_count,
            reason = %segment.end_reason,
            "finalized video segment"
        );
        Some(segment)
    }
}

/// Handle to a running background segmented video recorder for a single print run.
pub struct VideoSession {
    stop_tx: watch::Sender<bool>,
    completed_segments: Arc<AtomicU32>,
    join: tokio::task::JoinHandle<Vec<VideoSegment>>,
}

impl VideoSession {
    pub fn start(run_dir: PathBuf, camera: Arc<CameraHub>, config: VideoRecordConfig) -> Self {
        let (stop_tx, stop_rx) = watch::channel(false);
        let completed_segments = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&completed_segments);
        // Subscribe synchronously before spawning so frames published immediately
        // after start() are never missed.
        let rx = camera.subscribe();
        let join = tokio::spawn(async move {
            run_video_loop(run_dir, camera, rx, config, stop_rx, counter).await
        });
        Self {
            stop_tx,
            completed_segments,
            join,
        }
    }

    pub fn completed_segment_count(&self) -> u32 {
        self.completed_segments.load(Ordering::Relaxed)
    }

    /// Signal the recorder to finalize the active MP4 segment and return all
    /// completed segments recorded for this run.
    pub async fn finish(self) -> Vec<VideoSegment> {
        let _ = self.stop_tx.send(true);
        match self.join.await {
            Ok(segments) => segments,
            Err(err) => {
                warn!(error = %err, "video recorder task join error");
                Vec::new()
            }
        }
    }
}

async fn run_video_loop(
    run_dir: PathBuf,
    camera: Arc<CameraHub>,
    mut rx: broadcast::Receiver<FrameData>,
    config: VideoRecordConfig,
    mut stop_rx: watch::Receiver<bool>,
    completed_counter: Arc<AtomicU32>,
) -> Vec<VideoSegment> {
    let fps = config.clamped_fps();
    let stall_timeout = config.clamped_stall_timeout();
    let mut segments = Vec::new();
    let mut next_index = 1u32;
    let mut last_seq = 0u64;
    let mut open: Option<OpenSegment> = None;

    // Seed with an already-hot frame if one arrived within the last second.
    if let Some(frame) = camera.latest_frame().await
        && now_ms().saturating_sub(frame.captured_at_ms) < 1_000
    {
        last_seq = frame.seq;
        match OpenSegment::start(&run_dir, next_index, &frame, fps, stall_timeout).await {
            Ok(seg) => {
                next_index += 1;
                open = Some(seg);
            }
            Err(err) => {
                warn!(error = %err, dir = %run_dir.display(), "failed to start initial video segment");
            }
        }
    }

    loop {
        if *stop_rx.borrow() {
            break;
        }

        let next_frame: Option<FrameData> = if let Some(seg) = open.as_ref() {
            let stall_deadline = seg.last_fresh_instant + stall_timeout;
            tokio::select! {
                _ = stop_rx.changed() => {
                    break;
                }
                _ = tokio::time::sleep_until(stall_deadline) => {
                    if let Some(active) = open.take()
                        && let Some(finished) = active.finish(&run_dir, "camera_stall").await
                    {
                        segments.push(finished);
                        completed_counter.store(segments.len() as u32, Ordering::Relaxed);
                    }
                    continue;
                }
                recv = rx.recv() => {
                    match recv {
                        Ok(frame) => Some(frame),
                        Err(broadcast::error::RecvError::Lagged(_)) => camera.latest_frame().await,
                        Err(broadcast::error::RecvError::Closed) => {
                            if let Some(active) = open.take()
                                && let Some(finished) = active.finish(&run_dir, "camera_closed").await
                            {
                                segments.push(finished);
                                completed_counter.store(segments.len() as u32, Ordering::Relaxed);
                            }
                            return segments;
                        }
                    }
                }
            }
        } else {
            tokio::select! {
                _ = stop_rx.changed() => {
                    break;
                }
                recv = rx.recv() => {
                    match recv {
                        Ok(frame) => Some(frame),
                        Err(broadcast::error::RecvError::Lagged(_)) => camera.latest_frame().await,
                        Err(broadcast::error::RecvError::Closed) => {
                            return segments;
                        }
                    }
                }
            }
        };

        let Some(frame) = next_frame else {
            continue;
        };
        if frame.seq <= last_seq {
            continue;
        }
        last_seq = frame.seq;

        if let Some(active) = open.as_mut() {
            match active.pacer.on_frame(frame.captured_at_ms) {
                PaceAction::SplitOnStall => {
                    let closing = open.take().expect("open segment");
                    if let Some(finished) = closing.finish(&run_dir, "camera_stall").await {
                        segments.push(finished);
                        completed_counter.store(segments.len() as u32, Ordering::Relaxed);
                    }
                    match OpenSegment::start(&run_dir, next_index, &frame, fps, stall_timeout).await
                    {
                        Ok(seg) => {
                            next_index += 1;
                            open = Some(seg);
                        }
                        Err(err) => {
                            warn!(error = %err, "failed to open post-stall video segment");
                            sleep_or_stop(&mut stop_rx, ENCODER_RETRY_BACKOFF).await;
                        }
                    }
                }
                PaceAction::DropSubtick => {
                    active.last_jpeg = frame.bytes;
                    active.last_fresh_instant = Instant::now();
                }
                PaceAction::Write { repeat_prev } => {
                    active.last_fresh_instant = Instant::now();
                    if let Err(err) = active.write_frame(&frame.bytes, repeat_prev).await {
                        warn!(error = %err, "video encoder pipe broken; closing segment");
                        let closing = open.take().expect("open segment");
                        if let Some(finished) = closing.finish(&run_dir, "encoder_error").await {
                            segments.push(finished);
                            completed_counter.store(segments.len() as u32, Ordering::Relaxed);
                        }
                        sleep_or_stop(&mut stop_rx, ENCODER_RETRY_BACKOFF).await;
                    }
                }
            }
        } else {
            match OpenSegment::start(&run_dir, next_index, &frame, fps, stall_timeout).await {
                Ok(seg) => {
                    next_index += 1;
                    open = Some(seg);
                }
                Err(err) => {
                    warn!(error = %err, "failed to start video segment");
                    sleep_or_stop(&mut stop_rx, ENCODER_RETRY_BACKOFF).await;
                }
            }
        }
    }

    if let Some(active) = open.take()
        && let Some(finished) = active.finish(&run_dir, "print_ended").await
    {
        segments.push(finished);
        completed_counter.store(segments.len() as u32, Ordering::Relaxed);
    }

    segments
}

async fn sleep_or_stop(stop_rx: &mut watch::Receiver<bool>, duration: Duration) {
    tokio::select! {
        _ = stop_rx.changed() => {}
        _ = tokio::time::sleep(duration) => {}
    }
}

pub fn load_video_segments(run_dir: &Path) -> Vec<VideoSegment> {
    let path = run_dir.join("video.ndjson");
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<VideoSegment>(line).ok())
        .collect()
}

fn append_video_segment(run_dir: &Path, segment: &VideoSegment) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(run_dir.join("video.ndjson"))?;
    let line = serde_json::to_string(segment).map_err(std::io::Error::other)?;
    writeln!(file, "{line}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::camera::{CameraSource, MOCK_JPEG};

    #[test]
    fn pacer_tracks_wall_clock_without_drift_and_drops_subtick_duplicates() {
        let mut pacer = FramePacer::start(1_000, 5, Duration::from_secs(5));
        assert_eq!(pacer.frames_written, 1);

        // 50ms later is within the same 200ms tick -> drop subtick duplicate.
        assert_eq!(pacer.on_frame(1_050), PaceAction::DropSubtick);
        assert_eq!(pacer.frames_written, 1);

        // 200ms after start -> write 1 frame with 0 repeats.
        assert_eq!(pacer.on_frame(1_200), PaceAction::Write { repeat_prev: 0 });
        assert_eq!(pacer.frames_written, 2);

        // Simulate 4.0 fps jitter (250ms spacing over 4 seconds = 16 frames).
        // Wall clock advances 4000ms -> total output stays locked at ~21 frames (4.2s).
        for i in 1..=16 {
            let ts = 1_200 + i * 250;
            let _ = pacer.on_frame(ts);
        }
        assert_eq!(pacer.frames_written, 22);
        assert!((pacer.duration_s() - 4.4).abs() < 0.01);
    }

    #[test]
    fn pacer_splits_on_stall_and_handles_non_monotonic_timestamps() {
        let mut pacer = FramePacer::start(10_000, 5, Duration::from_secs(4));
        // Backwards timestamp does not panic or inflate frames.
        assert_eq!(pacer.on_frame(9_500), PaceAction::DropSubtick);
        assert_eq!(pacer.frames_written, 1);

        // Short jitter (1.0s < 4s stall timeout) fills 4 ticks + new frame.
        assert_eq!(pacer.on_frame(11_000), PaceAction::Write { repeat_prev: 4 });
        assert_eq!(pacer.frames_written, 6);

        // 4.5s silence >= 4s stall timeout -> split segment cleanly without frozen frames.
        assert_eq!(pacer.on_frame(15_500), PaceAction::SplitOnStall);
        assert_eq!(pacer.frames_written, 6);
    }

    #[tokio::test]
    async fn video_session_splits_segments_across_camera_stall() {
        let tmp = std::env::temp_dir().join(format!(
            "pmttm-video-stall-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&tmp).unwrap();

        let camera = CameraHub::new(CameraSource::Disabled, Duration::from_secs(30));
        let cfg = VideoRecordConfig {
            enabled: true,
            fps: 5,
            stall_timeout: Duration::from_millis(700),
        };
        let session = VideoSession::start(tmp.clone(), Arc::clone(&camera), cfg);

        // Burst 1: 4 frames over ~600ms.
        for _ in 0..4 {
            camera.publish_for_test(Bytes::from_static(MOCK_JPEG)).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        // Simulate a 1.1s camera stall (> 700ms stall_timeout) -> segment 1 closes cleanly.
        tokio::time::sleep(Duration::from_millis(1_100)).await;

        // Burst 2: camera recovers, 4 more frames over ~600ms.
        for _ in 0..4 {
            camera.publish_for_test(Bytes::from_static(MOCK_JPEG)).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        let segments = session.finish().await;
        assert_eq!(segments.len(), 2, "expected 2 segments across camera stall");
        assert_eq!(segments[0].path, "video/segment_001.mp4");
        assert_eq!(segments[0].end_reason, "camera_stall");
        assert!(segments[0].duration_s < 1.5);
        assert_eq!(segments[1].path, "video/segment_002.mp4");
        assert_eq!(segments[1].end_reason, "print_ended");
        assert!(segments[1].started_at_ms - segments[0].ended_at_ms >= 500);

        for seg in &segments {
            let file = tmp.join(&seg.path);
            let meta = fs::metadata(&file).expect("segment mp4 exists");
            assert!(meta.len() > 256, "segment mp4 should be non-empty");
        }

        let persisted = load_video_segments(&tmp);
        assert_eq!(persisted, segments);

        let _ = fs::remove_dir_all(&tmp);
    }
}
