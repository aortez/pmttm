use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use pmttm_core::CameraStatus;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::{Notify, RwLock, broadcast};
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// Minimal valid 1x1 gray JPEG used in `--mock` mode so downstream JPEG/ffmpeg
/// pipelines receive genuine JPEG payloads without extra imaging dependencies.
pub(crate) const MOCK_JPEG: &[u8] = &[
    0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
    0x00, 0x01, 0x00, 0x00, 0xFF, 0xDB, 0x00, 0x43, 0x00, 0x08, 0x06, 0x06, 0x07, 0x06, 0x05, 0x08,
    0x07, 0x07, 0x07, 0x09, 0x09, 0x08, 0x0A, 0x0C, 0x14, 0x0D, 0x0C, 0x0B, 0x0B, 0x0C, 0x19, 0x12,
    0x13, 0x0F, 0x14, 0x1D, 0x1A, 0x1F, 0x1E, 0x1D, 0x1A, 0x1C, 0x1C, 0x20, 0x24, 0x2E, 0x27, 0x20,
    0x22, 0x2C, 0x23, 0x1C, 0x1C, 0x28, 0x37, 0x29, 0x2C, 0x30, 0x31, 0x34, 0x34, 0x34, 0x1F, 0x27,
    0x39, 0x3D, 0x38, 0x32, 0x3C, 0x2E, 0x33, 0x34, 0x32, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01,
    0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xC4, 0x00, 0x14, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0xFF, 0xC4, 0x00, 0x14,
    0x10, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00, 0xBF, 0x00, 0xFF,
    0xD9,
];

#[derive(Clone, Debug)]
pub struct FrameData {
    pub seq: u64,
    pub captured_at_ms: i64,
    pub captured_at: Instant,
    pub bytes: Bytes,
}

#[derive(Clone, Debug)]
pub enum CameraSource {
    Rtsp { url: String, fps: u32 },
    Mock { fps: u32 },
    Disabled,
}

pub struct CameraHub {
    source: CameraSource,
    idle_timeout: Duration,
    latest: RwLock<Option<FrameData>>,
    tx: broadcast::Sender<FrameData>,
    seq: AtomicU64,
    last_demand_ms: AtomicI64,
    pinned_for_recording: AtomicBool,
    streaming: AtomicBool,
    last_error: RwLock<Option<String>>,
    wake: Notify,
}

impl CameraHub {
    pub fn new(source: CameraSource, idle_timeout: Duration) -> Arc<Self> {
        let (tx, _) = broadcast::channel(16);
        let hub = Arc::new(Self {
            source,
            idle_timeout,
            latest: RwLock::new(None),
            tx,
            seq: AtomicU64::new(0),
            last_demand_ms: AtomicI64::new(0),
            pinned_for_recording: AtomicBool::new(false),
            streaming: AtomicBool::new(false),
            last_error: RwLock::new(None),
            wake: Notify::new(),
        });
        if !matches!(hub.source, CameraSource::Disabled) {
            let worker = Arc::clone(&hub);
            tokio::spawn(async move {
                worker.run_worker().await;
            });
        }
        hub
    }

    pub fn set_recording_active(&self, active: bool) {
        self.pinned_for_recording.store(active, Ordering::SeqCst);
        if active {
            self.touch_demand();
        }
    }

    pub fn touch_demand(&self) {
        self.last_demand_ms.store(now_ms(), Ordering::SeqCst);
        self.wake.notify_one();
    }

    pub fn is_configured(&self) -> bool {
        !matches!(self.source, CameraSource::Disabled)
    }

    pub fn configured_fps(&self) -> u32 {
        match self.source {
            CameraSource::Rtsp { fps, .. } | CameraSource::Mock { fps } => fps,
            CameraSource::Disabled => 0,
        }
    }

    pub fn is_streaming(&self) -> bool {
        self.streaming.load(Ordering::SeqCst)
    }

    pub async fn latest_frame(&self) -> Option<FrameData> {
        self.latest.read().await.clone()
    }

    pub async fn status(&self) -> CameraStatus {
        let latest = self.latest.read().await;
        let last_error = self.last_error.read().await.clone();
        CameraStatus {
            configured: !matches!(self.source, CameraSource::Disabled),
            streaming: self.is_streaming(),
            last_frame_at_ms: latest.as_ref().map(|f| f.captured_at_ms),
            last_frame_bytes: latest.as_ref().map(|f| f.bytes.len()),
            last_error,
        }
    }

    pub async fn snapshot(&self, max_wait: Duration) -> Result<FrameData, String> {
        if matches!(self.source, CameraSource::Disabled) {
            return Err("camera is disabled".into());
        }
        self.touch_demand();

        // Serve hot cached frame immediately when fresher than 3 seconds.
        if let Some(frame) = self.latest.read().await.clone()
            && now_ms().saturating_sub(frame.captured_at_ms) < 3_000
        {
            return Ok(frame);
        }

        let mut rx = self.tx.subscribe();
        // Re-check after subscribing to avoid a missed wakeup race.
        if let Some(frame) = self.latest.read().await.clone()
            && now_ms().saturating_sub(frame.captured_at_ms) < 3_000
        {
            return Ok(frame);
        }

        match tokio::time::timeout(max_wait, rx.recv()).await {
            Ok(Ok(frame)) => Ok(frame),
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => self
                .latest
                .read()
                .await
                .clone()
                .ok_or_else(|| "camera frame unavailable".into()),
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                Err("camera worker channel closed".into())
            }
            Err(_) => {
                let err = self.last_error.read().await.clone();
                Err(err.unwrap_or_else(|| "timed out waiting for camera frame".into()))
            }
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<FrameData> {
        self.touch_demand();
        self.tx.subscribe()
    }

    fn has_demand(&self) -> bool {
        if self.pinned_for_recording.load(Ordering::SeqCst) {
            return true;
        }
        let last = self.last_demand_ms.load(Ordering::SeqCst);
        if last == 0 {
            return false;
        }
        let elapsed_ms = now_ms().saturating_sub(last);
        elapsed_ms < self.idle_timeout.as_millis() as i64
    }

    async fn publish(&self, bytes: Bytes) {
        self.publish_at(now_ms(), Instant::now(), bytes).await;
    }

    async fn publish_at(&self, captured_at_ms: i64, captured_at: Instant, bytes: Bytes) {
        let frame = FrameData {
            seq: self.seq.fetch_add(1, Ordering::SeqCst) + 1,
            captured_at_ms,
            captured_at,
            bytes,
        };
        *self.latest.write().await = Some(frame.clone());
        *self.last_error.write().await = None;
        let _ = self.tx.send(frame);
    }

    #[cfg(test)]
    pub(crate) async fn publish_for_test(&self, bytes: Bytes) {
        self.publish(bytes).await;
    }

    #[cfg(test)]
    pub(crate) async fn publish_at_for_test(
        &self,
        captured_at_ms: i64,
        captured_at: Instant,
        bytes: Bytes,
    ) {
        self.publish_at(captured_at_ms, captured_at, bytes).await;
    }

    async fn run_worker(self: Arc<Self>) {
        loop {
            if !self.has_demand() {
                self.streaming.store(false, Ordering::SeqCst);
                self.wake.notified().await;
                continue;
            }

            match &self.source {
                CameraSource::Disabled => return,
                CameraSource::Mock { fps } => {
                    self.streaming.store(true, Ordering::SeqCst);
                    let interval = Duration::from_millis((1000 / (*fps).max(1)) as u64);
                    while self.has_demand() {
                        self.publish(Bytes::from_static(MOCK_JPEG)).await;
                        tokio::time::sleep(interval).await;
                    }
                    self.streaming.store(false, Ordering::SeqCst);
                }
                CameraSource::Rtsp { url, fps } => {
                    if let Err(err) = self.stream_rtsp_until_idle(url, *fps).await {
                        warn!(error = %err, "RTSP camera stream interrupted");
                        *self.last_error.write().await = Some(err);
                        self.streaming.store(false, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }
            }
        }
    }

    async fn stream_rtsp_until_idle(&self, url: &str, fps: u32) -> Result<(), String> {
        let fps = fps.clamp(1, 15);
        info!(url = %url, fps, "starting RTSP frame pump");
        let mut child = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-rtsp_transport",
                "tcp",
                "-analyzeduration",
                "1000000",
                "-probesize",
                "500000",
                "-i",
                url,
                "-vf",
                &format!("fps={fps}"),
                "-q:v",
                "4",
                "-f",
                "image2pipe",
                "-vcodec",
                "mjpeg",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("failed to spawn ffmpeg: {e}"))?;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| "ffmpeg stdout unavailable".to_owned())?;
        let mut stderr = child.stderr.take();

        self.streaming.store(true, Ordering::SeqCst);
        let mut parser = JpegStreamParser::default();
        let mut chunk = [0u8; 16 * 1024];

        loop {
            if !self.has_demand() {
                debug!("camera idle timeout reached; stopping RTSP pump");
                let _ = child.kill().await;
                let _ = child.wait().await;
                self.streaming.store(false, Ordering::SeqCst);
                return Ok(());
            }

            let read_res =
                tokio::time::timeout(Duration::from_secs(5), stdout.read(&mut chunk)).await;
            match read_res {
                Ok(Ok(0)) => {
                    let mut err_buf = String::new();
                    if let Some(mut se) = stderr.take() {
                        let _ = se.read_to_string(&mut err_buf).await;
                    }
                    let status = child.wait().await.ok();
                    let detail = err_buf.trim();
                    return Err(if detail.is_empty() {
                        format!("ffmpeg exited ({status:?})")
                    } else {
                        format!("ffmpeg exited: {detail}")
                    });
                }
                Ok(Ok(n)) => {
                    for jpeg in parser.push(&chunk[..n]) {
                        self.publish(Bytes::from(jpeg)).await;
                    }
                }
                Ok(Err(e)) => {
                    let _ = child.kill().await;
                    return Err(format!("read from ffmpeg stdout failed: {e}"));
                }
                Err(_) => {
                    // Timeout just lets us re-check idle demand; fail if stream stalled >15s.
                    if let Some(last) = self.latest.read().await.as_ref()
                        && now_ms().saturating_sub(last.captured_at_ms) > 15_000
                    {
                        let _ = child.kill().await;
                        return Err("RTSP stream stalled for >15s".into());
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct JpegStreamParser {
    buf: Vec<u8>,
}

impl JpegStreamParser {
    fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();
        loop {
            let Some(start) = find_marker(&self.buf, 0xFF, 0xD8) else {
                // Keep last byte in case 0xFF straddles chunks.
                if self.buf.len() > 1 {
                    let keep = self.buf[self.buf.len() - 1];
                    self.buf.clear();
                    self.buf.push(keep);
                }
                break;
            };
            if start > 0 {
                self.buf.drain(..start);
            }
            let Some(rel_end) = find_marker(&self.buf[2..], 0xFF, 0xD9) else {
                // Bound memory if stream is corrupt.
                if self.buf.len() > 4 * 1024 * 1024 {
                    self.buf.clear();
                }
                break;
            };
            let end = 2 + rel_end + 2;
            let frame = self.buf.drain(..end).collect();
            frames.push(frame);
        }
        frames
    }
}

fn find_marker(haystack: &[u8], b0: u8, b1: u8) -> Option<usize> {
    haystack.windows(2).position(|w| w[0] == b0 && w[1] == b1)
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::{JpegStreamParser, MOCK_JPEG};

    #[test]
    fn parser_extracts_split_jpeg_frames() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0x00, 0x11]);
        raw.extend_from_slice(MOCK_JPEG);
        raw.extend_from_slice(MOCK_JPEG);

        let mut parser = JpegStreamParser::default();
        let mut out = Vec::new();
        for chunk in raw.chunks(17) {
            out.extend(parser.push(chunk));
        }
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], MOCK_JPEG);
        assert_eq!(out[1], MOCK_JPEG);
    }
}
