//! Automated print-health and failure watcher for `pmttmd`.
//!
//! Combines two complementary layers:
//! 1. **Always-on deterministic telemetry & camera health checks** (zero GPU):
//!    catches `ATTENTION` dialogs, hot paused/attention stalls, hotend fan
//!    failures, nozzle/bed temperature tracking drift, Buddy UDP filament
//!    runout/tail warnings, camera feed stalls, and frozen print progress.
//! 2. **Optional periodic multimodal VLM anomaly checks** (`--vision-check-url`):
//!    compares the live Buddy3D snapshot against the previous check frame from
//!    the same run to spot spaghetti, bed detachment, layer shifts, blobs, or
//!    air-printing (rising Z without visible part growth).
//!
//! By default (`auto_pause_on_critical = false`), critical anomalies raise
//! alerts and propose pausing without mutating the printer. Auto-pause is
//! strictly opt-in and only pauses (never stops/cancels) after sustained
//! confirmation.

use std::collections::BTreeMap;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use pmttm_core::{
    AlertSeverity, CameraStatus, HealthAlert, HealthWatcherStatus, LiveMetrics, VisionCheckSummary,
};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::info;

use crate::backend::PrinterPoll;
use crate::camera::{CameraHub, now_ms};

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

const HOT_NOZZLE_FLOOR_C: f64 = 150.0;
const HOTEND_FAN_TEMP_C: f64 = 60.0;
const NOZZLE_DRIFT_THRESHOLD_C: f64 = 15.0;
const BED_DRIFT_THRESHOLD_C: f64 = 12.0;

#[derive(Clone, Debug)]
pub struct VisionCheckConfig {
    /// OpenAI-compatible base URL (e.g. `http://127.0.0.1:8080` or `.../v1/chat/completions`).
    pub endpoint_url: String,
    /// Model identifier passed to `/v1/chat/completions`.
    pub model: String,
    /// Optional Bearer token read from a local key file.
    pub api_key: Option<String>,
    /// Periodic check cadence while actively printing.
    pub interval: Duration,
    /// Minimum print progress (%) before running automated checks (skips warmup/homing).
    pub min_progress: f64,
    /// Minimum model confidence (0.0..=1.0) required to raise a vision alert.
    pub min_confidence: f64,
    /// Consecutive critical checks required before auto-pause triggers.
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
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(format!(
                "vision check URL must start with http:// or https:// (got '{url}')"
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

/// Actions returned by [`HealthWatcher`] to `AppState` / `RunRecorder`.
#[derive(Clone, Debug, PartialEq)]
pub enum HealthAction {
    /// New or escalated alert to persist into the active run's `alerts.ndjson`.
    RecordAlert(HealthAlert),
    /// Opt-in critical auto-pause request for the active print job.
    AutoPause { alert_id: String, reason: String },
}

#[derive(Default)]
struct ConditionTimers {
    active_job_key: Option<(Option<u64>, String)>,
    print_started_mono: Option<Instant>,
    paused_hot_since: Option<Instant>,
    fan_stall_since: Option<Instant>,
    nozzle_drift_since: Option<Instant>,
    bed_drift_since: Option<Instant>,
    filament_empty_since: Option<Instant>,
    filament_tail_since: Option<Instant>,
    last_camera_frame_ms: Option<i64>,
    last_camera_advance_mono: Option<Instant>,
    last_metrics_packets: u64,
    last_metrics_advance_mono: Option<Instant>,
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
    consecutive_critical: u32,
}

struct WatcherInner {
    next_alert_seq: u64,
    active_alerts: BTreeMap<String, HealthAlert>,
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
        })
    }

    pub fn config(&self) -> &HealthWatchConfig {
        &self.config
    }

    pub async fn status(&self) -> HealthWatcherStatus {
        let guard = self.inner.lock().await;
        let mut active_alerts: Vec<HealthAlert> = guard.active_alerts.values().cloned().collect();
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

    pub async fn ack_alert(&self, alert_id: &str) -> Result<HealthAlert, String> {
        let mut guard = self.inner.lock().await;
        for alert in guard.active_alerts.values_mut() {
            if alert.id == alert_id {
                alert.acknowledged = true;
                return Ok(alert.clone());
            }
        }
        Err(format!("active alert '{alert_id}' not found"))
    }

    pub async fn evaluate_poll(
        &self,
        poll: &PrinterPoll,
        camera: &CameraStatus,
        metrics: Option<&LiveMetrics>,
    ) -> Vec<HealthAction> {
        self.evaluate_poll_at(poll, camera, metrics, now_ms(), Instant::now())
            .await
    }

    pub async fn evaluate_poll_at(
        &self,
        poll: &PrinterPoll,
        camera: &CameraStatus,
        metrics: Option<&LiveMetrics>,
        now_wall_ms: i64,
        now_mono: Instant,
    ) -> Vec<HealthAction> {
        let mut guard = self.inner.lock().await;
        evaluate_inner(
            &self.config,
            &mut guard,
            poll,
            camera,
            metrics,
            now_wall_ms,
            now_mono,
        )
    }

    /// Check whether a periodic vision health check is due right now for the
    /// current active print run.
    pub async fn should_run_periodic_vision(&self, poll: &PrinterPoll, now_mono: Instant) -> bool {
        let Some(vcfg) = &self.config.vision else {
            return false;
        };
        let state = poll.printer.normalized_state();
        if state != "PRINTING" {
            return false;
        }
        let progress = poll.job.as_ref().map_or(0.0, |j| j.progress);
        if progress < vcfg.min_progress || progress >= 99.0 {
            return false;
        }
        let guard = self.inner.lock().await;
        match guard.vision.last_check_mono {
            Some(prev) => now_mono.saturating_duration_since(prev) >= vcfg.interval,
            None => true,
        }
    }

    /// Reset per-run vision comparison state when no run is active.
    pub async fn clear_vision_run_state(&self) {
        let mut guard = self.inner.lock().await;
        guard.vision.prev_frame_run_id = None;
        guard.vision.prev_frame_jpeg = None;
        guard.vision.prev_frame_progress = None;
        guard.vision.prev_frame_z = None;
        guard.vision.consecutive_critical = 0;
        guard.active_alerts.remove("vision_anomaly");
    }

    /// Run a multimodal vision check against the live Buddy3D snapshot (and the
    /// previous check frame from the same run, when available).
    pub async fn run_vision_check(
        &self,
        camera: &CameraHub,
        poll: Option<&PrinterPoll>,
        active_run_id: Option<&str>,
    ) -> Result<(VisionCheckSummary, Vec<HealthAction>), String> {
        let vcfg = self.config.vision.as_ref().ok_or_else(|| {
            "vision health check is not configured (--vision-check-url)".to_owned()
        })?;

        let frame = camera
            .snapshot(Duration::from_secs(5))
            .await
            .map_err(|e| format!("camera snapshot unavailable: {e}"))?;

        let (prev_frame, prev_progress, prev_z) = {
            let mut guard = self.inner.lock().await;
            guard.vision.last_check_mono = Some(Instant::now());
            let same_run = active_run_id.is_some()
                && guard.vision.prev_frame_run_id.as_deref() == active_run_id;
            if !same_run {
                guard.vision.prev_frame_run_id = active_run_id.map(str::to_owned);
                guard.vision.prev_frame_jpeg = None;
                guard.vision.prev_frame_progress = None;
                guard.vision.prev_frame_z = None;
                guard.vision.consecutive_critical = 0;
            }
            (
                guard.vision.prev_frame_jpeg.clone(),
                guard.vision.prev_frame_progress,
                guard.vision.prev_frame_z,
            )
        };

        let current_progress = poll.and_then(|p| p.job.as_ref().map(|j| j.progress));
        let current_z = poll.and_then(|p| p.printer.axis_z);

        let payload = build_vision_request(
            vcfg,
            &frame.bytes,
            prev_frame.as_ref(),
            poll,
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
                let summary = VisionCheckSummary {
                    checked_at_ms,
                    status: "error".into(),
                    issue: "none".into(),
                    confidence: 0.0,
                    summary: "Vision check request failed".into(),
                    error: Some(err.to_string()),
                };
                self.inner.lock().await.vision.last_check = Some(summary.clone());
                return Err(format!("vision endpoint request failed: {err}"));
            }
        };
        let status_code = resp.status();
        let body_text = resp
            .text()
            .await
            .map_err(|e| format!("failed to read vision response: {e}"))?;
        if !status_code.is_success() {
            let err_msg = format!("vision endpoint HTTP {status_code}: {}", body_text.trim());
            let summary = VisionCheckSummary {
                checked_at_ms,
                status: "error".into(),
                issue: "none".into(),
                confidence: 0.0,
                summary: "Vision endpoint returned an error".into(),
                error: Some(err_msg.clone()),
            };
            self.inner.lock().await.vision.last_check = Some(summary);
            return Err(err_msg);
        }

        let parsed = parse_vision_completion(&body_text)?;
        let summary = VisionCheckSummary {
            checked_at_ms,
            status: parsed.status.clone(),
            issue: parsed.issue.clone(),
            confidence: parsed.confidence,
            summary: parsed.summary.clone(),
            error: None,
        };

        let mut actions = Vec::new();
        let mut guard = self.inner.lock().await;
        guard.vision.last_check = Some(summary.clone());
        // Update comparison frame only for active prints (bounded to one run).
        if let Some(run_id) = active_run_id {
            guard.vision.prev_frame_run_id = Some(run_id.to_owned());
            guard.vision.prev_frame_jpeg = Some(frame.bytes);
            guard.vision.prev_frame_progress = current_progress;
            guard.vision.prev_frame_z = current_z;
        }

        let is_printing = poll.is_some_and(|p| p.printer.normalized_state() == "PRINTING");
        if parsed.status == "ok" || parsed.confidence < vcfg.min_confidence {
            guard.vision.consecutive_critical = 0;
            guard.active_alerts.remove("vision_anomaly");
        } else {
            let severity = if parsed.status == "critical" {
                guard.vision.consecutive_critical =
                    guard.vision.consecutive_critical.saturating_add(1);
                AlertSeverity::Critical
            } else {
                guard.vision.consecutive_critical = 0;
                AlertSeverity::Warning
            };
            let msg = format!(
                "Vision check ({}, {:.0}%): {}",
                parsed.issue,
                parsed.confidence * 100.0,
                parsed.summary
            );
            let can_auto_pause = self.config.auto_pause_on_critical
                && is_printing
                && severity == AlertSeverity::Critical
                && guard.vision.consecutive_critical >= vcfg.confirm_count.max(1);
            upsert_alert(
                &mut guard,
                "vision_anomaly",
                severity,
                msg,
                Some("Inspect camera feed and pause print if failure is confirmed".into()),
                Some(parsed.confidence),
                now_ms(),
                can_auto_pause,
                &mut actions,
            );
        }

        info!(
            status = %summary.status,
            issue = %summary.issue,
            confidence = summary.confidence,
            "completed vision print-health check"
        );
        Ok((summary, actions))
    }
}

fn evaluate_inner(
    config: &HealthWatchConfig,
    guard: &mut WatcherInner,
    poll: &PrinterPoll,
    camera: &CameraStatus,
    metrics: Option<&LiveMetrics>,
    now_wall_ms: i64,
    now_mono: Instant,
) -> Vec<HealthAction> {
    let mut actions = Vec::new();
    let state = poll.printer.normalized_state();
    let is_active = poll.printer.is_active_print();
    let is_printing = state == "PRINTING";
    let job_key = poll.job.as_ref().map(|j| {
        (
            Some(j.id),
            j.display_name
                .clone()
                .or_else(|| j.file_name.clone())
                .unwrap_or_default(),
        )
    });

    if !is_active {
        if guard.timers.active_job_key.is_some() || guard.timers.print_started_mono.is_some() {
            guard.timers.active_job_key = None;
            guard.timers.reset_job_timers();
        }
        // Clear print-only alerts once the printer is no longer in an active state.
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
    } else {
        if guard.timers.active_job_key != job_key {
            guard.timers.active_job_key = job_key;
            guard.timers.reset_job_timers();
            guard.timers.print_started_mono = Some(now_mono);
            for kind in [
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
        } else if guard.timers.print_started_mono.is_none() {
            guard.timers.print_started_mono = Some(now_mono);
        }
    }

    // 1. Hotend fan stall check (applies even when idle/cooling if nozzle is hot!).
    let nozzle_hot_for_fan = poll
        .printer
        .temp_nozzle
        .is_some_and(|t| t >= HOTEND_FAN_TEMP_C)
        || poll
            .printer
            .target_nozzle
            .is_some_and(|t| t >= HOTEND_FAN_TEMP_C);
    let fan_stalled = nozzle_hot_for_fan && poll.printer.fan_hotend == Some(0);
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
            now_wall_ms,
            config.auto_pause_on_critical && is_printing,
            &mut actions,
        );
    } else if !fan_stalled {
        guard.active_alerts.remove("hotend_fan_stall");
    }

    if !is_active {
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
            now_wall_ms,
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
            now_wall_ms,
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
            now_wall_ms,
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
            now_wall_ms,
            false,
            &mut actions,
        );
    } else if !bed_drifting {
        guard.active_alerts.remove("bed_temp_drift");
    }

    // 5. Buddy UDP filament sensor checks (only when live fresh packets are arriving).
    let mut fresh_metrics = false;
    if let Some(m) = metrics {
        if m.packet_count > guard.timers.last_metrics_packets {
            guard.timers.last_metrics_packets = m.packet_count;
            guard.timers.last_metrics_advance_mono = Some(now_mono);
        }
        if m.packet_count > 0
            && guard
                .timers
                .last_metrics_advance_mono
                .is_some_and(|t| now_mono.saturating_duration_since(t) <= METRICS_FRESHNESS_WINDOW)
        {
            fresh_metrics = true;
        }
    }
    let filament_empty =
        is_printing && fresh_metrics && metrics.and_then(|m| m.filament_loaded) == Some(false);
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
            now_wall_ms,
            config.auto_pause_on_critical,
            &mut actions,
        );
    } else if !filament_empty {
        guard.active_alerts.remove("filament_empty");
    }

    let filament_tail = is_printing
        && fresh_metrics
        && metrics.and_then(|m| m.filament_loaded) == Some(true)
        && metrics.and_then(|m| m.side_filament_loaded) == Some(false);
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
            now_wall_ms,
            false,
            &mut actions,
        );
    } else if !filament_tail {
        guard.active_alerts.remove("filament_tail");
    }

    // 6. Camera feed stall check (uses monotonic time since last observed frame timestamp advance).
    if camera.configured {
        if camera.last_frame_at_ms != guard.timers.last_camera_frame_ms {
            guard.timers.last_camera_frame_ms = camera.last_frame_at_ms;
            if camera.last_frame_at_ms.is_some() {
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
                now_wall_ms,
                false,
                &mut actions,
            );
        } else {
            guard.active_alerts.remove("camera_stall");
        }
    } else {
        guard.active_alerts.remove("camera_stall");
    }

    // 7. Print progress / Z stall check during active layers.
    if is_printing && progress > 0.0 && progress < 99.0 {
        let cur_z = poll.printer.axis_z;
        let prog_moved = guard
            .timers
            .last_progress
            .is_none_or(|p| (progress - p).abs() >= 0.1);
        let z_moved = match (cur_z, guard.timers.last_z) {
            (Some(z), Some(prev)) => (z - prev).abs() >= 0.05,
            (Some(_), None) => true,
            _ => false,
        };
        if prog_moved || z_moved {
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
                now_wall_ms,
                false,
                &mut actions,
            );
        }
    } else {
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
    now_wall_ms: i64,
    request_auto_pause: bool,
    actions: &mut Vec<HealthAction>,
) {
    if let Some(existing) = guard.active_alerts.get_mut(kind) {
        let escalated = severity > existing.severity;
        existing.severity = existing.severity.max(severity);
        existing.message = message;
        existing.suggested_action = suggested_action;
        existing.updated_at_ms = now_wall_ms;
        existing.confidence = confidence;
        if escalated {
            existing.acknowledged = false;
            actions.push(HealthAction::RecordAlert(existing.clone()));
        }
        if request_auto_pause && !existing.auto_paused {
            existing.auto_paused = true;
            actions.push(HealthAction::AutoPause {
                alert_id: existing.id.clone(),
                reason: existing.message.clone(),
            });
        }
        return;
    }

    let id = format!("{kind}-{}", guard.next_alert_seq);
    guard.next_alert_seq += 1;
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
        auto_paused: request_auto_pause,
        confidence,
    };
    guard.active_alerts.insert(kind.to_owned(), alert.clone());
    actions.push(HealthAction::RecordAlert(alert));
    if request_auto_pause {
        actions.push(HealthAction::AutoPause {
            alert_id: id,
            reason: message,
        });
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

    let status = match raw.status.trim().to_ascii_lowercase().as_str() {
        "ok" => "ok".to_owned(),
        "warning" | "warn" => "warning".to_owned(),
        "critical" | "error" | "fail" | "failed" => "critical".to_owned(),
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
    (end >= start).then_some(&trimmed[start..=end])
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

        // Immediate ATTENTION warning, no paused_hot yet.
        let a1 = watcher.evaluate_poll_at(&poll, &cam, None, 1_000, t0).await;
        assert_eq!(a1.len(), 1);
        let st = watcher.status().await;
        assert_eq!(st.active_alerts.len(), 1);
        assert_eq!(st.active_alerts[0].kind, "attention_state");

        // After 61s still hot -> Critical paused_hot alert fires.
        let a2 = watcher
            .evaluate_poll_at(&poll, &cam, None, 62_000, t0 + Duration::from_secs(61))
            .await;
        assert!(a2.iter().any(|a| matches!(a, HealthAction::RecordAlert(al) if al.kind == "paused_hot" && al.severity == AlertSeverity::Critical)));

        // Cooling nozzle below 150C and returning to IDLE clears both alerts.
        poll.printer.state = "IDLE".into();
        poll.printer.temp_nozzle = Some(40.0);
        poll.printer.target_nozzle = Some(0.0);
        poll.job = None;
        let _ = watcher
            .evaluate_poll_at(&poll, &cam, None, 70_000, t0 + Duration::from_secs(70))
            .await;
        assert!(watcher.status().await.active_alerts.is_empty());
    }

    #[tokio::test]
    async fn hotend_fan_stall_and_filament_empty_request_auto_pause_only_when_opted_in() {
        let watcher = HealthWatcher::new(HealthWatchConfig {
            auto_pause_on_critical: true,
            fan_stall_timeout: Duration::from_secs(10),
            filament_empty_timeout: Duration::from_secs(5),
            ..Default::default()
        })
        .unwrap();
        let cam = CameraStatus::default();
        let t0 = Instant::now();

        let mut poll = sample_poll("PRINTING", 20.0);
        poll.printer.fan_hotend = Some(0);
        let metrics = LiveMetrics {
            configured: true,
            packet_count: 10,
            filament_loaded: Some(false),
            side_filament_loaded: Some(false),
            ..Default::default()
        };

        // Initial tick starts timers without firing prematurely.
        let a0 = watcher
            .evaluate_poll_at(&poll, &cam, Some(&metrics), 1_000, t0)
            .await;
        assert!(a0.is_empty());

        // At +6s: filament_empty fires + requests auto-pause once.
        let a1 = watcher
            .evaluate_poll_at(
                &poll,
                &cam,
                Some(&metrics),
                7_000,
                t0 + Duration::from_secs(6),
            )
            .await;
        assert!(
            a1.iter()
                .any(|a| matches!(a, HealthAction::AutoPause { .. }))
        );

        // At +11s: hotend_fan_stall fires too.
        let a2 = watcher
            .evaluate_poll_at(
                &poll,
                &cam,
                Some(&metrics),
                12_000,
                t0 + Duration::from_secs(11),
            )
            .await;
        assert!(
            a2.iter().any(
                |a| matches!(a, HealthAction::RecordAlert(al) if al.kind == "hotend_fan_stall")
            )
        );

        // Acknowledging an alert marks it acknowledged without dropping it while fault persists.
        let fan_id = watcher
            .status()
            .await
            .active_alerts
            .into_iter()
            .find(|a| a.kind == "hotend_fan_stall")
            .unwrap()
            .id;
        let acked = watcher.ack_alert(&fan_id).await.unwrap();
        assert!(acked.acknowledged);
    }

    #[tokio::test]
    async fn nozzle_drift_skips_warmup_and_camera_stall_tracks_monotonic_elapsed() {
        let watcher = HealthWatcher::new(HealthWatchConfig {
            nozzle_drift_timeout: Duration::from_secs(20),
            camera_stall_timeout: Duration::from_secs(15),
            ..Default::default()
        })
        .unwrap();
        let t0 = Instant::now();

        // Warmup (progress == 0%) with cold nozzle must NOT trigger nozzle_temp_drift.
        let mut warmup = sample_poll("PRINTING", 0.0);
        warmup.printer.temp_nozzle = Some(120.0);
        warmup.printer.target_nozzle = Some(220.0);
        let cam = CameraStatus {
            configured: true,
            streaming: true,
            last_frame_at_ms: Some(1_000),
            last_frame_bytes: Some(1024),
            last_error: None,
        };
        let _ = watcher
            .evaluate_poll_at(&warmup, &cam, None, 1_000, t0)
            .await;
        let _ = watcher
            .evaluate_poll_at(&warmup, &cam, None, 30_000, t0 + Duration::from_secs(25))
            .await;
        let alerts = watcher.status().await.active_alerts;
        assert!(!alerts.iter().any(|a| a.kind == "nozzle_temp_drift"));
        assert!(
            alerts.iter().any(|a| a.kind == "camera_stall"),
            "stalled camera frame timestamp over 25s should raise camera_stall"
        );
    }

    #[test]
    fn parses_plain_and_fenced_vision_json_completions() {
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
        assert!((parsed.confidence - 0.92).abs() < 1e-6);
        assert!(parsed.summary.contains("Nozzle moved up"));
    }
}
