//! Automated print-health and failure watcher for `pmttmd`.
//!
//! Combines two complementary layers:
//! 1. **Always-on deterministic telemetry & camera health checks** (zero GPU):
//!    catches hotend fan failures (hardware-wide whenever actual nozzle temp
//!    exceeds 60 °C), and during real print jobs catches `ATTENTION` dialogs,
//!    hot paused/attention stalls, nozzle/bed temperature tracking drift, fresh
//!    Buddy UDP filament runout/tail warnings, camera feed stalls, and frozen
//!    print progress. Utility jobs (such as `pmttm_inspect_bed.gcode`) and
//!    jobless `ATTENTION` states are excluded from print-only alerts.
//! 2. **Optional periodic multimodal VLM anomaly checks** (`--vision-check-url`):
//!    compares the live Buddy3D snapshot against the previous check frame from
//!    the same run to spot spaghetti, bed detachment, layer shifts, blobs, or
//!    air-printing (rising Z without visible part growth).
//!
//! By default (`auto_pause_on_critical = false`), critical anomalies raise
//! alerts and propose pausing without mutating the printer. Auto-pause is
//! strictly opt-in and only pauses (never stops/cancels) after sustained
//! confirmation on a reachable, fresh, eligible active print.

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use pmttm_core::{
    AlertSeverity, CameraStatus, HealthAlert, HealthWatcherStatus, VisionCheckSummary,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::info;

use crate::backend::PrinterPoll;
use crate::camera::{CameraHub, now_ms};
use crate::metrics::FilamentTelemetryFreshness;

const DEFAULT_PAUSED_HOT_TIMEOUT: Duration = Duration::from_secs(600);
const DEFAULT_FAN_STALL_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_NOZZLE_DRIFT_TIMEOUT: Duration = Duration::from_secs(35);
const DEFAULT_BED_DRIFT_TIMEOUT: Duration = Duration::from_secs(75);
const DEFAULT_CAMERA_STALL_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_PROGRESS_STALL_TIMEOUT: Duration = Duration::from_secs(900);
const DEFAULT_FILAMENT_EMPTY_TIMEOUT: Duration = Duration::from_secs(6);
const DEFAULT_FILAMENT_TAIL_TIMEOUT: Duration = Duration::from_secs(10);
const METRICS_FRESHNESS_WINDOW: Duration = Duration::from_secs(30);
const VISION_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const AUTO_PAUSE_RETRY_BACKOFF: Duration = Duration::from_secs(10);
const MAX_AUTO_PAUSE_ATTEMPTS: u32 = 5;

const HOT_NOZZLE_FLOOR_C: f64 = 150.0;
const HOTEND_FAN_TEMP_C: f64 = 60.0;
const NOZZLE_DRIFT_THRESHOLD_C: f64 = 15.0;
const BED_DRIFT_THRESHOLD_C: f64 = 12.0;

#[derive(Clone, Debug)]
pub struct VisionCheckConfig {
    /// OpenAI-compatible HTTP base URL (e.g. `http://127.0.0.1:8080` or `.../v1/chat/completions`).
    pub endpoint_url: String,
    /// Model identifier passed to `/v1/chat/completions`.
    pub model: String,
    /// Optional Bearer token read from a local key file.
    pub api_key: Option<String>,
    /// Periodic check cadence while actively printing.
    pub interval: Duration,
    /// Minimum print progress (%) before running automated checks or vision auto-pause.
    pub min_progress: f64,
    /// Minimum model confidence (0.0..=1.0) required to raise a vision alert.
    pub min_confidence: f64,
    /// Consecutive distinct-frame critical checks required before auto-pause triggers.
    pub confirm_count: u32,
}

impl VisionCheckConfig {
    pub fn completions_url(&self) -> String {
        let trimmed = self.endpoint_url.trim().trim_end_matches('/');
        if trimmed.ends_with("/chat/completions") {
            trimmed.to_owned()
        } else if trimmed.ends_with("/v1") {
            format!("{trimmed}/chat/completions")
        } else {
            format!("{trimmed}/v1/chat/completions")
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let url = self.completions_url();
        if url.starts_with("https://") {
            return Err(
                "vision check URL uses https://, but pmttmd is built without TLS; use an http:// endpoint or a local TLS proxy"
                    .into(),
            );
        }
        if !url.starts_with("http://") {
            return Err(format!(
                "vision check URL must start with http:// (got '{url}')"
            ));
        }
        if self.model.trim().is_empty() {
            return Err("vision check model name cannot be empty".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct HealthWatchConfig {
    pub auto_pause_on_critical: bool,
    pub paused_hot_timeout: Duration,
    pub fan_stall_timeout: Duration,
    pub nozzle_drift_timeout: Duration,
    pub bed_drift_timeout: Duration,
    pub camera_stall_timeout: Duration,
    pub progress_stall_timeout: Duration,
    pub filament_empty_timeout: Duration,
    pub filament_tail_timeout: Duration,
    pub vision: Option<VisionCheckConfig>,
}

impl Default for HealthWatchConfig {
    fn default() -> Self {
        Self {
            auto_pause_on_critical: false,
            paused_hot_timeout: DEFAULT_PAUSED_HOT_TIMEOUT,
            fan_stall_timeout: DEFAULT_FAN_STALL_TIMEOUT,
            nozzle_drift_timeout: DEFAULT_NOZZLE_DRIFT_TIMEOUT,
            bed_drift_timeout: DEFAULT_BED_DRIFT_TIMEOUT,
            camera_stall_timeout: DEFAULT_CAMERA_STALL_TIMEOUT,
            progress_stall_timeout: DEFAULT_PROGRESS_STALL_TIMEOUT,
            filament_empty_timeout: DEFAULT_FILAMENT_EMPTY_TIMEOUT,
            filament_tail_timeout: DEFAULT_FILAMENT_TAIL_TIMEOUT,
            vision: None,
        }
    }
}

/// Inputs for a single poll evaluation.
pub struct HealthPollContext<'a> {
    pub poll: &'a PrinterPoll,
    pub camera: &'a CameraStatus,
    pub filament: Option<&'a FilamentTelemetryFreshness>,
    pub active_run_id: Option<&'a str>,
    pub suppressed_utility: bool,
}

/// Inputs for a manual or periodic vision check.
pub struct VisionCheckContext<'a> {
    pub poll: Option<&'a PrinterPoll>,
    pub poll_reachable_and_fresh: bool,
    pub active_run_id: Option<&'a str>,
    pub suppressed_utility: bool,
    pub manual: bool,
}

/// Errors returned by [`HealthWatcher::run_vision_check`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VisionCheckError {
    NotConfigured(String),
    Busy(String),
    StaleRun(String),
    Unavailable(String),
}

impl std::fmt::Display for VisionCheckError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotConfigured(m) | Self::Busy(m) | Self::StaleRun(m) | Self::Unavailable(m) => {
                f.write_str(m)
            }
        }
    }
}

/// Immutable run/job/generation identity attached to every emitted action so
/// stale completions can never contaminate or pause a different print.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunIdentity {
    pub run_id: Option<String>,
    pub job_id: Option<u64>,
    pub generation: u64,
}

/// Actions returned by [`HealthWatcher`] to `AppState` / `RunRecorder`.
#[derive(Clone, Debug, PartialEq)]
pub enum HealthAction {
    /// New or updated alert to persist into the matching run's `alerts.ndjson`.
    RecordAlert {
        run_id: Option<String>,
        alert: HealthAlert,
    },
    /// Opt-in critical auto-pause request verified against immutable run/job identity.
    AutoPause {
        alert_id: String,
        identity: RunIdentity,
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PauseAttemptState {
    None,
    Pending,
    Succeeded,
    Failed { retry_after: Instant, attempts: u32 },
}

#[derive(Clone, Debug)]
struct TrackedAlert {
    alert: HealthAlert,
    run_id: Option<String>,
    pause_state: PauseAttemptState,
    vision_issue: Option<String>,
}

#[derive(Default)]
struct ConditionTimers {
    /// Stable identity for the active real print job: `(job_id, run_id)`.
    active_job_key: Option<(Option<u64>, Option<String>)>,
    generation: u64,
    last_state: String,
    print_started_mono: Option<Instant>,
    paused_hot_since: Option<Instant>,
    fan_stall_since: Option<Instant>,
    nozzle_drift_since: Option<Instant>,
    bed_drift_since: Option<Instant>,
    filament_empty_since: Option<Instant>,
    filament_tail_since: Option<Instant>,
    last_camera_frame_ms: Option<i64>,
    last_camera_advance_mono: Option<Instant>,
    last_progress: Option<f64>,
    last_z: Option<f64>,
    last_progress_mono: Option<Instant>,
}

impl ConditionTimers {
    fn reset_job_timers(&mut self) {
        self.print_started_mono = None;
        self.paused_hot_since = None;
        self.nozzle_drift_since = None;
        self.bed_drift_since = None;
        self.filament_empty_since = None;
        self.filament_tail_since = None;
        self.last_camera_frame_ms = None;
        self.last_camera_advance_mono = None;
        self.last_progress = None;
        self.last_z = None;
        self.last_progress_mono = None;
    }
}

#[derive(Default)]
struct VisionState {
    last_check: Option<VisionCheckSummary>,
    last_check_mono: Option<Instant>,
    prev_frame_run_id: Option<String>,
    prev_frame_jpeg: Option<Bytes>,
    prev_frame_progress: Option<f64>,
    prev_frame_z: Option<f64>,
    last_frame_seq: Option<u64>,
    last_critical_issue: Option<String>,
    consecutive_critical: u32,
}

impl VisionState {
    fn reset_for_run_boundary(&mut self) {
        self.last_check = None;
        self.last_check_mono = None;
        self.prev_frame_run_id = None;
        self.prev_frame_jpeg = None;
        self.prev_frame_progress = None;
        self.prev_frame_z = None;
        self.last_frame_seq = None;
        self.last_critical_issue = None;
        self.consecutive_critical = 0;
    }

    fn reset_confirmation_streak(&mut self) {
        self.last_critical_issue = None;
        self.consecutive_critical = 0;
    }
}

struct WatcherInner {
    next_alert_seq: u64,
    active_alerts: BTreeMap<String, TrackedAlert>,
    timers: ConditionTimers,
    vision: VisionState,
}

impl Default for WatcherInner {
    fn default() -> Self {
        Self {
            next_alert_seq: 1,
            active_alerts: BTreeMap::new(),
            timers: ConditionTimers::default(),
            vision: VisionState::default(),
        }
    }
}

pub struct HealthWatcher {
    config: HealthWatchConfig,
    http: reqwest::Client,
    inner: Mutex<WatcherInner>,
    /// Serializes manual and periodic VLM checks so two concurrent requests
    /// cannot inspect the same cached frame and double-count confirmation.
    vision_inflight: Mutex<()>,
}

impl HealthWatcher {
    pub fn new(config: HealthWatchConfig) -> Result<Self, String> {
        if let Some(vision) = &config.vision {
            vision.validate()?;
        }
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(VISION_HTTP_TIMEOUT)
            .build()
            .map_err(|e| format!("failed to build health watcher HTTP client: {e}"))?;
        Ok(Self {
            config,
            http,
            inner: Mutex::new(WatcherInner::default()),
            vision_inflight: Mutex::new(()),
        })
    }

    pub fn config(&self) -> &HealthWatchConfig {
        &self.config
    }

    pub async fn status(&self) -> HealthWatcherStatus {
        let guard = self.inner.lock().await;
        let mut active_alerts: Vec<HealthAlert> = guard
            .active_alerts
            .values()
            .map(|t| t.alert.clone())
            .collect();
        active_alerts.sort_by(|a, b| {
            b.severity
                .cmp(&a.severity)
                .then_with(|| b.detected_at_ms.cmp(&a.detected_at_ms))
        });
        HealthWatcherStatus {
            auto_pause_enabled: self.config.auto_pause_on_critical,
            vision_configured: self.config.vision.is_some(),
            active_alerts,
            last_vision_check: guard.vision.last_check.clone(),
        }
    }

    pub async fn current_generation(&self) -> u64 {
        self.inner.lock().await.timers.generation
    }

    pub async fn ack_alert(&self, alert_id: &str) -> Result<(Option<String>, HealthAlert), String> {
        let mut guard = self.inner.lock().await;
        for tracked in guard.active_alerts.values_mut() {
            if tracked.alert.id == alert_id {
                tracked.alert.acknowledged = true;
                tracked.alert.updated_at_ms = now_ms();
                return Ok((tracked.run_id.clone(), tracked.alert.clone()));
            }
        }
        Err(format!("active alert '{alert_id}' not found"))
    }

    /// Record backend acceptance of an opt-in auto-pause and return the updated
    /// alert so `alerts.ndjson` reflects the real `(auto-paused)` transition.
    pub async fn mark_auto_pause_succeeded(
        &self,
        alert_id: &str,
        now_wall_ms: i64,
    ) -> Option<(Option<String>, HealthAlert)> {
        let mut guard = self.inner.lock().await;
        for tracked in guard.active_alerts.values_mut() {
            if tracked.alert.id == alert_id {
                tracked.pause_state = PauseAttemptState::Succeeded;
                tracked.alert.auto_paused = true;
                tracked.alert.updated_at_ms = now_wall_ms;
                return Some((tracked.run_id.clone(), tracked.alert.clone()));
            }
        }
        None
    }

    /// Record a failed or skipped auto-pause attempt so subsequent polls can
    /// retry with bounded backoff rather than falsely claiming `(auto-paused)`.
    pub async fn mark_auto_pause_failed(&self, alert_id: &str, now_mono: Instant) {
        let mut guard = self.inner.lock().await;
        for tracked in guard.active_alerts.values_mut() {
            if tracked.alert.id == alert_id {
                let prev_attempts = match tracked.pause_state {
                    PauseAttemptState::Failed { attempts, .. } => attempts,
                    _ => 0,
                };
                tracked.alert.auto_paused = false;
                tracked.pause_state = PauseAttemptState::Failed {
                    retry_after: now_mono + AUTO_PAUSE_RETRY_BACKOFF,
                    attempts: prev_attempts.saturating_add(1),
                };
                break;
            }
        }
    }

    pub async fn evaluate_poll(&self, ctx: &HealthPollContext<'_>) -> Vec<HealthAction> {
        self.evaluate_poll_at(ctx, now_ms(), Instant::now()).await
    }

    pub async fn evaluate_poll_at(
        &self,
        ctx: &HealthPollContext<'_>,
        now_wall_ms: i64,
        now_mono: Instant,
    ) -> Vec<HealthAction> {
        let mut guard = self.inner.lock().await;
        evaluate_inner(&self.config, &mut guard, ctx, now_wall_ms, now_mono)
    }

    /// Check whether a periodic vision health check is due right now for the
    /// current eligible active print run.
    pub async fn should_run_periodic_vision(
        &self,
        poll: &PrinterPoll,
        suppressed_utility: bool,
        now_mono: Instant,
    ) -> bool {
        let Some(vcfg) = &self.config.vision else {
            return false;
        };
        if !is_vision_auto_eligible(poll, suppressed_utility, vcfg) {
            return false;
        }
        let guard = self.inner.lock().await;
        match guard.vision.last_check_mono {
            Some(prev) => now_mono.saturating_duration_since(prev) >= vcfg.interval,
            None => true,
        }
    }

    /// Run a multimodal vision check against the live Buddy3D snapshot (and the
    /// previous check frame from the same run, when available).
    pub async fn run_vision_check(
        &self,
        camera: &CameraHub,
        ctx: &VisionCheckContext<'_>,
    ) -> Result<(VisionCheckSummary, Vec<HealthAction>), VisionCheckError> {
        let vcfg = self.config.vision.as_ref().ok_or_else(|| {
            VisionCheckError::NotConfigured(
                "vision health check is not configured (--vision-check-url)".to_owned(),
            )
        })?;

        let _inflight = self.vision_inflight.try_lock().map_err(|_| {
            VisionCheckError::Busy("a vision health check is already in progress".to_owned())
        })?;

        let (start_identity, prev_frame, prev_progress, prev_z, last_seq) = {
            let mut guard = self.inner.lock().await;
            let gen_now = guard.timers.generation;
            let job_id = ctx.poll.and_then(|p| p.job.as_ref().map(|j| j.id));
            let same_run = ctx.active_run_id.is_some()
                && guard.vision.prev_frame_run_id.as_deref() == ctx.active_run_id;
            if !same_run && ctx.active_run_id.is_some() {
                guard.vision.reset_for_run_boundary();
                guard.vision.prev_frame_run_id = ctx.active_run_id.map(str::to_owned);
            }
            guard.vision.last_check_mono = Some(Instant::now());
            (
                RunIdentity {
                    run_id: ctx.active_run_id.map(str::to_owned),
                    job_id,
                    generation: gen_now,
                },
                guard.vision.prev_frame_jpeg.clone(),
                guard.vision.prev_frame_progress,
                guard.vision.prev_frame_z,
                guard.vision.last_frame_seq,
            )
        };

        // Fetch a camera frame; if it has the same sequence number as the previous
        // vision check, wait briefly for a newer frame so two checks cannot confirm
        // on the exact same cached image.
        let mut frame = match camera.snapshot(Duration::from_secs(5)).await {
            Ok(f) => f,
            Err(e) => {
                let msg = format!("camera snapshot unavailable: {e}");
                self.record_vision_error(start_identity.generation, &msg)
                    .await;
                return Err(VisionCheckError::Unavailable(msg));
            }
        };
        if last_seq == Some(frame.seq) {
            let mut rx = camera.subscribe();
            if let Ok(Ok(newer)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
                && newer.seq > frame.seq
            {
                frame = newer;
            }
        }
        let is_distinct_frame = last_seq.is_none_or(|prev| frame.seq > prev);

        let current_progress = ctx.poll.and_then(|p| p.job.as_ref().map(|j| j.progress));
        let current_z = ctx.poll.and_then(|p| p.printer.axis_z);
        let payload = build_vision_request(
            vcfg,
            &frame.bytes,
            prev_frame.as_ref(),
            ctx.poll,
            prev_progress,
            prev_z,
        );

        let mut req = self.http.post(vcfg.completions_url()).json(&payload);
        if let Some(key) = &vcfg.api_key {
            req = req.bearer_auth(key);
        }

        let checked_at_ms = now_ms();
        let resp = match req.send().await {
            Ok(r) => r,
            Err(err) => {
                let msg = format!("vision endpoint request failed: {err}");
                self.record_vision_error(start_identity.generation, &msg)
                    .await;
                return Err(VisionCheckError::Unavailable(msg));
            }
        };
        let status_code = resp.status();
        let body_text = match resp.text().await {
            Ok(t) => t,
            Err(err) => {
                let msg = format!("failed to read vision response: {err}");
                self.record_vision_error(start_identity.generation, &msg)
                    .await;
                return Err(VisionCheckError::Unavailable(msg));
            }
        };
        if !status_code.is_success() {
            let msg = format!("vision endpoint HTTP {status_code}: {}", body_text.trim());
            self.record_vision_error(start_identity.generation, &msg)
                .await;
            return Err(VisionCheckError::Unavailable(msg));
        }

        let parsed = match parse_vision_completion(&body_text) {
            Ok(p) => p,
            Err(msg) => {
                self.record_vision_error(start_identity.generation, &msg)
                    .await;
                return Err(VisionCheckError::Unavailable(msg));
            }
        };

        let summary = VisionCheckSummary {
            checked_at_ms,
            status: parsed.status.clone(),
            issue: parsed.issue.clone(),
            confidence: parsed.confidence,
            summary: parsed.summary.clone(),
            error: None,
        };

        let mut actions = Vec::new();
        let now_mono = Instant::now();
        let now_wall = now_ms();
        let mut guard = self.inner.lock().await;

        // Discard obsolete completions if the print run/job changed while
        // inference was in flight so a delayed result can never contaminate or
        // pause a different print.
        if guard.timers.generation != start_identity.generation {
            return Err(VisionCheckError::StaleRun(
                "discarded vision check from superseded print run".to_owned(),
            ));
        }

        guard.vision.last_check = Some(summary.clone());
        guard.vision.last_frame_seq = Some(frame.seq);
        if let Some(run_id) = start_identity.run_id.as_deref() {
            guard.vision.prev_frame_run_id = Some(run_id.to_owned());
            guard.vision.prev_frame_jpeg = Some(frame.bytes);
            guard.vision.prev_frame_progress = current_progress;
            guard.vision.prev_frame_z = current_z;
        }

        let intervention_eligible = ctx.poll_reachable_and_fresh
            && ctx
                .poll
                .is_some_and(|p| is_vision_auto_eligible(p, ctx.suppressed_utility, vcfg));

        if parsed.status == "ok" || parsed.confidence < vcfg.min_confidence {
            guard.vision.reset_confirmation_streak();
            guard.active_alerts.remove("vision_anomaly");
        } else {
            let severity = if parsed.status == "critical" {
                if !is_distinct_frame {
                    // Same cached camera frame as previous check: do not advance confirmation streak.
                } else if guard.vision.last_critical_issue.as_deref() == Some(parsed.issue.as_str())
                {
                    guard.vision.consecutive_critical =
                        guard.vision.consecutive_critical.saturating_add(1);
                } else {
                    guard.vision.last_critical_issue = Some(parsed.issue.clone());
                    guard.vision.consecutive_critical = 1;
                }
                AlertSeverity::Critical
            } else {
                guard.vision.reset_confirmation_streak();
                AlertSeverity::Warning
            };

            let msg = format!(
                "Vision check ({}, {:.0}%): {}",
                parsed.issue,
                parsed.confidence * 100.0,
                parsed.summary
            );
            let can_auto_pause = self.config.auto_pause_on_critical
                && intervention_eligible
                && severity == AlertSeverity::Critical
                && is_distinct_frame
                && guard.vision.consecutive_critical >= vcfg.confirm_count.max(1);
            upsert_alert(
                &mut guard,
                "vision_anomaly",
                severity,
                msg,
                Some("Inspect camera feed and pause print if failure is confirmed".into()),
                Some(parsed.confidence),
                Some(parsed.issue.as_str()),
                &start_identity,
                now_wall,
                now_mono,
                can_auto_pause,
                &mut actions,
            );
        }

        info!(
            status = %summary.status,
            issue = %summary.issue,
            confidence = summary.confidence,
            manual = ctx.manual,
            "completed vision print-health check"
        );
        Ok((summary, actions))
    }

    async fn record_vision_error(&self, expected_generation: u64, err_msg: &str) {
        let mut guard = self.inner.lock().await;
        if guard.timers.generation != expected_generation {
            return;
        }
        guard.vision.reset_confirmation_streak();
        guard.vision.last_check = Some(VisionCheckSummary {
            checked_at_ms: now_ms(),
            status: "error".into(),
            issue: "none".into(),
            confidence: 0.0,
            summary: "Vision check failed".into(),
            error: Some(err_msg.to_owned()),
        });
    }
}

fn is_vision_auto_eligible(
    poll: &PrinterPoll,
    suppressed_utility: bool,
    vcfg: &VisionCheckConfig,
) -> bool {
    if suppressed_utility || poll.job.is_none() {
        return false;
    }
    if poll.printer.normalized_state() != "PRINTING" {
        return false;
    }
    let progress = poll.job.as_ref().map_or(0.0, |j| j.progress);
    progress >= vcfg.min_progress && progress < 99.0
}

fn evaluate_inner(
    config: &HealthWatchConfig,
    guard: &mut WatcherInner,
    ctx: &HealthPollContext<'_>,
    now_wall_ms: i64,
    now_mono: Instant,
) -> Vec<HealthAction> {
    let mut actions = Vec::new();
    let poll = ctx.poll;
    let state = poll.printer.normalized_state();
    // Only real print jobs (not suppressed inspect-bed utility jobs and not
    // standalone jobless ATTENTION/PAUSED nozzle-clean states) qualify for
    // print-specific alerts and automatic pause intervention.
    let is_real_print =
        !ctx.suppressed_utility && poll.printer.is_active_print() && poll.job.is_some();
    let is_printing = is_real_print && state == "PRINTING";

    // Key by stable job_id and run_id (never optional filename/display_name) so
    // transient metadata loss never resets sustained-fault timers.
    let incoming_job_key = if is_real_print {
        Some((
            poll.job.as_ref().map(|j| j.id),
            ctx.active_run_id.map(str::to_owned),
        ))
    } else {
        None
    };

    let job_changed = match (&guard.timers.active_job_key, &incoming_job_key) {
        (None, None) => false,
        (Some((old_jid, old_rid)), Some((new_jid, new_rid))) => {
            // Same job if job_id matches (when both present) or run_id matches.
            let same_jid = old_jid.is_some() && old_jid == new_jid;
            let same_rid = old_rid.is_some() && old_rid == new_rid;
            !(same_jid || same_rid)
        }
        _ => true,
    };

    if job_changed {
        guard.timers.generation = guard.timers.generation.saturating_add(1);
        guard.timers.active_job_key = incoming_job_key.clone();
        guard.timers.reset_job_timers();
        guard.vision.reset_for_run_boundary();
        if is_real_print {
            guard.timers.print_started_mono = Some(now_mono);
        }
        for kind in [
            "attention_state",
            "paused_hot",
            "nozzle_temp_drift",
            "bed_temp_drift",
            "filament_empty",
            "filament_tail",
            "camera_stall",
            "progress_stall",
            "vision_anomaly",
        ] {
            guard.active_alerts.remove(kind);
        }
    } else if is_real_print {
        // Fill in run_id or job_id if it appeared after the initial tick.
        if let Some((old_jid, old_rid)) = guard.timers.active_job_key.as_mut() {
            if old_jid.is_none() {
                *old_jid = poll.job.as_ref().map(|j| j.id);
            }
            if old_rid.is_none() {
                *old_rid = ctx.active_run_id.map(str::to_owned);
            }
        }
        if guard.timers.print_started_mono.is_none() {
            guard.timers.print_started_mono = Some(now_mono);
        }
        // Reset vision confirmation streak across pause/resume transitions.
        if guard.timers.last_state != state && state != "PRINTING" {
            guard.vision.reset_confirmation_streak();
        }
    }
    guard.timers.last_state = state.clone();

    let identity = RunIdentity {
        run_id: ctx.active_run_id.map(str::to_owned),
        job_id: poll.job.as_ref().map(|j| j.id),
        generation: guard.timers.generation,
    };

    // 1. Hardware-wide hotend cooling fan stall check: uses ACTUAL nozzle temp
    // (>= 60 °C, above Buddy's 50 °C fan turn-on threshold) so cold 0% warmups
    // never trigger a false critical alert.
    let actual_nozzle_hot = poll
        .printer
        .temp_nozzle
        .is_some_and(|t| t >= HOTEND_FAN_TEMP_C);
    let fan_stalled = actual_nozzle_hot && poll.printer.fan_hotend == Some(0);
    if sustained(
        &mut guard.timers.fan_stall_since,
        fan_stalled,
        now_mono,
        config.fan_stall_timeout,
    ) {
        let temp = poll.printer.temp_nozzle.unwrap_or(0.0);
        upsert_alert(
            guard,
            "hotend_fan_stall",
            AlertSeverity::Critical,
            format!("Hotend cooling fan is at 0 RPM while nozzle is {temp:.1}°C"),
            Some("Pause or stop print and check hotend fan wiring/obstruction".into()),
            None,
            None,
            &identity,
            now_wall_ms,
            now_mono,
            config.auto_pause_on_critical && is_printing,
            &mut actions,
        );
    } else if !fan_stalled {
        guard.active_alerts.remove("hotend_fan_stall");
    }

    if !is_real_print {
        return actions;
    }

    // 2. ATTENTION state alert (PrusaLink does not include the LCD message).
    if state == "ATTENTION" {
        let noz = poll.printer.temp_nozzle.unwrap_or(0.0);
        let target = poll.printer.target_nozzle.unwrap_or(0.0);
        upsert_alert(
            guard,
            "attention_state",
            AlertSeverity::Warning,
            format!(
                "Printer entered ATTENTION state (nozzle {noz:.1}/{target:.0}°C) — check printer LCD for details"
            ),
            Some("Check printer display and heater targets".into()),
            None,
            None,
            &identity,
            now_wall_ms,
            now_mono,
            false,
            &mut actions,
        );
    } else {
        guard.active_alerts.remove("attention_state");
    }

    // 3. Paused / ATTENTION with hot nozzle sustained (e.g. Mouse job 5).
    let paused_hot = matches!(state.as_str(), "ATTENTION" | "PAUSED")
        && (poll
            .printer
            .temp_nozzle
            .is_some_and(|t| t >= HOT_NOZZLE_FLOOR_C)
            || poll
                .printer
                .target_nozzle
                .is_some_and(|t| t >= HOT_NOZZLE_FLOOR_C));
    if sustained(
        &mut guard.timers.paused_hot_since,
        paused_hot,
        now_mono,
        config.paused_hot_timeout,
    ) {
        let mins = guard
            .timers
            .paused_hot_since
            .map_or(0, |s| now_mono.saturating_duration_since(s).as_secs() / 60);
        let noz = poll.printer.temp_nozzle.unwrap_or(0.0);
        let target = poll.printer.target_nozzle.unwrap_or(0.0);
        upsert_alert(
            guard,
            "paused_hot",
            AlertSeverity::Critical,
            format!(
                "Printer has been {state} with nozzle at {noz:.1}/{target:.0}°C for {mins}+ min"
            ),
            Some("Check printer LCD, cool heaters, or stop the print".into()),
            None,
            None,
            &identity,
            now_wall_ms,
            now_mono,
            false,
            &mut actions,
        );
    } else if !paused_hot {
        guard.active_alerts.remove("paused_hot");
    }

    // 4. Heater tracking drift during active printing (skip 0% warmup & 99%+ cooldown).
    let progress = poll.job.as_ref().map_or(0.0, |j| j.progress);
    let in_layers = is_printing && progress > 0.0;
    let cooling_finish = progress >= 99.0 && poll.printer.target_nozzle.is_some_and(|t| t <= 0.0);

    let nozzle_drifting = in_layers
        && !cooling_finish
        && match (poll.printer.temp_nozzle, poll.printer.target_nozzle) {
            (Some(temp), Some(target)) if target >= HOT_NOZZLE_FLOOR_C => {
                (temp - target).abs() >= NOZZLE_DRIFT_THRESHOLD_C
            }
            _ => false,
        };
    if sustained(
        &mut guard.timers.nozzle_drift_since,
        nozzle_drifting,
        now_mono,
        config.nozzle_drift_timeout,
    ) {
        let temp = poll.printer.temp_nozzle.unwrap_or(0.0);
        let target = poll.printer.target_nozzle.unwrap_or(0.0);
        upsert_alert(
            guard,
            "nozzle_temp_drift",
            AlertSeverity::Critical,
            format!("Nozzle temperature drifted to {temp:.1}°C (target {target:.0}°C)"),
            Some("Pause print and check heater / thermistor".into()),
            None,
            None,
            &identity,
            now_wall_ms,
            now_mono,
            config.auto_pause_on_critical,
            &mut actions,
        );
    } else if !nozzle_drifting {
        guard.active_alerts.remove("nozzle_temp_drift");
    }

    let bed_drifting = in_layers
        && !cooling_finish
        && match (poll.printer.temp_bed, poll.printer.target_bed) {
            (Some(temp), Some(target)) if target >= 40.0 => {
                (temp - target).abs() >= BED_DRIFT_THRESHOLD_C
            }
            _ => false,
        };
    if sustained(
        &mut guard.timers.bed_drift_since,
        bed_drifting,
        now_mono,
        config.bed_drift_timeout,
    ) {
        let temp = poll.printer.temp_bed.unwrap_or(0.0);
        let target = poll.printer.target_bed.unwrap_or(0.0);
        upsert_alert(
            guard,
            "bed_temp_drift",
            AlertSeverity::Warning,
            format!("Bed temperature drifted to {temp:.1}°C (target {target:.0}°C)"),
            Some("Check bed heater and part adhesion".into()),
            None,
            None,
            &identity,
            now_wall_ms,
            now_mono,
            false,
            &mut actions,
        );
    } else if !bed_drifting {
        guard.active_alerts.remove("bed_temp_drift");
    }

    // 5. Per-sensor fresh Buddy UDP filament checks (rejecting stale pre-print
    // values and ignoring unrelated position/loadcell UDP packets).
    let print_started = guard.timers.print_started_mono.unwrap_or(now_mono);
    let is_sensor_fresh = |updated_at: Option<Instant>| -> bool {
        updated_at.is_some_and(|ts| {
            ts >= print_started
                && now_mono.saturating_duration_since(ts) <= METRICS_FRESHNESS_WINDOW
        })
    };

    let main_fil_fresh = ctx
        .filament
        .is_some_and(|f| is_sensor_fresh(f.filament_updated_at));
    let side_fil_fresh = ctx
        .filament
        .is_some_and(|f| is_sensor_fresh(f.side_filament_updated_at));

    let filament_empty = is_printing
        && main_fil_fresh
        && ctx.filament.and_then(|f| f.filament_loaded) == Some(false);
    if sustained(
        &mut guard.timers.filament_empty_since,
        filament_empty,
        now_mono,
        config.filament_empty_timeout,
    ) {
        upsert_alert(
            guard,
            "filament_empty",
            AlertSeverity::Critical,
            "Nextruder filament sensor reports EMPTY during active print".into(),
            Some("Pause print and inspect spool / filament path".into()),
            None,
            None,
            &identity,
            now_wall_ms,
            now_mono,
            config.auto_pause_on_critical,
            &mut actions,
        );
    } else if !filament_empty {
        guard.active_alerts.remove("filament_empty");
    }

    let filament_tail = is_printing
        && main_fil_fresh
        && side_fil_fresh
        && ctx.filament.and_then(|f| f.filament_loaded) == Some(true)
        && ctx.filament.and_then(|f| f.side_filament_loaded) == Some(false);
    if sustained(
        &mut guard.timers.filament_tail_since,
        filament_tail,
        now_mono,
        config.filament_tail_timeout,
    ) {
        upsert_alert(
            guard,
            "filament_tail",
            AlertSeverity::Warning,
            "Side filament sensor is empty — printing on remaining Bowden tube tail".into(),
            Some("Prepare replacement filament spool".into()),
            None,
            None,
            &identity,
            now_wall_ms,
            now_mono,
            false,
            &mut actions,
        );
    } else if !filament_tail {
        guard.active_alerts.remove("filament_tail");
    }

    // 6. Camera feed stall check (monotonic time since last observed frame advance).
    if ctx.camera.configured {
        if ctx.camera.last_frame_at_ms != guard.timers.last_camera_frame_ms {
            guard.timers.last_camera_frame_ms = ctx.camera.last_frame_at_ms;
            if ctx.camera.last_frame_at_ms.is_some() {
                guard.timers.last_camera_advance_mono = Some(now_mono);
            }
        }
        let baseline = guard
            .timers
            .last_camera_advance_mono
            .or(guard.timers.print_started_mono)
            .unwrap_or(now_mono);
        let stall_age = now_mono.saturating_duration_since(baseline);
        if stall_age >= config.camera_stall_timeout {
            let secs = stall_age.as_secs();
            upsert_alert(
                guard,
                "camera_stall",
                AlertSeverity::Warning,
                format!(
                    "Buddy3D camera feed has produced no fresh frames for {secs}s (print continues)"
                ),
                Some("Check Buddy3D camera Wi-Fi / RTSP stream".into()),
                None,
                None,
                &identity,
                now_wall_ms,
                now_mono,
                false,
                &mut actions,
            );
        } else {
            guard.active_alerts.remove("camera_stall");
        }
    } else {
        guard.active_alerts.remove("camera_stall");
    }

    // 7. Print progress / Z stall check during active layers (re-seeds cleanly on resume).
    if is_printing && progress > 0.0 && progress < 99.0 {
        let cur_z = poll.printer.axis_z;
        let uninitialized = guard.timers.last_progress_mono.is_none();
        let prog_moved = guard
            .timers
            .last_progress
            .is_none_or(|p| (progress - p).abs() >= 0.1);
        let z_moved = match (cur_z, guard.timers.last_z) {
            (Some(z), Some(prev)) => (z - prev).abs() >= 0.05,
            (Some(_), None) => true,
            _ => false,
        };
        if uninitialized || prog_moved || z_moved {
            guard.timers.last_progress = Some(progress);
            guard.timers.last_z = cur_z;
            guard.timers.last_progress_mono = Some(now_mono);
            guard.active_alerts.remove("progress_stall");
        } else if let Some(since) = guard.timers.last_progress_mono
            && now_mono.saturating_duration_since(since) >= config.progress_stall_timeout
        {
            let mins = now_mono.saturating_duration_since(since).as_secs() / 60;
            upsert_alert(
                guard,
                "progress_stall",
                AlertSeverity::Warning,
                format!(
                    "No print progress or Z movement for {mins}+ min (stuck at {progress:.1}%)"
                ),
                Some("Inspect camera and printer display".into()),
                None,
                None,
                &identity,
                now_wall_ms,
                now_mono,
                false,
                &mut actions,
            );
        }
    } else {
        guard.timers.last_progress = None;
        guard.timers.last_z = None;
        guard.timers.last_progress_mono = None;
        guard.active_alerts.remove("progress_stall");
    }

    actions
}

fn sustained(
    since: &mut Option<Instant>,
    condition: bool,
    now_mono: Instant,
    threshold: Duration,
) -> bool {
    if !condition {
        *since = None;
        return false;
    }
    let start = *since.get_or_insert(now_mono);
    now_mono.saturating_duration_since(start) >= threshold
}

#[allow(clippy::too_many_arguments)]
fn upsert_alert(
    guard: &mut WatcherInner,
    kind: &str,
    severity: AlertSeverity,
    message: String,
    suggested_action: Option<String>,
    confidence: Option<f64>,
    vision_issue: Option<&str>,
    identity: &RunIdentity,
    now_wall_ms: i64,
    now_mono: Instant,
    request_auto_pause: bool,
    actions: &mut Vec<HealthAction>,
) {
    // If a vision alert changes to a different defect class, open a fresh
    // unacknowledged incident so an earlier ack never hides a new failure mode.
    let issue_changed = guard.active_alerts.get(kind).is_some_and(|existing| {
        vision_issue.is_some() && existing.vision_issue.as_deref() != vision_issue
    });
    if issue_changed {
        guard.active_alerts.remove(kind);
    }

    if let Some(existing) = guard.active_alerts.get_mut(kind) {
        let escalated = severity > existing.alert.severity;
        existing.alert.severity = severity;
        existing.alert.message = message;
        existing.alert.suggested_action = suggested_action;
        existing.alert.updated_at_ms = now_wall_ms;
        existing.alert.confidence = confidence;
        if existing.run_id.is_none() {
            existing.run_id = identity.run_id.clone();
        }
        if escalated {
            existing.alert.acknowledged = false;
            actions.push(HealthAction::RecordAlert {
                run_id: existing.run_id.clone(),
                alert: existing.alert.clone(),
            });
        }
        if request_auto_pause && can_attempt_auto_pause(existing.pause_state, now_mono) {
            existing.pause_state = PauseAttemptState::Pending;
            actions.push(HealthAction::AutoPause {
                alert_id: existing.alert.id.clone(),
                identity: identity.clone(),
                reason: existing.alert.message.clone(),
            });
        }
        return;
    }

    let id = format!("{kind}-{}", guard.next_alert_seq);
    guard.next_alert_seq += 1;
    let pause_state = if request_auto_pause {
        PauseAttemptState::Pending
    } else {
        PauseAttemptState::None
    };
    let alert = HealthAlert {
        id: id.clone(),
        kind: kind.to_owned(),
        severity,
        message: message.clone(),
        suggested_action,
        detected_at_ms: now_wall_ms,
        updated_at_ms: now_wall_ms,
        active: true,
        acknowledged: false,
        // Never report auto_paused=true until backend.pause_job actually succeeds.
        auto_paused: false,
        confidence,
    };
    guard.active_alerts.insert(
        kind.to_owned(),
        TrackedAlert {
            alert: alert.clone(),
            run_id: identity.run_id.clone(),
            pause_state,
            vision_issue: vision_issue.map(str::to_owned),
        },
    );
    actions.push(HealthAction::RecordAlert {
        run_id: identity.run_id.clone(),
        alert,
    });
    if request_auto_pause {
        actions.push(HealthAction::AutoPause {
            alert_id: id,
            identity: identity.clone(),
            reason: message,
        });
    }
}

fn can_attempt_auto_pause(state: PauseAttemptState, now_mono: Instant) -> bool {
    match state {
        PauseAttemptState::None => true,
        PauseAttemptState::Pending | PauseAttemptState::Succeeded => false,
        PauseAttemptState::Failed {
            retry_after,
            attempts,
        } => attempts < MAX_AUTO_PAUSE_ATTEMPTS && now_mono >= retry_after,
    }
}

fn build_vision_request(
    cfg: &VisionCheckConfig,
    current_jpeg: &Bytes,
    prev_jpeg: Option<&Bytes>,
    poll: Option<&PrinterPoll>,
    prev_progress: Option<f64>,
    prev_z: Option<f64>,
) -> serde_json::Value {
    let mut telemetry_ctx = String::new();
    if let Some(p) = poll {
        telemetry_ctx.push_str(&format!(
            "State: {}, Nozzle: {:.1}/{:.0}C, Bed: {:.1}/{:.0}C, Z: {:.2} mm",
            p.printer.normalized_state(),
            p.printer.temp_nozzle.unwrap_or(0.0),
            p.printer.target_nozzle.unwrap_or(0.0),
            p.printer.temp_bed.unwrap_or(0.0),
            p.printer.target_bed.unwrap_or(0.0),
            p.printer.axis_z.unwrap_or(0.0),
        ));
        if let Some(job) = &p.job {
            telemetry_ctx.push_str(&format!(", Progress: {:.1}%", job.progress));
        }
    }
    if let (Some(pp), Some(pz)) = (prev_progress, prev_z) {
        telemetry_ctx.push_str(&format!(
            ". Previous reference image was at Progress {pp:.1}%, Z {pz:.2} mm."
        ));
    }

    let prompt = format!(
        "Inspect this Original Prusa CORE One+ 3D print camera view for print failures. \
         {telemetry_ctx}\n\
         Check for: spaghetti/tangled filament, detached or warped part, blob on nozzle, \
         severe layer shift, or air-printing (if a previous reference image is provided and \
         Z/progress advanced significantly without visible new plastic on the part).\n\
         Respond ONLY with a single JSON object matching:\n\
         {{\"status\":\"ok\"|\"warning\"|\"critical\",\"issue\":\"none\"|\"spaghetti\"|\"detachment\"|\"air_printing\"|\"layer_shift\"|\"blob\"|\"other\",\"confidence\":0.0-1.0,\"summary\":\"brief factual observation\"}}\n\
         Be conservative: return status \"ok\" unless there is clear visual evidence of a print defect."
    );

    let mut content = vec![json!({"type": "text", "text": prompt})];
    if let Some(prev) = prev_jpeg {
        let b64 = STANDARD.encode(prev);
        content.push(json!({
            "type": "image_url",
            "image_url": {"url": format!("data:image/jpeg;base64,{b64}")}
        }));
    }
    let cur_b64 = STANDARD.encode(current_jpeg);
    content.push(json!({
        "type": "image_url",
        "image_url": {"url": format!("data:image/jpeg;base64,{cur_b64}")}
    }));

    json!({
        "model": cfg.model,
        "temperature": 0.0,
        "max_tokens": 256,
        "messages": [
            {"role": "user", "content": content}
        ]
    })
}

#[derive(Debug, Deserialize)]
struct RawVisionVerdict {
    status: String,
    #[serde(default)]
    issue: Option<String>,
    #[serde(default)]
    confidence: Option<f64>,
    #[serde(default)]
    summary: Option<String>,
}

struct ParsedVisionVerdict {
    status: String,
    issue: String,
    confidence: f64,
    summary: String,
}

fn parse_vision_completion(body: &str) -> Result<ParsedVisionVerdict, String> {
    let outer: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("invalid vision JSON envelope: {e}"))?;
    let content = outer["choices"][0]["message"]["content"]
        .as_str()
        .ok_or_else(|| "vision completion missing choices[0].message.content".to_owned())?;
    let json_slice = extract_json_object(content).ok_or_else(|| {
        format!(
            "vision reply did not contain a JSON object: {}",
            content.trim()
        )
    })?;
    let raw: RawVisionVerdict = serde_json::from_str(json_slice)
        .map_err(|e| format!("failed to parse vision verdict JSON: {e}"))?;

    // Strictly accept only explicit print-health verdicts; never map model error
    // strings ("error"/"failed") into critical print-failure alerts.
    let status = match raw.status.trim().to_ascii_lowercase().as_str() {
        "ok" => "ok".to_owned(),
        "warning" | "warn" => "warning".to_owned(),
        "critical" => "critical".to_owned(),
        other => {
            return Err(format!("unexpected vision status '{other}'"));
        }
    };
    let issue = raw
        .issue
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("none")
        .to_ascii_lowercase();
    let confidence = raw
        .confidence
        .filter(|c| c.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, 1.0);
    let summary = raw
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("No visual summary provided")
        .to_owned();

    Ok(ParsedVisionVerdict {
        status,
        issue,
        confidence,
        summary,
    })
}

fn extract_json_object(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    trimmed.get(start..=end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pmttm_core::{ActiveJob, PrinterStatus, StorageInfo};

    fn sample_poll(state: &str, progress: f64) -> PrinterPoll {
        PrinterPoll {
            printer: PrinterStatus {
                state: state.into(),
                temp_nozzle: Some(215.0),
                target_nozzle: Some(215.0),
                temp_bed: Some(60.0),
                target_bed: Some(60.0),
                axis_z: Some(5.2),
                fan_hotend: Some(4500),
                fan_print: Some(3200),
                ..Default::default()
            },
            job: Some(ActiveJob {
                id: 7,
                state: state.into(),
                progress,
                time_remaining_s: Some(600),
                time_printing_s: Some(300),
                file_name: Some("PART~1.BGC".into()),
                display_name: Some("Part.bgcode".into()),
                file_path: Some("/usb".into()),
                size_bytes: Some(1024),
            }),
            storage: StorageInfo {
                name: "usb".into(),
                path: "/usb/".into(),
                available: true,
                read_only: false,
            },
        }
    }

    fn poll_ctx<'a>(
        poll: &'a PrinterPoll,
        camera: &'a CameraStatus,
        filament: Option<&'a FilamentTelemetryFreshness>,
    ) -> HealthPollContext<'a> {
        HealthPollContext {
            poll,
            camera,
            filament,
            active_run_id: Some("run-7"),
            suppressed_utility: false,
        }
    }

    #[tokio::test]
    async fn attention_and_paused_hot_alerts_trigger_and_auto_resolve() {
        let watcher = HealthWatcher::new(HealthWatchConfig {
            paused_hot_timeout: Duration::from_secs(60),
            ..Default::default()
        })
        .unwrap();
        let cam = CameraStatus::default();
        let t0 = Instant::now();

        let mut poll = sample_poll("ATTENTION", 40.0);
        poll.printer.temp_nozzle = Some(225.0);
        poll.printer.target_nozzle = Some(225.0);

        let a1 = watcher
            .evaluate_poll_at(&poll_ctx(&poll, &cam, None), 1_000, t0)
            .await;
        assert_eq!(a1.len(), 1);
        let st = watcher.status().await;
        assert_eq!(st.active_alerts.len(), 1);
        assert_eq!(st.active_alerts[0].kind, "attention_state");

        let a2 = watcher
            .evaluate_poll_at(
                &poll_ctx(&poll, &cam, None),
                62_000,
                t0 + Duration::from_secs(61),
            )
            .await;
        assert!(a2.iter().any(|a| matches!(
            a,
            HealthAction::RecordAlert { alert, .. }
            if alert.kind == "paused_hot" && alert.severity == AlertSeverity::Critical
        )));

        poll.printer.state = "IDLE".into();
        poll.printer.temp_nozzle = Some(40.0);
        poll.printer.target_nozzle = Some(0.0);
        poll.job = None;
        let _ = watcher
            .evaluate_poll_at(
                &poll_ctx(&poll, &cam, None),
                70_000,
                t0 + Duration::from_secs(70),
            )
            .await;
        assert!(watcher.status().await.active_alerts.is_empty());
    }

    #[tokio::test]
    async fn hotend_fan_uses_actual_temp_and_utility_or_jobless_states_skip_print_alerts() {
        let watcher = HealthWatcher::new(HealthWatchConfig {
            auto_pause_on_critical: true,
            fan_stall_timeout: Duration::from_secs(10),
            camera_stall_timeout: Duration::from_secs(10),
            filament_empty_timeout: Duration::from_secs(5),
            ..Default::default()
        })
        .unwrap();
        let cam = CameraStatus {
            configured: true,
            streaming: true,
            last_frame_at_ms: Some(1_000),
            last_frame_bytes: Some(512),
            last_error: None,
        };
        let t0 = Instant::now();

        // Cold 0% warmup (actual 48°C < 60°C, target 215°C, fan 0) must NOT fire hotend_fan_stall.
        let mut warmup = sample_poll("PRINTING", 0.0);
        warmup.printer.temp_nozzle = Some(48.0);
        warmup.printer.target_nozzle = Some(215.0);
        warmup.printer.fan_hotend = Some(0);
        let _ = watcher
            .evaluate_poll_at(&poll_ctx(&warmup, &cam, None), 1_000, t0)
            .await;
        let a = watcher
            .evaluate_poll_at(
                &poll_ctx(&warmup, &cam, None),
                20_000,
                t0 + Duration::from_secs(20),
            )
            .await;
        assert!(!a.iter().any(|x| matches!(x, HealthAction::RecordAlert { alert, .. } if alert.kind == "hotend_fan_stall")));

        // Suppressed utility job (inspect-bed) must NOT fire filament_empty or auto-pause.
        let fil = FilamentTelemetryFreshness {
            filament_loaded: Some(false),
            filament_updated_at: Some(t0 + Duration::from_secs(25)),
            side_filament_loaded: Some(false),
            side_filament_updated_at: Some(t0 + Duration::from_secs(25)),
        };
        let util_ctx = HealthPollContext {
            poll: &warmup,
            camera: &cam,
            filament: Some(&fil),
            active_run_id: None,
            suppressed_utility: true,
        };
        let _ = watcher
            .evaluate_poll_at(&util_ctx, 25_000, t0 + Duration::from_secs(25))
            .await;
        let a_util = watcher
            .evaluate_poll_at(&util_ctx, 35_000, t0 + Duration::from_secs(35))
            .await;
        assert!(a_util.is_empty());

        // Jobless ATTENTION must NOT fire attention_state or camera_stall.
        let mut jobless = sample_poll("ATTENTION", 0.0);
        jobless.job = None;
        let jobless_ctx = HealthPollContext {
            poll: &jobless,
            camera: &cam,
            filament: None,
            active_run_id: None,
            suppressed_utility: false,
        };
        let a_jobless = watcher
            .evaluate_poll_at(&jobless_ctx, 60_000, t0 + Duration::from_secs(60))
            .await;
        assert!(a_jobless.is_empty());
    }

    #[tokio::test]
    async fn stale_filament_readings_are_ignored_and_failed_auto_pause_retries_after_backoff() {
        let watcher = HealthWatcher::new(HealthWatchConfig {
            auto_pause_on_critical: true,
            fan_stall_timeout: Duration::from_secs(5),
            filament_empty_timeout: Duration::from_secs(5),
            ..Default::default()
        })
        .unwrap();
        let cam = CameraStatus::default();
        let t0 = Instant::now();
        let t_print = t0 + Duration::from_secs(100);

        let mut poll = sample_poll("PRINTING", 20.0);
        // Stale pre-print filament reading (from t0 < t_print) must NOT trigger filament_empty.
        let stale_fil = FilamentTelemetryFreshness {
            filament_loaded: Some(false),
            filament_updated_at: Some(t0),
            side_filament_loaded: Some(false),
            side_filament_updated_at: Some(t0),
        };
        let _ = watcher
            .evaluate_poll_at(&poll_ctx(&poll, &cam, Some(&stale_fil)), 100_000, t_print)
            .await;
        let a_stale = watcher
            .evaluate_poll_at(
                &poll_ctx(&poll, &cam, Some(&stale_fil)),
                110_000,
                t_print + Duration::from_secs(10),
            )
            .await;
        assert!(a_stale.is_empty());

        // Real hotend fan stall triggers AutoPause with auto_paused=false until backend confirms.
        poll.printer.fan_hotend = Some(0);
        let _ = watcher
            .evaluate_poll_at(
                &poll_ctx(&poll, &cam, None),
                110_000,
                t_print + Duration::from_secs(10),
            )
            .await;
        let a1 = watcher
            .evaluate_poll_at(
                &poll_ctx(&poll, &cam, None),
                116_000,
                t_print + Duration::from_secs(16),
            )
            .await;
        let alert_id = a1
            .iter()
            .find_map(|a| match a {
                HealthAction::AutoPause { alert_id, .. } => Some(alert_id.clone()),
                _ => None,
            })
            .expect("expected initial AutoPause");
        assert!(
            !watcher.status().await.active_alerts[0].auto_paused,
            "auto_paused must remain false until backend confirms pause"
        );

        // Mark pause failed -> must retry after backoff, NOT stay stuck at auto_paused=true.
        watcher
            .mark_auto_pause_failed(&alert_id, t_print + Duration::from_secs(16))
            .await;
        let too_soon = watcher
            .evaluate_poll_at(
                &poll_ctx(&poll, &cam, None),
                120_000,
                t_print + Duration::from_secs(20),
            )
            .await;
        assert!(too_soon.is_empty());

        let retried = watcher
            .evaluate_poll_at(
                &poll_ctx(&poll, &cam, None),
                128_000,
                t_print + Duration::from_secs(28),
            )
            .await;
        assert!(
            retried
                .iter()
                .any(|a| matches!(a, HealthAction::AutoPause { .. })),
            "failed auto-pause must retry after backoff"
        );

        let updated = watcher
            .mark_auto_pause_succeeded(&alert_id, 128_500)
            .await
            .expect("updated alert");
        assert!(updated.1.auto_paused);
    }

    #[tokio::test]
    async fn progress_stall_reseeds_after_resume_and_filename_flicker_preserves_timers() {
        let watcher = HealthWatcher::new(HealthWatchConfig {
            nozzle_drift_timeout: Duration::from_secs(20),
            progress_stall_timeout: Duration::from_secs(30),
            ..Default::default()
        })
        .unwrap();
        let cam = CameraStatus::default();
        let t0 = Instant::now();

        // Filename disappearing on the same job_id must NOT reset nozzle_drift_since.
        let mut poll = sample_poll("PRINTING", 25.0);
        poll.printer.temp_nozzle = Some(170.0);
        poll.printer.target_nozzle = Some(215.0);
        let _ = watcher
            .evaluate_poll_at(&poll_ctx(&poll, &cam, None), 1_000, t0)
            .await;
        poll.job.as_mut().unwrap().display_name = None;
        poll.job.as_mut().unwrap().file_name = None;
        let a_drift = watcher
            .evaluate_poll_at(
                &poll_ctx(&poll, &cam, None),
                22_000,
                t0 + Duration::from_secs(21),
            )
            .await;
        assert!(a_drift.iter().any(|a| matches!(a, HealthAction::RecordAlert { alert, .. } if alert.kind == "nozzle_temp_drift")));

        // Pause and resume at the exact same progress and Z -> progress_stall must still fire!
        poll.printer.temp_nozzle = Some(215.0);
        poll.printer.state = "PAUSED".into();
        let _ = watcher
            .evaluate_poll_at(
                &poll_ctx(&poll, &cam, None),
                25_000,
                t0 + Duration::from_secs(24),
            )
            .await;
        poll.printer.state = "PRINTING".into();
        let _ = watcher
            .evaluate_poll_at(
                &poll_ctx(&poll, &cam, None),
                30_000,
                t0 + Duration::from_secs(29),
            )
            .await;
        let a_stall = watcher
            .evaluate_poll_at(
                &poll_ctx(&poll, &cam, None),
                65_000,
                t0 + Duration::from_secs(64),
            )
            .await;
        assert!(
            a_stall.iter().any(|a| matches!(a, HealthAction::RecordAlert { alert, .. } if alert.kind == "progress_stall")),
            "progress_stall must re-seed cleanly after resume"
        );
    }

    #[test]
    fn parses_valid_json_rejects_malformed_braces_and_error_statuses_and_https() {
        // Reversed braces must return None cleanly without panicking.
        assert_eq!(extract_json_object("} oops {"), None);
        let reversed = json!({"choices": [{"message": {"content": "} oops {"}}]}).to_string();
        assert!(parse_vision_completion(&reversed).is_err());

        // "error" / "failed" must NOT map to critical print-failure verdicts.
        let err_verdict = json!({
            "choices": [{"message": {"content": "{\"status\":\"error\",\"issue\":\"timeout\",\"confidence\":0.99,\"summary\":\"model error\"}"}}]
        })
        .to_string();
        assert!(parse_vision_completion(&err_verdict).is_err());

        // Valid fenced critical verdict parses cleanly.
        let fenced = json!({
            "choices": [{
                "message": {
                    "content": "```json\n{\"status\":\"critical\",\"issue\":\"air_printing\",\"confidence\":0.92,\"summary\":\"Nozzle moved up 10mm with no visible part growth\"}\n```"
                }
            }]
        })
        .to_string();
        let parsed = parse_vision_completion(&fenced).unwrap();
        assert_eq!(parsed.status, "critical");
        assert_eq!(parsed.issue, "air_printing");

        // HTTPS fails validation clearly since pmttmd is built without TLS.
        let https_cfg = VisionCheckConfig {
            endpoint_url: "https://example.local:8443".into(),
            model: "vl".into(),
            api_key: None,
            interval: Duration::from_secs(60),
            min_progress: 2.0,
            min_confidence: 0.7,
            confirm_count: 2,
        };
        let err = https_cfg.validate().unwrap_err();
        assert!(err.contains("without TLS"));
    }
}
