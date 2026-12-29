//! Stall-resilient segmented normal-speed video recording for print runs.
//!
//! Subscribes directly to [`CameraHub`]'s in-process JPEG broadcast stream so
//! recording never opens a second RTSP connection to the camera. Frames are
//! paced against monotonic capture timestamps into constant-FPS MP4 segments
//! using `ffmpeg`, while retaining wall-clock timestamps for review alignment.
//! Any camera outage longer than `stall_timeout` closes the current segment
//! cleanly at the last fresh frame (avoiding frozen-frame inflation) and opens
//! a fresh segment as soon as frames resume.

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
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::camera::{CameraHub, FrameData};

const DEFAULT_VIDEO_FPS: u32 = 5;
const DEFAULT_STALL_TIMEOUT_SECS: u64 = 5;
const MIN_SEGMENT_FRAMES: u64 = 2;
const STDIN_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const FFMPEG_FINALIZE_TIMEOUT: Duration = Duration::from_secs(20);
const ENCODER_RETRY_BACKOFF: Duration = Duration::from_secs(2);
const MAX_STDERR_TAIL_BYTES: usize = 4 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoRecordConfig {
    pub enabled: bool,
    pub fps: u32,
    pub stall_timeout: Duration,
    /// Optional encoder command override used in tests to exercise backpressure
    /// and stderr flooding without depending on external ffmpeg behavior.
    #[doc(hidden)]
    pub encoder_program: Option<PathBuf>,
}

impl Default for VideoRecordConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            fps: DEFAULT_VIDEO_FPS,
            stall_timeout: Duration::from_secs(DEFAULT_STALL_TIMEOUT_SECS),
            encoder_program: None,
        }
    }
}

impl VideoRecordConfig {
    pub fn clamped_fps(&self) -> u32 {
        self.fps.clamp(1, 15)
    }

    /// Compute the effective stall threshold, ensuring a safe margin above the
    /// configured camera cadence so low-FPS cameras (e.g. 1 fps) do not split
    /// on every normal frame interval.
    pub fn effective_stall_timeout(&self, camera_fps: u32) -> Duration {
        let base = self
            .stall_timeout
            .clamp(Duration::from_millis(500), Duration::from_secs(60));
        if camera_fps == 0 {
            return base;
        }
        let min_for_camera = Duration::from_millis((2_000 / u64::from(camera_fps.max(1))) + 500);
        base.max(min_for_camera).min(Duration::from_secs(60))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PaceAction {
    /// Camera stalled past `stall_timeout` since the previous fresh frame;
    /// close the current segment before starting a new one with this frame.
    SplitOnStall,
    /// Frame arrived faster than the target output cadence; keep latest bytes
    /// without advancing the video timeline so playback stays locked to elapsed time.
    DropSubtick,
    /// Write `repeat_prev` copies of the previous frame (filling brief jitter)
    /// followed by the newly arrived frame.
    Write { repeat_prev: u64 },
}

/// Pure monotonic frame pacer for a single constant-FPS video segment.
///
/// Uses monotonic timestamps for elapsed pacing so NTP wall-clock jumps never
/// drop footage or corrupt duration, while recording the initial wall-clock
/// timestamp for offline review alignment.
#[derive(Debug)]
struct FramePacer {
    fps: u32,
    stall_timeout_ms: u64,
    started_at_ms: i64,
    started_mono_ms: u64,
    last_fresh_mono_ms: u64,
    frames_written: u64,
    source_frames: u64,
}

impl FramePacer {
    fn start(first_wall_ms: i64, first_mono_ms: u64, fps: u32, stall_timeout: Duration) -> Self {
        Self {
            fps: fps.clamp(1, 15),
            stall_timeout_ms: stall_timeout.as_millis().clamp(500, 60_000) as u64,
            started_at_ms: first_wall_ms,
            started_mono_ms: first_mono_ms,
            last_fresh_mono_ms: first_mono_ms,
            frames_written: 1,
            source_frames: 1,
        }
    }

    fn on_frame(&mut self, frame_mono_ms: u64) -> PaceAction {
        if frame_mono_ms.saturating_sub(self.last_fresh_mono_ms) >= self.stall_timeout_ms {
            return PaceAction::SplitOnStall;
        }
        let mono_ms = frame_mono_ms.max(self.last_fresh_mono_ms);
        self.last_fresh_mono_ms = mono_ms;
        // Count every distinct accepted camera frame belonging to this segment,
        // including sub-tick arrivals before cadence filtering.
        self.source_frames += 1;

        let elapsed_ms = mono_ms.saturating_sub(self.started_mono_ms) as u128;
        let desired_total = ((elapsed_ms * u128::from(self.fps)) / 1000) as u64 + 1;
        if desired_total <= self.frames_written {
            return PaceAction::DropSubtick;
        }

        let max_fill = ((self.stall_timeout_ms * u64::from(self.fps)) / 1000).max(1);
        let repeat_prev = (desired_total - self.frames_written)
            .saturating_sub(1)
            .min(max_fill);
        self.frames_written += repeat_prev + 1;
        PaceAction::Write { repeat_prev }
    }

    fn duration_s(&self) -> f64 {
        self.frames_written as f64 / f64::from(self.fps)
    }

    fn ended_at_ms(&self) -> i64 {
        self.started_at_ms + ((self.frames_written * 1000) / u64::from(self.fps)) as i64
    }
}

enum WriteOutcome {
    Ok,
    Stopped,
    Failed(String),
}

struct OpenSegment {
    index: u32,
    rel_path: String,
    tmp_path: PathBuf,
    final_path: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
    stderr_task: Option<JoinHandle<String>>,
    origin: Instant,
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
        encoder_program: Option<&Path>,
        stop_rx: &mut watch::Receiver<Option<i64>>,
    ) -> Result<Self, WriteOutcome> {
        let video_dir = run_dir.join("video");
        fs::create_dir_all(&video_dir).map_err(|e| {
            WriteOutcome::Failed(format!("failed to create {}: {e}", video_dir.display()))
        })?;

        let rel_path = format!("video/segment_{index:03}.mp4");
        let final_path = run_dir.join(&rel_path);
        let tmp_path = video_dir.join(format!(".segment_{index:03}.tmp.mp4"));
        let _ = fs::remove_file(&tmp_path);

        let mut cmd = match encoder_program {
            Some(prog) => Command::new(prog),
            None => Command::new("ffmpeg"),
        };
        cmd.args([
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
        .kill_on_drop(true);
        // Isolate encoder from terminal SIGINT / parent process-group SIGTERM so
        // pmttmd can close stdin cleanly and flush a valid MP4 on shutdown.
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd.spawn().map_err(|e| {
            WriteOutcome::Failed(format!("failed to spawn ffmpeg for video segment: {e}"))
        })?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| WriteOutcome::Failed("ffmpeg stdin unavailable".to_owned()))?;
        let stderr_task = child.stderr.take().map(spawn_stderr_drainer);

        match write_all_bounded(&mut stdin, &first_frame.bytes, stop_rx).await {
            WriteOutcome::Ok => {}
            other => {
                drop(stdin);
                let _ = child.kill().await;
                let _ = child.wait().await;
                if let Some(task) = stderr_task {
                    task.abort();
                }
                let _ = fs::remove_file(&tmp_path);
                return Err(other);
            }
        }

        let origin = first_frame.captured_at;
        Ok(Self {
            index,
            rel_path,
            tmp_path,
            final_path,
            child,
            stdin: Some(stdin),
            stderr_task,
            origin,
            pacer: FramePacer::start(first_frame.captured_at_ms, 0, fps, stall_timeout),
            last_jpeg: first_frame.bytes.clone(),
            last_fresh_instant: Instant::now(),
        })
    }

    fn mono_ms(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.origin).as_millis() as u64
    }

    async fn write_frame(
        &mut self,
        bytes: &Bytes,
        repeat_prev: u64,
        stop_rx: &mut watch::Receiver<Option<i64>>,
    ) -> WriteOutcome {
        let Some(stdin) = self.stdin.as_mut() else {
            return WriteOutcome::Failed("ffmpeg stdin already closed".into());
        };
        for _ in 0..repeat_prev {
            match write_all_bounded(stdin, &self.last_jpeg, stop_rx).await {
                WriteOutcome::Ok => {}
                other => return other,
            }
        }
        match write_all_bounded(stdin, bytes, stop_rx).await {
            WriteOutcome::Ok => {
                self.last_jpeg = bytes.clone();
                WriteOutcome::Ok
            }
            other => other,
        }
    }

    async fn abort_and_cleanup(mut self, reason: &str) {
        drop(self.stdin.take());
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        let stderr_tail = match self.stderr_task.take() {
            Some(task) => {
                let abort_handle = task.abort_handle();
                match tokio::time::timeout(Duration::from_millis(200), task).await {
                    Ok(Ok(tail)) => tail,
                    _ => {
                        abort_handle.abort();
                        String::new()
                    }
                }
            }
            None => String::new(),
        };
        let _ = fs::remove_file(&self.tmp_path);
        warn!(
            segment = %self.rel_path,
            reason,
            stderr = %stderr_tail.trim(),
            "aborted unresponsive video encoder and removed partial segment"
        );
    }

    async fn finish(mut self, run_dir: &Path, end_reason: &str) -> Option<VideoSegment> {
        if let Some(mut stdin) = self.stdin.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), stdin.shutdown()).await;
            drop(stdin);
        }

        let wait_res = tokio::time::timeout(FFMPEG_FINALIZE_TIMEOUT, self.child.wait()).await;
        let status = match wait_res {
            Ok(Ok(status)) => Some(status),
            Ok(Err(err)) => {
                warn!(error = %err, segment = %self.rel_path, "waiting on ffmpeg failed");
                let _ = self.child.kill().await;
                let _ = self.child.wait().await;
                None
            }
            Err(_) => {
                warn!(segment = %self.rel_path, "ffmpeg finalize timed out; killing encoder");
                let _ = self.child.kill().await;
                let _ = self.child.wait().await;
                None
            }
        };

        let stderr_tail = match self.stderr_task.take() {
            Some(task) => {
                let abort_handle = task.abort_handle();
                match tokio::time::timeout(Duration::from_secs(2), task).await {
                    Ok(Ok(tail)) => tail,
                    _ => {
                        abort_handle.abort();
                        String::new()
                    }
                }
            }
            None => String::new(),
        };

        let ok = status.is_some_and(|s| s.success());
        if !ok {
            warn!(
                segment = %self.rel_path,
                status = ?status,
                stderr = %stderr_tail.trim(),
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
            warn!(
                error = %err,
                dir = %run_dir.display(),
                segment = %segment.path,
                "failed to append video.ndjson; removing unindexed segment"
            );
            let _ = fs::remove_file(&self.final_path);
            return None;
        }
        info!(
            segment = %segment.path,
            index = self.index,
            duration_s = segment.duration_s,
            frames = segment.frame_count,
            source_frames = segment.source_frame_count,
            reason = %segment.end_reason,
            "finalized video segment"
        );
        Some(segment)
    }
}

fn spawn_stderr_drainer(mut stderr: tokio::process::ChildStderr) -> JoinHandle<String> {
    tokio::spawn(async move {
        let mut tail: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stderr.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let slice = &chunk[..n];
                    if slice.len() >= MAX_STDERR_TAIL_BYTES {
                        tail.clear();
                        tail.extend_from_slice(&slice[slice.len() - MAX_STDERR_TAIL_BYTES..]);
                    } else {
                        let overflow =
                            (tail.len() + slice.len()).saturating_sub(MAX_STDERR_TAIL_BYTES);
                        if overflow > 0 {
                            tail.drain(..overflow);
                        }
                        tail.extend_from_slice(slice);
                    }
                }
            }
        }
        String::from_utf8_lossy(&tail).into_owned()
    })
}

async fn write_all_bounded(
    stdin: &mut ChildStdin,
    bytes: &[u8],
    stop_rx: &mut watch::Receiver<Option<i64>>,
) -> WriteOutcome {
    if stop_rx.borrow().is_some() {
        return WriteOutcome::Stopped;
    }
    tokio::select! {
        _ = stop_rx.changed() => WriteOutcome::Stopped,
        res = tokio::time::timeout(STDIN_WRITE_TIMEOUT, stdin.write_all(bytes)) => match res {
            Ok(Ok(())) => WriteOutcome::Ok,
            Ok(Err(err)) => WriteOutcome::Failed(format!("ffmpeg write failed: {err}")),
            Err(_) => WriteOutcome::Failed("ffmpeg stdin write timed out".into()),
        },
    }
}

/// Handle to a running background segmented video recorder for a single print run.
pub struct VideoSession {
    stop_tx: watch::Sender<Option<i64>>,
    completed_segments: Arc<AtomicU32>,
    join: JoinHandle<Vec<VideoSegment>>,
}

impl VideoSession {
    pub fn start(
        run_dir: PathBuf,
        camera: Arc<CameraHub>,
        config: VideoRecordConfig,
        min_capture_ms: i64,
    ) -> Self {
        let (stop_tx, stop_rx) = watch::channel(None);
        let completed_segments = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&completed_segments);
        // Subscribe synchronously before spawning so frames published immediately
        // after start() are never missed.
        let rx = camera.subscribe();
        let join = tokio::spawn(async move {
            run_video_loop(
                run_dir,
                camera,
                rx,
                config,
                min_capture_ms,
                stop_rx,
                counter,
            )
            .await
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

    /// Synchronously signal this session to stop accepting frames captured after
    /// `cutoff_ms` and begin finalizing the active MP4 segment.
    pub fn request_stop(&self, cutoff_ms: i64) {
        let _ = self.stop_tx.send(Some(cutoff_ms));
    }

    /// Signal the recorder to finalize the active MP4 segment and return all
    /// completed segments recorded for this run.
    pub async fn finish(self, cutoff_ms: i64) -> Vec<VideoSegment> {
        if self.stop_tx.borrow().is_none() {
            let _ = self.stop_tx.send(Some(cutoff_ms));
        }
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
    min_capture_ms: i64,
    mut stop_rx: watch::Receiver<Option<i64>>,
    completed_counter: Arc<AtomicU32>,
) -> Vec<VideoSegment> {
    let fps = config.clamped_fps();
    let stall_timeout = config.effective_stall_timeout(camera.configured_fps());
    let encoder_program = config.encoder_program.as_deref();
    let mut segments = Vec::new();
    let mut next_index = 1u32;
    let mut last_seq = 0u64;
    let mut open: Option<OpenSegment> = None;

    // Only seed from a cached frame if it was captured at or after this run's
    // start boundary so footage from an earlier job never bleeds into this run.
    if stop_rx.borrow().is_none()
        && let Some(frame) = camera.latest_frame().await
        && frame.captured_at_ms >= min_capture_ms
    {
        last_seq = frame.seq;
        match OpenSegment::start(
            &run_dir,
            next_index,
            &frame,
            fps,
            stall_timeout,
            encoder_program,
            &mut stop_rx,
        )
        .await
        {
            Ok(seg) => {
                next_index += 1;
                open = Some(seg);
            }
            Err(WriteOutcome::Stopped) => return segments,
            Err(WriteOutcome::Failed(err)) => {
                warn!(error = %err, dir = %run_dir.display(), "failed to start initial video segment");
            }
            Err(WriteOutcome::Ok) => {}
        }
    }

    loop {
        if stop_rx.borrow().is_some() {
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
        if frame.seq <= last_seq || frame.captured_at_ms < min_capture_ms {
            continue;
        }
        if let Some(cutoff_ms) = *stop_rx.borrow()
            && frame.captured_at_ms > cutoff_ms
        {
            break;
        }
        last_seq = frame.seq;

        if let Some(active) = open.as_mut() {
            let mono_ms = active.mono_ms(frame.captured_at);
            match active.pacer.on_frame(mono_ms) {
                PaceAction::SplitOnStall => {
                    let closing = open.take().expect("open segment");
                    if let Some(finished) = closing.finish(&run_dir, "camera_stall").await {
                        segments.push(finished);
                        completed_counter.store(segments.len() as u32, Ordering::Relaxed);
                    }
                    if stop_rx.borrow().is_some() {
                        break;
                    }
                    match OpenSegment::start(
                        &run_dir,
                        next_index,
                        &frame,
                        fps,
                        stall_timeout,
                        encoder_program,
                        &mut stop_rx,
                    )
                    .await
                    {
                        Ok(seg) => {
                            next_index += 1;
                            open = Some(seg);
                        }
                        Err(WriteOutcome::Stopped) => break,
                        Err(WriteOutcome::Failed(err)) => {
                            warn!(error = %err, "failed to open post-stall video segment");
                            sleep_or_stop(&mut stop_rx, ENCODER_RETRY_BACKOFF).await;
                        }
                        Err(WriteOutcome::Ok) => {}
                    }
                }
                PaceAction::DropSubtick => {
                    active.last_jpeg = frame.bytes;
                    active.last_fresh_instant = Instant::now();
                }
                PaceAction::Write { repeat_prev } => {
                    active.last_fresh_instant = Instant::now();
                    match active
                        .write_frame(&frame.bytes, repeat_prev, &mut stop_rx)
                        .await
                    {
                        WriteOutcome::Ok => {}
                        WriteOutcome::Stopped => {
                            // Stop arrived while blocked in stdin write: encoder may be
                            // backpressured, so kill/abort rather than hanging on EOF flush.
                            let closing = open.take().expect("open segment");
                            closing
                                .abort_and_cleanup("stopped during blocked stdin write")
                                .await;
                            break;
                        }
                        WriteOutcome::Failed(err) => {
                            warn!(error = %err, "video encoder pipe failed; aborting segment");
                            let closing = open.take().expect("open segment");
                            closing.abort_and_cleanup(&err).await;
                            sleep_or_stop(&mut stop_rx, ENCODER_RETRY_BACKOFF).await;
                        }
                    }
                }
            }
        } else {
            match OpenSegment::start(
                &run_dir,
                next_index,
                &frame,
                fps,
                stall_timeout,
                encoder_program,
                &mut stop_rx,
            )
            .await
            {
                Ok(seg) => {
                    next_index += 1;
                    open = Some(seg);
                }
                Err(WriteOutcome::Stopped) => break,
                Err(WriteOutcome::Failed(err)) => {
                    warn!(error = %err, "failed to start video segment");
                    sleep_or_stop(&mut stop_rx, ENCODER_RETRY_BACKOFF).await;
                }
                Err(WriteOutcome::Ok) => {}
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

async fn sleep_or_stop(stop_rx: &mut watch::Receiver<Option<i64>>, duration: Duration) {
    if stop_rx.borrow().is_some() {
        return;
    }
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
    use crate::camera::{CameraSource, MOCK_JPEG, now_ms};

    #[test]
    fn pacer_tracks_monotonic_elapsed_time_and_counts_all_source_frames() {
        let mut pacer = FramePacer::start(1_000, 0, 5, Duration::from_secs(5));
        assert_eq!(pacer.frames_written, 1);
        assert_eq!(pacer.source_frames, 1);

        // 50ms later is within the same 200ms tick -> drop subtick duplicate,
        // but still count the distinct camera frame received.
        assert_eq!(pacer.on_frame(50), PaceAction::DropSubtick);
        assert_eq!(pacer.frames_written, 1);
        assert_eq!(pacer.source_frames, 2);

        // 200ms after start -> write 1 frame with 0 repeats.
        assert_eq!(pacer.on_frame(200), PaceAction::Write { repeat_prev: 0 });
        assert_eq!(pacer.frames_written, 2);
        assert_eq!(pacer.source_frames, 3);

        // Simulate 4.0 fps jitter (250ms spacing over 4 seconds = 16 frames).
        for i in 1..=16 {
            let _ = pacer.on_frame(200 + i * 250);
        }
        assert_eq!(pacer.frames_written, 22);
        assert_eq!(pacer.source_frames, 19);
        assert!((pacer.duration_s() - 4.4).abs() < 0.01);
    }

    #[test]
    fn pacer_splits_on_stall_and_effective_timeout_respects_low_camera_fps() {
        let mut pacer = FramePacer::start(10_000, 100, 5, Duration::from_secs(4));
        assert_eq!(pacer.on_frame(1_100), PaceAction::Write { repeat_prev: 4 });
        assert_eq!(pacer.frames_written, 6);
        assert_eq!(pacer.on_frame(5_600), PaceAction::SplitOnStall);
        assert_eq!(pacer.frames_written, 6);

        let cfg = VideoRecordConfig {
            enabled: true,
            fps: 1,
            stall_timeout: Duration::from_secs(1),
            encoder_program: None,
        };
        assert!(cfg.effective_stall_timeout(1) >= Duration::from_millis(2_500));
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
            encoder_program: None,
        };
        let start_ms = now_ms();
        let session = VideoSession::start(tmp.clone(), Arc::clone(&camera), cfg, start_ms);

        for _ in 0..4 {
            camera.publish_for_test(Bytes::from_static(MOCK_JPEG)).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        tokio::time::sleep(Duration::from_millis(1_100)).await;

        for _ in 0..4 {
            camera.publish_for_test(Bytes::from_static(MOCK_JPEG)).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        let segments = session.finish(now_ms()).await;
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

    #[tokio::test]
    async fn backward_wall_clock_jump_does_not_drop_frames() {
        let tmp = std::env::temp_dir().join(format!(
            "pmttm-video-clock-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&tmp).unwrap();

        let camera = CameraHub::new(CameraSource::Disabled, Duration::from_secs(30));
        let cfg = VideoRecordConfig {
            enabled: true,
            fps: 5,
            stall_timeout: Duration::from_secs(3),
            encoder_program: None,
        };
        let t0_mono = Instant::now();
        let start_wall = 1_700_000_000_000i64;
        let session =
            VideoSession::start(tmp.clone(), Arc::clone(&camera), cfg, start_wall - 20_000);

        // First frame at wall=T, subsequent frames jump wall-clock backwards by 10s
        // while monotonic clock advances cleanly at 200ms steps.
        camera
            .publish_at_for_test(start_wall, t0_mono, Bytes::from_static(MOCK_JPEG))
            .await;
        for i in 1..=5u64 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            camera
                .publish_at_for_test(
                    start_wall - 10_000 + (i as i64) * 200,
                    t0_mono + Duration::from_millis(i * 200),
                    Bytes::from_static(MOCK_JPEG),
                )
                .await;
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
        let segments = session.finish(start_wall + 60_000).await;
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].frame_count, 6);
        assert_eq!(segments[0].source_frame_count, 6);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn noisy_and_stalled_encoder_never_deadlocks_shutdown() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = std::env::temp_dir().join(format!(
            "pmttm-video-backpressure-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&tmp).unwrap();

        // 1. Encoder that floods >128 KiB to stderr while consuming stdin and writing an output file.
        let noisy_script = tmp.join("noisy-ffmpeg.sh");
        fs::write(
            &noisy_script,
            "#!/bin/sh\n\
             out=''\n\
             for a in \"$@\"; do out=\"$a\"; done\n\
             python3 -c 'import sys; sys.stderr.write(\"W\" * 140000); sys.stderr.flush()' 2>&2\n\
             cat > /dev/null\n\
             printf 'fake-mp4-data-after-noisy-stderr' > \"$out\"\n",
        )
        .unwrap();
        fs::set_permissions(&noisy_script, fs::Permissions::from_mode(0o755)).unwrap();

        let camera = CameraHub::new(CameraSource::Disabled, Duration::from_secs(30));
        let cfg = VideoRecordConfig {
            enabled: true,
            fps: 5,
            stall_timeout: Duration::from_secs(3),
            encoder_program: Some(noisy_script),
        };
        let run1 = tmp.join("run1");
        fs::create_dir_all(&run1).unwrap();
        let session = VideoSession::start(run1.clone(), Arc::clone(&camera), cfg, now_ms());
        for _ in 0..4 {
            camera.publish_for_test(Bytes::from_static(MOCK_JPEG)).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let segs = tokio::time::timeout(Duration::from_secs(5), session.finish(now_ms()))
            .await
            .expect("noisy stderr encoder must not deadlock");
        assert_eq!(segs.len(), 1);

        // 2. Encoder that never reads stdin (causes pipe backpressure) — stop signal cancels quickly.
        let hung_script = tmp.join("hung-ffmpeg.sh");
        fs::write(&hung_script, "#!/bin/sh\nexec sleep 60\n").unwrap();
        fs::set_permissions(&hung_script, fs::Permissions::from_mode(0o755)).unwrap();

        let run2 = tmp.join("run2");
        fs::create_dir_all(&run2).unwrap();
        let cfg_hung = VideoRecordConfig {
            enabled: true,
            fps: 5,
            stall_timeout: Duration::from_secs(3),
            encoder_program: Some(hung_script),
        };
        let session2 = VideoSession::start(run2.clone(), Arc::clone(&camera), cfg_hung, now_ms());
        // Push enough bytes to fill the OS stdin pipe buffer (~64 KiB).
        let big_payload = Bytes::from(vec![0xABu8; 256 * 1024]);
        for _ in 0..4 {
            camera.publish_for_test(big_payload.clone()).await;
            tokio::time::sleep(Duration::from_millis(220)).await;
        }
        let segs2 = tokio::time::timeout(Duration::from_secs(4), session2.finish(now_ms()))
            .await
            .expect("stalled encoder must cancel promptly on shutdown");
        assert!(segs2.is_empty());
        // No orphaned temporary file left behind.
        if let Ok(entries) = fs::read_dir(run2.join("video")) {
            assert_eq!(entries.count(), 0);
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_video_index_does_not_publish_unindexed_segment() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = std::env::temp_dir().join(format!(
            "pmttm-video-indexfail-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let index_path = tmp.join("video.ndjson");
        fs::write(&index_path, "").unwrap();
        fs::set_permissions(&index_path, fs::Permissions::from_mode(0o444)).unwrap();

        let camera = CameraHub::new(CameraSource::Disabled, Duration::from_secs(30));
        let cfg = VideoRecordConfig {
            enabled: true,
            fps: 5,
            stall_timeout: Duration::from_secs(3),
            encoder_program: None,
        };
        let session = VideoSession::start(tmp.clone(), Arc::clone(&camera), cfg, now_ms());
        for _ in 0..4 {
            camera.publish_for_test(Bytes::from_static(MOCK_JPEG)).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let segs = session.finish(now_ms()).await;
        assert!(
            segs.is_empty(),
            "index write failure must not report ready segment"
        );
        assert!(!tmp.join("video/segment_001.mp4").exists());

        let _ = fs::set_permissions(&index_path, fs::Permissions::from_mode(0o644));
        let _ = fs::remove_dir_all(&tmp);
    }
}
