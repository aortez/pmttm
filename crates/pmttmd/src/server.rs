use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use pmttm_core::{
    ActionResponse, AddNoteRequest, ErrorResponse, FileListResponse, HealthResponse,
    InspectBedRequest, PrinterStatus, RunDetailResponse, RunListResponse, RunMetadata, SafetyState,
    SafetyUpdateRequest, StartPrintRequest, StatusResponse, StorageInfo, TelemetryResponse,
    UploadResponse,
};
use serde::Deserialize;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _, SeekFrom};
use tokio::sync::{RwLock, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_stream::wrappers::ReceiverStream;
use tower_http::trace::TraceLayer;
use tracing::warn;

use crate::backend::{BackendError, PrinterBackend, PrinterPoll};
use crate::camera::{CameraHub, now_ms};
use crate::health::{
    HealthAction, HealthPollContext, HealthWatchConfig, HealthWatcher, VisionCheckContext,
    VisionCheckError,
};
use crate::metrics::MetricsHub;
use crate::recorder::{INSPECT_BED_FILENAME, RunRecorder};

const BED_CLEAR_TTL_MS: i64 = 15 * 60 * 1000;
const MAX_UPLOAD_BYTES: usize = pmttm_core::MAX_UPLOAD_BYTES as usize;
/// Maximum age of the latest successful printer poll considered fresh enough
/// for automated vision intervention.
const FRESH_POLL_MAX_AGE_MS: i64 = 15_000;

pub struct AppState {
    pub backend: Arc<dyn PrinterBackend>,
    pub camera: Arc<CameraHub>,
    pub metrics: Arc<MetricsHub>,
    pub health: Arc<HealthWatcher>,
    pub recorder: Arc<RunRecorder>,
    pub safety: RwLock<SafetyState>,
    pub latest: RwLock<CachedPoll>,
    shutdown_tx: watch::Sender<bool>,
}

#[derive(Clone, Default)]
pub struct CachedPoll {
    pub timestamp_ms: i64,
    pub reachable: bool,
    pub last_error: Option<String>,
    pub poll: Option<PrinterPoll>,
    pub suppressed_utility: bool,
}

impl AppState {
    pub fn new(
        backend: Arc<dyn PrinterBackend>,
        camera: Arc<CameraHub>,
        recorder: Arc<RunRecorder>,
    ) -> Arc<Self> {
        Self::with_metrics(backend, camera, recorder, MetricsHub::disabled())
    }

    pub fn with_metrics(
        backend: Arc<dyn PrinterBackend>,
        camera: Arc<CameraHub>,
        recorder: Arc<RunRecorder>,
        metrics: Arc<MetricsHub>,
    ) -> Arc<Self> {
        let health = Arc::new(
            HealthWatcher::new(HealthWatchConfig::default()).expect("default health watcher"),
        );
        Self::with_all(backend, camera, recorder, metrics, health)
    }

    pub fn with_all(
        backend: Arc<dyn PrinterBackend>,
        camera: Arc<CameraHub>,
        recorder: Arc<RunRecorder>,
        metrics: Arc<MetricsHub>,
        health: Arc<HealthWatcher>,
    ) -> Arc<Self> {
        let (shutdown_tx, _) = watch::channel(false);
        Arc::new(Self {
            backend,
            camera,
            metrics,
            health,
            recorder,
            safety: RwLock::new(SafetyState::default()),
            latest: RwLock::new(CachedPoll::default()),
            shutdown_tx,
        })
    }

    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    pub fn trigger_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub async fn refresh_poll(self: &Arc<Self>) -> Result<PrinterPoll, BackendError> {
        let now = now_ms();
        match self.backend.poll().await {
            Ok(poll) => {
                let rec_state = self.recorder.on_poll(&poll, &self.camera).await;
                let cam_status = self.camera.status().await;
                let filament = self.metrics.filament_freshness();
                let actions = self
                    .health
                    .evaluate_poll(&HealthPollContext {
                        poll: &poll,
                        camera: &cam_status,
                        filament: filament.as_ref(),
                        active_run_id: rec_state.active_run_id.as_deref(),
                        suppressed_utility: rec_state.suppressed_utility,
                    })
                    .await;
                {
                    let mut guard = self.latest.write().await;
                    guard.timestamp_ms = now;
                    guard.reachable = true;
                    guard.last_error = None;
                    guard.poll = Some(poll.clone());
                    guard.suppressed_utility = rec_state.suppressed_utility;
                }
                self.apply_health_actions(actions).await;
                Ok(poll)
            }
            Err(err) => {
                warn!(error = %err, "printer poll failed");
                let mut guard = self.latest.write().await;
                guard.timestamp_ms = now;
                guard.reachable = false;
                guard.last_error = Some(err.to_string());
                Err(err)
            }
        }
    }

    pub async fn apply_health_actions(self: &Arc<Self>, actions: Vec<HealthAction>) {
        for action in actions {
            match action {
                HealthAction::RecordAlert { run_id, alert } => {
                    warn!(
                        alert_id = %alert.id,
                        kind = %alert.kind,
                        severity = ?alert.severity,
                        message = %alert.message,
                        "print health alert raised"
                    );
                    self.recorder
                        .record_alert_for_run(run_id.as_deref(), &alert)
                        .await;
                }
                HealthAction::AutoPause {
                    alert_id,
                    identity,
                    reason,
                } => {
                    // Re-verify live generation, reachability, freshness, utility
                    // exclusion, active run ID, and job ID before touching the printer.
                    let gen_matches = self.health.current_generation().await == identity.generation;
                    let cached = self.latest.read().await.clone();
                    let poll_fresh = cached.reachable
                        && now_ms().saturating_sub(cached.timestamp_ms) <= FRESH_POLL_MAX_AGE_MS
                        && !cached.suppressed_utility;
                    let live_job_id = cached
                        .poll
                        .as_ref()
                        .filter(|p| p.printer.normalized_state() == "PRINTING")
                        .and_then(|p| p.job.as_ref().map(|j| j.id));
                    let job_matches = identity.job_id.is_some() && live_job_id == identity.job_id;
                    let active_run_id = self.recorder.active_summary().await.map(|r| r.run_id);
                    let run_matches = match (&identity.run_id, &active_run_id) {
                        (Some(expected), Some(actual)) => expected == actual,
                        (Some(_), None) => false,
                        (None, _) => true,
                    };

                    if !(gen_matches && poll_fresh && job_matches && run_matches) {
                        self.health
                            .mark_auto_pause_failed(&alert_id, Instant::now())
                            .await;
                        continue;
                    }

                    let job_id = live_job_id.expect("verified job_id");
                    match self.backend.pause_job(job_id).await {
                        Ok(()) => {
                            warn!(
                                job_id,
                                alert_id = %alert_id,
                                reason = %reason,
                                "auto-paused active print on critical health alert"
                            );
                            if let Some((run_id, updated)) = self
                                .health
                                .mark_auto_pause_succeeded(&alert_id, now_ms())
                                .await
                            {
                                self.recorder
                                    .record_alert_for_run(run_id.as_deref(), &updated)
                                    .await;
                            }
                            if let Some(run_id) = active_run_id.as_deref() {
                                let _ = self
                                    .recorder
                                    .add_note(
                                        run_id,
                                        AddNoteRequest {
                                            author: Some("pmttm-health".into()),
                                            text: format!(
                                                "Auto-paused print ({alert_id}): {reason}"
                                            ),
                                            outcome: None,
                                            rating: None,
                                        },
                                    )
                                    .await;
                            }
                            // Reconcile cached printer state with a fresh poll.
                            let _ = Box::pin(self.refresh_poll()).await;
                        }
                        Err(err) => {
                            warn!(
                                job_id,
                                alert_id = %alert_id,
                                error = %err,
                                "auto-pause on critical health alert failed; will retry after backoff"
                            );
                            self.health
                                .mark_auto_pause_failed(&alert_id, Instant::now())
                                .await;
                        }
                    }
                }
            }
        }
    }

    pub fn spawn_vision_watcher(self: Arc<Self>) -> JoinHandle<()> {
        let mut shutdown_rx = self.subscribe_shutdown();
        tokio::spawn(async move {
            if self.health.config().vision.is_none() {
                return;
            }
            let mut ticker = tokio::time::interval(Duration::from_secs(5));
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = ticker.tick() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        let cached = self.latest.read().await.clone();
                        let fresh = cached.reachable
                            && now_ms().saturating_sub(cached.timestamp_ms) <= FRESH_POLL_MAX_AGE_MS;
                        if !fresh || cached.suppressed_utility {
                            continue;
                        }
                        let Some(poll) = cached.poll else { continue };
                        if !self
                            .health
                            .should_run_periodic_vision(&poll, cached.suppressed_utility, Instant::now())
                            .await
                        {
                            continue;
                        }
                        let run_id = self
                            .recorder
                            .active_summary()
                            .await
                            .map(|r| r.run_id);
                        let vctx = VisionCheckContext {
                            poll: Some(&poll),
                            poll_reachable_and_fresh: fresh,
                            active_run_id: run_id.as_deref(),
                            suppressed_utility: cached.suppressed_utility,
                            manual: false,
                        };
                        let res = tokio::select! {
                            _ = shutdown_rx.changed() => break,
                            out = self.health.run_vision_check(&self.camera, &vctx) => out,
                        };
                        match res {
                            Ok((_summary, actions)) => {
                                self.apply_health_actions(actions).await;
                            }
                            Err(VisionCheckError::Busy(_) | VisionCheckError::StaleRun(_)) => {}
                            Err(err) => {
                                warn!(error = %err, "periodic vision health check failed");
                            }
                        }
                    }
                }
            }
        })
    }

    pub fn spawn_poller(self: Arc<Self>, interval: Duration) -> JoinHandle<()> {
        let mut shutdown_rx = self.subscribe_shutdown();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                if *shutdown_rx.borrow() {
                    break;
                }
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    _ = ticker.tick() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        let _ = self.refresh_poll().await;
                    }
                }
            }
        })
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(get_health))
        .route("/api/v1/status", get(get_status))
        .route("/api/v1/files", get(get_files))
        .route("/api/v1/files/thumbnail", get(get_thumbnail))
        .route(
            "/api/v1/files/upload",
            post(post_upload).layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES)),
        )
        .route("/api/v1/safety", post(post_safety))
        .route("/api/v1/print/start", post(post_start_print))
        .route("/api/v1/inspect-bed", post(post_inspect_bed))
        .route("/api/v1/job/pause", post(post_pause))
        .route("/api/v1/job/resume", post(post_resume))
        .route("/api/v1/job/stop", post(post_stop))
        .route("/api/v1/camera/snapshot.jpg", get(get_snapshot))
        .route("/api/v1/camera/mjpeg", get(get_mjpeg))
        .route("/api/v1/runs", get(get_runs))
        .route("/api/v1/runs/{id}", get(get_run))
        .route("/api/v1/runs/{id}/telemetry", get(get_run_telemetry))
        .route("/api/v1/runs/{id}/frames/{frame}", get(get_run_frame))
        .route("/api/v1/runs/{id}/timelapse.mp4", get(get_run_timelapse))
        .route("/api/v1/runs/{id}/video/{segment}", get(get_run_video))
        .route("/api/v1/runs/{id}/notes", post(post_run_note))
        .route("/api/v1/alerts/{id}/ack", post(post_ack_alert))
        .route("/api/v1/health-check", post(post_health_check))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

fn api_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(ErrorResponse { error: msg.into() })).into_response()
}

fn backend_error_response(err: BackendError) -> Response {
    match err {
        BackendError::InvalidPath(m) => api_error(StatusCode::BAD_REQUEST, m),
        BackendError::NotFound(m) => api_error(StatusCode::NOT_FOUND, m),
        BackendError::Conflict(m) => api_error(StatusCode::CONFLICT, m),
        BackendError::Api { status, message } => api_error(status, message),
        BackendError::Http(e) => api_error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

async fn get_health(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    let latest = state.latest.read().await;
    let active_run_id = state.recorder.active_summary().await.map(|r| r.run_id);
    Json(HealthResponse {
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        backend: state.backend.kind().into(),
        printer_reachable: latest.reachable,
        camera_streaming: state.camera.is_streaming(),
        active_run_id,
    })
}

async fn get_status(State(state): State<Arc<AppState>>) -> Json<StatusResponse> {
    // If no poll has happened yet, attempt one inline so the very first request has live data.
    if state.latest.read().await.timestamp_ms == 0 {
        let _ = state.refresh_poll().await;
    }
    let latest = state.latest.read().await.clone();
    let camera = state.camera.status().await;
    let recording = state.recorder.active_summary().await;
    let safety = state.safety.read().await.clone();
    let (mut printer, job, storage) = match latest.poll {
        Some(p) => (p.printer, p.job, p.storage),
        None => (
            PrinterStatus {
                state: "OFFLINE".into(),
                ..Default::default()
            },
            None,
            StorageInfo::default(),
        ),
    };
    let (mx, my) = state.metrics.fresh_xy(now_ms());
    if let Some(x) = mx {
        printer.axis_x = Some(x);
    }
    if let Some(y) = my {
        printer.axis_y = Some(y);
    }
    Json(StatusResponse {
        timestamp_ms: latest.timestamp_ms,
        backend: state.backend.kind().into(),
        printer_reachable: latest.reachable,
        last_printer_error: latest.last_error,
        printer,
        job,
        storage,
        camera,
        recording,
        safety,
        metrics: state.metrics.snapshot(),
        health: Some(state.health.status().await),
    })
}

#[derive(Deserialize)]
struct FilesQuery {
    path: Option<String>,
}

async fn get_files(State(state): State<Arc<AppState>>, Query(q): Query<FilesQuery>) -> Response {
    match state.backend.list_files(q.path.as_deref()).await {
        Ok(files) => Json(FileListResponse {
            storage: "usb".into(),
            path: q.path.unwrap_or_default(),
            files,
        })
        .into_response(),
        Err(err) => backend_error_response(err),
    }
}

async fn get_thumbnail(
    State(state): State<Arc<AppState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let Some(path) = params.get("path") else {
        return api_error(StatusCode::BAD_REQUEST, "missing query param 'path'");
    };
    match state.backend.thumbnail(path).await {
        Ok((bytes, ct)) => ([(header::CONTENT_TYPE, ct)], bytes).into_response(),
        Err(err) => backend_error_response(err),
    }
}

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
    #[serde(default = "default_true")]
    overwrite: bool,
}

fn default_true() -> bool {
    true
}

async fn post_upload(
    State(state): State<Arc<AppState>>,
    Query(q): Query<UploadQuery>,
    body: Bytes,
) -> Response {
    if body.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "upload body is empty");
    }
    let len = body.len();
    match state.backend.upload_file(&q.name, body, q.overwrite).await {
        Ok(remote_path) => Json(UploadResponse {
            ok: true,
            remote_path,
            bytes: len,
        })
        .into_response(),
        Err(err) => backend_error_response(err),
    }
}

async fn post_safety(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SafetyUpdateRequest>,
) -> Json<SafetyState> {
    let mut safety = state.safety.write().await;
    if let Some(armed) = req.armed {
        safety.armed = armed;
    }
    if let Some(bed_clear) = req.bed_clear {
        safety.bed_clear_confirmed_at_ms = if bed_clear { Some(now_ms()) } else { None };
    }
    Json(safety.clone())
}

async fn post_start_print(
    State(state): State<Arc<AppState>>,
    Json(req): Json<StartPrintRequest>,
) -> Response {
    let now = now_ms();
    {
        let safety = state.safety.read().await;
        if !safety.armed {
            return api_error(
                StatusCode::FORBIDDEN,
                "printer is disarmed; arm safety via POST /api/v1/safety before starting a print",
            );
        }
        let recent_confirm = safety
            .bed_clear_confirmed_at_ms
            .is_some_and(|ts| now.saturating_sub(ts) <= BED_CLEAR_TTL_MS);
        if !req.bed_clear && !recent_confirm {
            return api_error(
                StatusCode::CONFLICT,
                "bed clear confirmation required (pass bed_clear=true or confirm via /api/v1/safety)",
            );
        }
    }

    let poll = match state.refresh_poll().await {
        Ok(p) => p,
        Err(err) => return backend_error_response(err),
    };
    if !poll.printer.is_ready_to_start() {
        return api_error(
            StatusCode::CONFLICT,
            format!(
                "printer state is {}; must be IDLE, FINISHED, or STOPPED to start a print",
                poll.printer.normalized_state()
            ),
        );
    }

    if let Err(err) = state.backend.start_print(&req.path).await {
        return backend_error_response(err);
    }

    // Consume bed-clear confirmation so a later job requires fresh confirmation.
    state.safety.write().await.bed_clear_confirmed_at_ms = None;
    let _ = state.refresh_poll().await;

    Json(ActionResponse {
        ok: true,
        message: format!("started print '{}'", req.path),
    })
    .into_response()
}

/// Build a zero-heat, zero-extrusion G-code file that parks the gantry at the
/// rear-right corner out of the Buddy3D camera sightline without probing Z.
pub fn build_inspect_bed_gcode(
    current_z: Option<f64>,
    target_z: Option<f64>,
    model: Option<&str>,
    nozzle_diameter: Option<f64>,
) -> String {
    let mut lines = vec![
        "; pmttm zero-heat bed inspection move (no heaters, no extrusion, no Z probe)".to_owned(),
        "M17 ; enable steppers".to_owned(),
    ];
    let nozzle = nozzle_diameter
        .filter(|d| d.is_finite() && *d > 0.0 && *d <= 2.0)
        .unwrap_or(0.4);
    let model_name = model.unwrap_or("COREONE").trim();
    if !model_name.is_empty() && !model_name.contains(['"', '\r', '\n']) {
        // Full Prusa Buddy compatibility header avoids the "G-code isn't fully
        // compatible" ATTENTION dialog on CORE One / Input Shaper printers.
        lines.push(format!("M862.1 P{nozzle:.1} A0 F1 ; nozzle check"));
        lines.push(format!("M862.3 P \"{model_name}\" ; printer model check"));
        lines.push("M862.5 P2 ; g-code level check".to_owned());
        lines.push("M862.6 P\"Input shaper\" ; FW feature check".to_owned());
    }
    lines.push("G90 ; absolute positioning".to_owned());
    lines.push("G28 X Y ; sensorless X/Y home only (never probes Z onto plate)".to_owned());
    lines.push("G0 X240 Y210 F6000 ; park toolhead at rear-right out of camera view".to_owned());

    // Only command Z when it strictly increases nozzle-to-bed clearance.
    if let (Some(cur_z), Some(req_z)) = (current_z, target_z)
        && cur_z.is_finite()
        && req_z.is_finite()
    {
        let clamped_z = req_z.clamp(0.0, 200.0);
        if clamped_z > cur_z + 1.0 {
            lines.push(format!(
                "G0 Z{clamped_z:.1} F1200 ; increase nozzle-to-bed clearance"
            ));
        }
    }
    lines.push("M400 ; wait for moves to complete".to_owned());
    lines.push("M84 ; disable motors (satisfies Buddy file-completeness check)".to_owned());
    lines.join("\n") + "\n"
}

async fn post_inspect_bed(
    State(state): State<Arc<AppState>>,
    body: Option<Json<InspectBedRequest>>,
) -> Response {
    if !state.safety.read().await.armed {
        return api_error(
            StatusCode::FORBIDDEN,
            "printer is disarmed; arm safety via POST /api/v1/safety before running inspect-bed",
        );
    }

    let req = body.map(|Json(r)| r).unwrap_or_default();
    let poll = match state.refresh_poll().await {
        Ok(p) => p,
        Err(err) => return backend_error_response(err),
    };
    if !poll.printer.is_ready_to_start() {
        return api_error(
            StatusCode::CONFLICT,
            format!(
                "printer state is {}; must be IDLE, FINISHED, or STOPPED to run inspect-bed",
                poll.printer.normalized_state()
            ),
        );
    }

    let gcode = build_inspect_bed_gcode(
        poll.printer.axis_z,
        req.target_z,
        req.model.as_deref(),
        poll.printer.nozzle_diameter,
    );
    let remote_path = match state
        .backend
        .upload_file(INSPECT_BED_FILENAME, Bytes::from(gcode), true)
        .await
    {
        Ok(path) => path,
        Err(err) => return backend_error_response(err),
    };

    state
        .recorder
        .suppress_utility_job(&remote_path, Duration::from_secs(120))
        .await;

    if let Err(err) = state.backend.start_print(&remote_path).await {
        return backend_error_response(err);
    }
    let _ = state.refresh_poll().await;

    Json(ActionResponse {
        ok: true,
        message: format!("started zero-heat bed inspection ({remote_path})"),
    })
    .into_response()
}

async fn active_job_id(state: &Arc<AppState>) -> Result<u64, Response> {
    let poll = state.refresh_poll().await.map_err(backend_error_response)?;
    poll.job
        .map(|j| j.id)
        .ok_or_else(|| api_error(StatusCode::CONFLICT, "no active print job"))
}

async fn post_pause(State(state): State<Arc<AppState>>) -> Response {
    let job_id = match active_job_id(&state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match state.backend.pause_job(job_id).await {
        Ok(()) => {
            let _ = state.refresh_poll().await;
            Json(ActionResponse {
                ok: true,
                message: format!("paused job {job_id}"),
            })
            .into_response()
        }
        Err(err) => backend_error_response(err),
    }
}

async fn post_resume(State(state): State<Arc<AppState>>) -> Response {
    if !state.safety.read().await.armed {
        return api_error(
            StatusCode::FORBIDDEN,
            "printer is disarmed; arm safety before resuming a print",
        );
    }
    let job_id = match active_job_id(&state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match state.backend.resume_job(job_id).await {
        Ok(()) => {
            let _ = state.refresh_poll().await;
            Json(ActionResponse {
                ok: true,
                message: format!("resumed job {job_id}"),
            })
            .into_response()
        }
        Err(err) => backend_error_response(err),
    }
}

async fn post_stop(State(state): State<Arc<AppState>>) -> Response {
    let job_id = match active_job_id(&state).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match state.backend.stop_job(job_id).await {
        Ok(()) => {
            let _ = state.refresh_poll().await;
            Json(ActionResponse {
                ok: true,
                message: format!("stopped job {job_id}"),
            })
            .into_response()
        }
        Err(err) => backend_error_response(err),
    }
}

async fn get_snapshot(State(state): State<Arc<AppState>>) -> Response {
    match state.camera.snapshot(Duration::from_secs(8)).await {
        Ok(frame) => {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, "image/jpeg".parse().unwrap());
            headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
            (headers, frame.bytes).into_response()
        }
        Err(msg) => api_error(StatusCode::SERVICE_UNAVAILABLE, msg),
    }
}

async fn get_mjpeg(State(state): State<Arc<AppState>>) -> Response {
    let mut rx = state.camera.subscribe();
    let mut shutdown_rx = state.subscribe_shutdown();
    let camera = Arc::clone(&state.camera);
    let (tx, stream_rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);

    tokio::spawn(async move {
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let frame = tokio::select! {
                _ = shutdown_rx.changed() => break,
                res = rx.recv() => match res {
                    Ok(frame) => frame,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
            };
            camera.touch_demand();
            let header_part = format!(
                "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                frame.bytes.len()
            );
            let mut buf = Vec::with_capacity(header_part.len() + frame.bytes.len() + 2);
            buf.extend_from_slice(header_part.as_bytes());
            buf.extend_from_slice(&frame.bytes);
            buf.extend_from_slice(b"\r\n");
            if tx.send(Ok(Bytes::from(buf))).await.is_err() {
                break;
            }
        }
    });

    let body = Body::from_stream(ReceiverStream::new(stream_rx));
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        "multipart/x-mixed-replace; boundary=frame".parse().unwrap(),
    );
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    (headers, body).into_response()
}

async fn get_runs(State(state): State<Arc<AppState>>) -> Json<RunListResponse> {
    Json(RunListResponse {
        runs: state.recorder.list_runs(),
    })
}

async fn get_run(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.recorder.get_run(&id) {
        Ok(detail) => Json::<RunDetailResponse>(detail).into_response(),
        Err(msg) => api_error(StatusCode::NOT_FOUND, msg),
    }
}

async fn get_run_telemetry(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.recorder.get_telemetry(&id) {
        Ok(points) => Json(TelemetryResponse { run_id: id, points }).into_response(),
        Err(msg) => api_error(StatusCode::NOT_FOUND, msg),
    }
}

async fn get_run_frame(
    State(state): State<Arc<AppState>>,
    Path((id, frame)): Path<(String, String)>,
) -> Response {
    let path = match state.recorder.frame_path(&id, &frame) {
        Ok(p) => p,
        Err(msg) => return api_error(StatusCode::NOT_FOUND, msg),
    };
    match tokio::fs::read(path).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response(),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_run_timelapse(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    let path = match state.recorder.timelapse_path(&id) {
        Ok(p) => p,
        Err(msg) => return api_error(StatusCode::NOT_FOUND, msg),
    };
    match tokio::fs::read(path).await {
        Ok(bytes) => ([(header::CONTENT_TYPE, "video/mp4")], bytes).into_response(),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn get_run_video(
    State(state): State<Arc<AppState>>,
    Path((id, segment)): Path<(String, String)>,
    req_headers: HeaderMap,
) -> Response {
    let path = match state.recorder.video_segment_path(&id, &segment) {
        Ok(p) => p,
        Err(msg) => return api_error(StatusCode::NOT_FOUND, msg),
    };
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let total_len = match file.metadata().await {
        Ok(m) => m.len(),
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let mut status = StatusCode::OK;
    let mut start = 0u64;
    let mut remaining = total_len;
    let mut content_range: Option<String> = None;

    if let Some(raw_range) = req_headers.get(header::RANGE) {
        let Ok(range_str) = raw_range.to_str() else {
            return unsatisfiable_range(total_len);
        };
        match parse_single_byte_range(range_str, total_len) {
            Some((range_start, range_end)) => {
                start = range_start;
                remaining = range_end - range_start + 1;
                status = StatusCode::PARTIAL_CONTENT;
                content_range = Some(format!("bytes {range_start}-{range_end}/{total_len}"));
            }
            None => return unsatisfiable_range(total_len),
        }
    }

    if start > 0
        && let Err(e) = file.seek(SeekFrom::Start(start)).await
    {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let mut shutdown_rx = state.subscribe_shutdown();
    let (tx, stream_rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        let mut left = remaining;
        while left > 0 {
            if *shutdown_rx.borrow() {
                break;
            }
            let to_read = (buf.len() as u64).min(left) as usize;
            let read_res = tokio::select! {
                _ = shutdown_rx.changed() => break,
                res = file.read(&mut buf[..to_read]) => res,
            };
            match read_res {
                Ok(0) => break,
                Ok(n) => {
                    left = left.saturating_sub(n as u64);
                    if tx
                        .send(Ok(Bytes::copy_from_slice(&buf[..n])))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err)).await;
                    break;
                }
            }
        }
    });

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, "video/mp4".parse().unwrap());
    headers.insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    if let Ok(val) = remaining.to_string().parse() {
        headers.insert(header::CONTENT_LENGTH, val);
    }
    if let Some(cr) = content_range
        && let Ok(val) = cr.parse()
    {
        headers.insert(header::CONTENT_RANGE, val);
    }
    (
        status,
        headers,
        Body::from_stream(ReceiverStream::new(stream_rx)),
    )
        .into_response()
}

fn unsatisfiable_range(total_len: u64) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
    if let Ok(val) = format!("bytes */{total_len}").parse() {
        headers.insert(header::CONTENT_RANGE, val);
    }
    (StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response()
}

fn parse_single_byte_range(raw: &str, total_len: u64) -> Option<(u64, u64)> {
    if total_len == 0 {
        return None;
    }
    let spec = raw.trim().strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        let suffix: u64 = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total_len.saturating_sub(suffix);
        return Some((start, total_len - 1));
    }
    let start: u64 = start_s.parse().ok()?;
    if start >= total_len {
        return None;
    }
    let end = if end_s.is_empty() {
        total_len - 1
    } else {
        end_s.parse::<u64>().ok()?.min(total_len - 1)
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

async fn post_run_note(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<AddNoteRequest>,
) -> Response {
    match state.recorder.add_note(&id, req).await {
        Ok(meta) => Json::<RunMetadata>(meta).into_response(),
        Err(msg) => {
            let status = if msg.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            api_error(status, msg)
        }
    }
}

async fn post_ack_alert(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> Response {
    match state.health.ack_alert(&id).await {
        Ok((run_id, alert)) => {
            state
                .recorder
                .record_alert_for_run(run_id.as_deref(), &alert)
                .await;
            Json(ActionResponse {
                ok: true,
                message: format!("acknowledged alert {}", alert.id),
            })
            .into_response()
        }
        Err(msg) => api_error(StatusCode::NOT_FOUND, msg),
    }
}

async fn post_health_check(State(state): State<Arc<AppState>>) -> Response {
    if state.health.config().vision.is_none() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "vision health check is not configured (set --vision-check-url and --vision-check-model)",
        );
    }
    let cached = state.latest.read().await.clone();
    let fresh =
        cached.reachable && now_ms().saturating_sub(cached.timestamp_ms) <= FRESH_POLL_MAX_AGE_MS;
    let run_id = state.recorder.active_summary().await.map(|r| r.run_id);
    let vctx = VisionCheckContext {
        poll: cached.poll.as_ref(),
        poll_reachable_and_fresh: fresh,
        active_run_id: run_id.as_deref(),
        suppressed_utility: cached.suppressed_utility,
        manual: true,
    };
    match state.health.run_vision_check(&state.camera, &vctx).await {
        Ok((summary, actions)) => {
            state.apply_health_actions(actions).await;
            Json(summary).into_response()
        }
        Err(VisionCheckError::NotConfigured(msg)) => api_error(StatusCode::BAD_REQUEST, msg),
        Err(VisionCheckError::Busy(msg) | VisionCheckError::StaleRun(msg)) => {
            api_error(StatusCode::CONFLICT, msg)
        }
        Err(VisionCheckError::Unavailable(msg)) => api_error(StatusCode::SERVICE_UNAVAILABLE, msg),
    }
}
