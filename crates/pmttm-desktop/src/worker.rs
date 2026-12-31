//! Background Tokio worker talking to `pmttmd` over HTTP so the egui UI thread
//! never blocks on network calls or JPEG/PNG decoding.
//!
//! Periodic updates (`LiveFrame`, `Status`, `Runs`) are delivered through
//! single-slot latest-value mailboxes rather than an unbounded channel, and
//! live camera polling pauses automatically whenever the UI stops painting
//! (e.g. minimized, occluded, or on another workspace).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use eframe::egui::Context;
use pmttm_core::{
    AddNoteRequest, FileListResponse, InspectBedRequest, MAX_UPLOAD_BYTES, PmttmClient,
    RunDetailResponse, RunMetadata, SafetyUpdateRequest, SliceRequest, StartPrintRequest,
    StatusResponse, TelemetryPoint, is_3mf_with_slicer_config, slice_model_with_cancel,
};
use tokio::sync::watch;

static SLICE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Pause live camera polling when the UI hasn't painted for this long.
const UI_IDLE_CAMERA_PAUSE_MS: i64 = 3_000;
/// Pause periodic status/runs polling when the UI hasn't painted for this long.
const UI_IDLE_POLL_PAUSE_MS: i64 = 15_000;
/// Bounded queue capacity for discrete request/response events.
const DISCRETE_EVENT_QUEUE_CAP: usize = 64;

#[derive(Debug)]
pub enum UiCommand {
    RefreshAll,
    RefreshFiles,
    RefreshRuns,
    OpenReview(String),
    LoadRun(String),
    LoadRunFrame {
        run_id: String,
        frame_name: String,
    },
    FetchThumbnail(String),
    SetSafety(SafetyUpdateRequest),
    StartPrint {
        path: String,
        bed_clear: bool,
    },
    InspectBed,
    Pause,
    Resume,
    Stop,
    UploadFile {
        local_path: PathBuf,
        remote_name: String,
    },
    SliceAndUpload {
        model_path: PathBuf,
        slicer_bin: Option<PathBuf>,
        config_paths: Vec<PathBuf>,
    },
    AddNote {
        run_id: String,
        req: AddNoteRequest,
    },
    SaveSnapshot(PathBuf),
    SetCameraLive(bool),
    AckAlert(String),
    RunVisionCheck,
}

#[derive(Debug)]
pub struct DecodedImage {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub bytes_len: usize,
    pub captured_ms: i64,
}

#[derive(Debug)]
pub enum WorkerEvent {
    Status(Result<Box<StatusResponse>, String>),
    Files(Result<FileListResponse, String>),
    Runs(Result<Vec<RunMetadata>, String>),
    RunDetail(Result<Box<(RunDetailResponse, Vec<TelemetryPoint>)>, String>),
    LiveFrame(Result<DecodedImage, String>),
    RunFrame {
        key: String,
        image: Result<DecodedImage, String>,
    },
    Thumbnail {
        path: String,
        image: Result<DecodedImage, String>,
    },
    Action(Result<String, String>),
}

/// Latest-value mailboxes and activity flags shared between the UI thread and
/// the background Tokio worker. Overwriting a slot immediately drops any
/// unconsumed older value so memory stays strictly O(1).
struct SharedSlots {
    latest_live_frame: Mutex<Option<Result<DecodedImage, String>>>,
    latest_status: Mutex<Option<Result<Box<StatusResponse>, String>>>,
    latest_runs: Mutex<Option<Result<Vec<RunMetadata>, String>>>,
    last_ui_paint_ms: AtomicI64,
    camera_visible: AtomicBool,
    shutdown: Arc<AtomicBool>,
    shutdown_tx: watch::Sender<bool>,
    slice_inflight: Arc<AtomicBool>,
}

impl SharedSlots {
    fn new(now: i64) -> Self {
        let (shutdown_tx, _) = watch::channel(false);
        Self {
            latest_live_frame: Mutex::new(None),
            latest_status: Mutex::new(None),
            latest_runs: Mutex::new(None),
            last_ui_paint_ms: AtomicI64::new(now),
            camera_visible: AtomicBool::new(true),
            shutdown: Arc::new(AtomicBool::new(false)),
            shutdown_tx,
            slice_inflight: Arc::new(AtomicBool::new(false)),
        }
    }

    fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    fn set_live_frame(&self, frame: Result<DecodedImage, String>) {
        if let Ok(mut slot) = self.latest_live_frame.lock() {
            *slot = Some(frame);
        }
    }

    fn take_live_frame(&self) -> Option<Result<DecodedImage, String>> {
        self.latest_live_frame.lock().ok()?.take()
    }

    fn set_status(&self, status: Result<Box<StatusResponse>, String>) {
        if let Ok(mut slot) = self.latest_status.lock() {
            *slot = Some(status);
        }
    }

    fn take_status(&self) -> Option<Result<Box<StatusResponse>, String>> {
        self.latest_status.lock().ok()?.take()
    }

    fn set_runs(&self, runs: Result<Vec<RunMetadata>, String>) {
        if let Ok(mut slot) = self.latest_runs.lock() {
            *slot = Some(runs);
        }
    }

    fn take_runs(&self) -> Option<Result<Vec<RunMetadata>, String>> {
        self.latest_runs.lock().ok()?.take()
    }

    /// Stamp UI paint activity and return `true` if the UI was previously idle
    /// long enough that background polling paused.
    fn mark_ui_active(&self, now: i64, camera_visible: bool) -> bool {
        self.camera_visible.store(camera_visible, Ordering::Relaxed);
        let prev = self.last_ui_paint_ms.swap(now, Ordering::Relaxed);
        now.saturating_sub(prev) > UI_IDLE_CAMERA_PAUSE_MS
    }

    fn is_ui_active_within(&self, now: i64, window_ms: i64) -> bool {
        let last = self.last_ui_paint_ms.load(Ordering::Relaxed);
        now.saturating_sub(last) <= window_ms
    }

    fn should_poll_camera(&self, now: i64) -> bool {
        self.camera_visible.load(Ordering::Relaxed)
            && self.is_ui_active_within(now, UI_IDLE_CAMERA_PAUSE_MS)
    }

    fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Relaxed)
    }
}

pub struct DaemonWorker {
    cmd_tx: tokio::sync::mpsc::UnboundedSender<UiCommand>,
    ev_rx: Receiver<WorkerEvent>,
    slots: Arc<SharedSlots>,
}

impl Drop for DaemonWorker {
    fn drop(&mut self) {
        self.slots.shutdown.store(true, Ordering::SeqCst);
        let _ = self.slots.shutdown_tx.send(true);
        // If a local PrusaSlicer run is currently active, wait briefly so it
        // observes cancellation, terminates its process group, and removes its
        // temporary staging directory before the host exits or switches target.
        let deadline = std::time::Instant::now() + Duration::from_millis(400);
        while self.slots.slice_inflight.load(Ordering::Acquire)
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl DaemonWorker {
    pub fn spawn(base_url: String, camera_live_default: bool, ctx: Context) -> Self {
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<UiCommand>();
        let (ev_tx, ev_rx) = mpsc::sync_channel::<WorkerEvent>(DISCRETE_EVENT_QUEUE_CAP);
        let slots = Arc::new(SharedSlots::new(now_ms()));
        let worker_slots = Arc::clone(&slots);
        let vision_inflight = Arc::new(AtomicBool::new(false));
        let cam_inflight = Arc::new(AtomicBool::new(false));
        let slice_inflight = Arc::clone(&slots.slice_inflight);

        thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime");

            rt.block_on(async move {
                let Ok(client) = PmttmClient::new(base_url.clone()) else {
                    send_discrete(
                        &ev_tx,
                        &ctx,
                        WorkerEvent::Action(Err("invalid pmttmd URL".into())),
                    );
                    return;
                };
                let raw_http = reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()
                    .expect("reqwest client");
                let base = base_url.trim_end_matches('/').to_owned();

                let mut camera_live = camera_live_default;
                let mut status_tick = tokio::time::interval(Duration::from_millis(1500));
                status_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut runs_tick = tokio::time::interval(Duration::from_secs(10));
                runs_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut cam_tick = tokio::time::interval(Duration::from_millis(450));
                cam_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                // Initial files fetch right away (cancellable on worker drop).
                let mut init_rx = worker_slots.subscribe_shutdown();
                tokio::select! {
                    biased;
                    _ = wait_shutdown(&mut init_rx) => return,
                    files_res = client.list_files(None) => {
                        send_discrete(&ev_tx, &ctx, WorkerEvent::Files(files_res.map_err(|e| e.to_string())));
                    }
                }

                let mut loop_rx = worker_slots.subscribe_shutdown();
                loop {
                    if worker_slots.is_shutdown() {
                        break;
                    }
                    tokio::select! {
                        biased;
                        _ = wait_shutdown(&mut loop_rx) => break,
                        cmd = cmd_rx.recv() => {
                            let Some(cmd) = cmd else { break };
                            match cmd {
                                UiCommand::RefreshAll => {
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    publish_status(&worker_slots, &ctx, st);
                                    let fl = client.list_files(None).await.map_err(|e| e.to_string());
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Files(fl));
                                    let rn = client.list_runs().await.map(|r| r.runs).map_err(|e| e.to_string());
                                    publish_runs(&worker_slots, &ctx, rn);
                                }
                                UiCommand::RefreshFiles => {
                                    let fl = client.list_files(None).await.map_err(|e| e.to_string());
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Files(fl));
                                }
                                UiCommand::RefreshRuns => {
                                    let rn = client.list_runs().await.map(|r| r.runs).map_err(|e| e.to_string());
                                    publish_runs(&worker_slots, &ctx, rn);
                                }
                                UiCommand::OpenReview(id) => {
                                    let tx = ev_tx.clone();
                                    let context = ctx.clone();
                                    tokio::task::spawn_blocking(move || {
                                        let result = open_review(&id).map_err(|e| e.to_string());
                                        send_discrete(&tx, &context, WorkerEvent::Action(result));
                                    });
                                }
                                UiCommand::LoadRun(run_id) => {
                                    let detail = client.get_run(&run_id).await.map_err(|e| e.to_string());
                                    let telem = client
                                        .get_telemetry(&run_id)
                                        .await
                                        .map(|t| t.points)
                                        .unwrap_or_default();
                                    send_discrete(
                                        &ev_tx,
                                        &ctx,
                                        WorkerEvent::RunDetail(detail.map(|d| Box::new((d, telem)))),
                                    );
                                }
                                UiCommand::LoadRunFrame { run_id, frame_name } => {
                                    let key = format!("{run_id}/{frame_name}");
                                    let url = format!("{base}/api/v1/runs/{run_id}/frames/{frame_name}");
                                    let img = fetch_and_decode(&raw_http, &url).await;
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::RunFrame { key, image: img });
                                }
                                UiCommand::FetchThumbnail(thumb_path) => {
                                    let url = format!("{base}/api/v1/files/thumbnail");
                                    let img = fetch_and_decode_query(&raw_http, &url, &[("path", thumb_path.as_str())]).await;
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Thumbnail { path: thumb_path, image: img });
                                }
                                UiCommand::SetSafety(req) => {
                                    let res = client
                                        .set_safety(&req)
                                        .await
                                        .map(|s| format!("Safety updated: armed={}, bed_clear={}", s.armed, s.bed_clear_confirmed_at_ms.is_some()))
                                        .map_err(|e| e.to_string());
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    publish_status(&worker_slots, &ctx, st);
                                }
                                UiCommand::StartPrint { path, bed_clear } => {
                                    let res = client
                                        .start_print(&StartPrintRequest { path, bed_clear })
                                        .await
                                        .map(|a| a.message)
                                        .map_err(|e| e.to_string());
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    publish_status(&worker_slots, &ctx, st);
                                }
                                UiCommand::InspectBed => {
                                    let res = client
                                        .inspect_bed(&InspectBedRequest::default())
                                        .await
                                        .map(|a| a.message)
                                        .map_err(|e| e.to_string());
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    publish_status(&worker_slots, &ctx, st);
                                }
                                UiCommand::Pause => {
                                    let res = client.pause_job().await.map(|a| a.message).map_err(|e| e.to_string());
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    publish_status(&worker_slots, &ctx, st);
                                }
                                UiCommand::Resume => {
                                    let res = client.resume_job().await.map(|a| a.message).map_err(|e| e.to_string());
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    publish_status(&worker_slots, &ctx, st);
                                }
                                UiCommand::Stop => {
                                    let res = client.stop_job().await.map(|a| a.message).map_err(|e| e.to_string());
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    publish_status(&worker_slots, &ctx, st);
                                }
                                UiCommand::UploadFile { local_path, remote_name } => {
                                    let res = match read_upload_file(&local_path) {
                                        Ok(bytes) => client
                                            .upload_file(&remote_name, bytes, true)
                                            .await
                                            .map(|u| format!("Uploaded {} ({} bytes)", u.remote_path, u.bytes))
                                            .map_err(|e| e.to_string()),
                                        Err(e) => Err(e),
                                    };
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let fl = client.list_files(None).await.map_err(|e| e.to_string());
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Files(fl));
                                }
                                UiCommand::SliceAndUpload {
                                    model_path,
                                    slicer_bin,
                                    config_paths,
                                } => {
                                    if slice_inflight
                                        .compare_exchange(
                                            false,
                                            true,
                                            Ordering::SeqCst,
                                            Ordering::SeqCst,
                                        )
                                        .is_err()
                                    {
                                        send_discrete(
                                            &ev_tx,
                                            &ctx,
                                            WorkerEvent::Action(Err(
                                                "Slice & upload already in progress".into(),
                                            )),
                                        );
                                        continue;
                                    }
                                    // Run PrusaSlicer and upload off the command loop so
                                    // emergency STOP, Pause, and telemetry stay responsive.
                                    let bg_client = client.clone();
                                    let bg_tx = ev_tx.clone();
                                    let bg_ctx = ctx.clone();
                                    let bg_flag = Arc::clone(&slice_inflight);
                                    let bg_cancel = Arc::clone(&worker_slots.shutdown);
                                    let mut bg_rx = worker_slots.subscribe_shutdown();
                                    tokio::spawn(async move {
                                        let _guard = ResetFlagGuard(bg_flag);
                                        let res = run_slice_and_upload(
                                            &bg_client,
                                            model_path,
                                            slicer_bin,
                                            config_paths,
                                            Arc::clone(&bg_cancel),
                                            bg_rx.clone(),
                                        )
                                        .await;
                                        if bg_cancel.load(Ordering::SeqCst) {
                                            return;
                                        }
                                        let ok = res.is_ok();
                                        send_discrete(&bg_tx, &bg_ctx, WorkerEvent::Action(res));
                                        if ok {
                                            let fl = tokio::select! {
                                                biased;
                                                _ = wait_shutdown(&mut bg_rx) => return,
                                                fl = bg_client.list_files(None) => fl.map_err(|e| e.to_string()),
                                            };
                                            if !bg_cancel.load(Ordering::SeqCst) {
                                                send_discrete(&bg_tx, &bg_ctx, WorkerEvent::Files(fl));
                                            }
                                        }
                                    });
                                }
                                UiCommand::AddNote { run_id, req } => {
                                    let res = client
                                        .add_note(&run_id, &req)
                                        .await
                                        .map(|m| format!("Saved note on {} (notes={})", m.id, m.notes.len()))
                                        .map_err(|e| e.to_string());
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let detail = client.get_run(&run_id).await.map_err(|e| e.to_string());
                                    let telem = client.get_telemetry(&run_id).await.map(|t| t.points).unwrap_or_default();
                                    send_discrete(
                                        &ev_tx,
                                        &ctx,
                                        WorkerEvent::RunDetail(detail.map(|d| Box::new((d, telem)))),
                                    );
                                    let rn = client.list_runs().await.map(|r| r.runs).map_err(|e| e.to_string());
                                    publish_runs(&worker_slots, &ctx, rn);
                                }
                                UiCommand::SaveSnapshot(dst) => {
                                    let res = match client.snapshot().await {
                                        Ok(bytes) => fs::write(&dst, &bytes)
                                            .map(|()| format!("Saved snapshot to {} ({} B)", dst.display(), bytes.len()))
                                            .map_err(|e| e.to_string()),
                                        Err(e) => Err(e.to_string()),
                                    };
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Action(res));
                                }
                                UiCommand::SetCameraLive(live) => {
                                    camera_live = live;
                                }
                                UiCommand::AckAlert(alert_id) => {
                                    let res = client
                                        .ack_alert(&alert_id)
                                        .await
                                        .map(|a| a.message)
                                        .map_err(|e| e.to_string());
                                    send_discrete(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    publish_status(&worker_slots, &ctx, st);
                                }
                                UiCommand::RunVisionCheck => {
                                    if vision_inflight
                                        .compare_exchange(
                                            false,
                                            true,
                                            Ordering::SeqCst,
                                            Ordering::SeqCst,
                                        )
                                        .is_err()
                                    {
                                        send_discrete(
                                            &ev_tx,
                                            &ctx,
                                            WorkerEvent::Action(Err(
                                                "Vision check already in progress".into(),
                                            )),
                                        );
                                        continue;
                                    }
                                    // Run VLM inference on a separate task so emergency STOP,
                                    // Pause, status polling, and live camera never block.
                                    let bg_client = client.clone();
                                    let bg_tx = ev_tx.clone();
                                    let bg_ctx = ctx.clone();
                                    let bg_slots = Arc::clone(&worker_slots);
                                    let bg_flag = Arc::clone(&vision_inflight);
                                    tokio::spawn(async move {
                                        let res = bg_client
                                            .run_vision_check()
                                            .await
                                            .map(|v| {
                                                format!(
                                                    "Vision check: {} ({}, {:.0}%) — {}",
                                                    v.status,
                                                    v.issue,
                                                    v.confidence * 100.0,
                                                    v.summary
                                                )
                                            })
                                            .map_err(|e| e.to_string());
                                        send_discrete(&bg_tx, &bg_ctx, WorkerEvent::Action(res));
                                        let st = bg_client
                                            .status()
                                            .await
                                            .map(Box::new)
                                            .map_err(|e| e.to_string());
                                        publish_status(&bg_slots, &bg_ctx, st);
                                        bg_flag.store(false, Ordering::SeqCst);
                                    });
                                }
                            }
                        }
                        _ = status_tick.tick() => {
                            if worker_slots.is_ui_active_within(now_ms(), UI_IDLE_POLL_PAUSE_MS) {
                                let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                publish_status(&worker_slots, &ctx, st);
                            }
                        }
                        _ = runs_tick.tick() => {
                            if worker_slots.is_ui_active_within(now_ms(), UI_IDLE_POLL_PAUSE_MS) {
                                let rn = client.list_runs().await.map(|r| r.runs).map_err(|e| e.to_string());
                                publish_runs(&worker_slots, &ctx, rn);
                            }
                        }
                        _ = cam_tick.tick(), if camera_live => {
                            if worker_slots.should_poll_camera(now_ms())
                                && cam_inflight
                                    .compare_exchange(
                                        false,
                                        true,
                                        Ordering::SeqCst,
                                        Ordering::SeqCst,
                                    )
                                    .is_ok()
                            {
                                // Fetch and decode camera frames off the command loop
                                // so slow RTSP/snapshot waits never delay emergency STOP.
                                let bg_client = client.clone();
                                let bg_slots = Arc::clone(&worker_slots);
                                let bg_ctx = ctx.clone();
                                let bg_flag = Arc::clone(&cam_inflight);
                                let bg_cancel = Arc::clone(&worker_slots.shutdown);
                                let mut bg_rx = worker_slots.subscribe_shutdown();
                                tokio::spawn(async move {
                                    let _guard = ResetFlagGuard(bg_flag);
                                    let snap = tokio::select! {
                                        biased;
                                        _ = wait_shutdown(&mut bg_rx) => return,
                                        res = bg_client.snapshot() => res,
                                    };
                                    if bg_cancel.load(Ordering::SeqCst) {
                                        return;
                                    }
                                    let img = match snap {
                                        Ok(bytes) => tokio::task::spawn_blocking(move || decode_image(&bytes))
                                            .await
                                            .unwrap_or_else(|e| Err(format!("image decode task failed: {e}"))),
                                        Err(e) => Err(e.to_string()),
                                    };
                                    if !bg_cancel.load(Ordering::SeqCst) {
                                        publish_live_frame(&bg_slots, &bg_ctx, img);
                                    }
                                });
                            }
                        }
                    }
                }
            });
            rt.shutdown_timeout(Duration::from_secs(2));
        });

        Self {
            cmd_tx,
            ev_rx,
            slots,
        }
    }

    pub fn send(&self, cmd: UiCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    /// Record that the UI just painted and whether the live camera viewport is
    /// currently visible. Triggers an immediate refresh when waking from idle.
    pub fn mark_ui_active(&self, camera_visible: bool) {
        if self.slots.mark_ui_active(now_ms(), camera_visible) {
            self.send(UiCommand::RefreshAll);
        }
    }

    pub fn poll(&self) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.ev_rx.try_recv() {
            out.push(ev);
        }
        if let Some(status) = self.slots.take_status() {
            out.push(WorkerEvent::Status(status));
        }
        if let Some(runs) = self.slots.take_runs() {
            out.push(WorkerEvent::Runs(runs));
        }
        if let Some(frame) = self.slots.take_live_frame() {
            out.push(WorkerEvent::LiveFrame(frame));
        }
        out
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn open_review(id: &str) -> std::io::Result<String> {
    let data = std::env::var_os("PMTTM_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(pmttm_core::default_data_dir);
    let dir = pmttm_review::find_run(&data, id)?;
    let report = pmttm_review::generate(&dir, None)?;
    pmttm_review::open(&report.path)?;
    Ok(format!("Opened {}", report.path.display()))
}

struct ResetFlagGuard(Arc<AtomicBool>);

impl Drop for ResetFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

struct TempSliceDir(PathBuf);

impl Drop for TempSliceDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&stopped| stopped).await;
}

fn read_upload_file(path: &Path) -> Result<Bytes, String> {
    let meta =
        fs::metadata(path).map_err(|e| format!("Failed to inspect {}: {e}", path.display()))?;
    if meta.len() > MAX_UPLOAD_BYTES {
        return Err(format!(
            "File {} is {} bytes, exceeding the {} MiB upload limit",
            path.display(),
            meta.len(),
            MAX_UPLOAD_BYTES / (1024 * 1024)
        ));
    }
    fs::read(path)
        .map(Bytes::from)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))
}

async fn run_slice_and_upload(
    client: &PmttmClient,
    model_path: PathBuf,
    slicer_bin: Option<PathBuf>,
    config_paths: Vec<PathBuf>,
    cancel: Arc<AtomicBool>,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<String, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err("Slice & upload cancelled".into());
    }
    if config_paths.is_empty() && !is_3mf_with_slicer_config(&model_path) {
        return Err(
            "Configure a PrusaSlicer config (.ini) in Settings before slicing models without embedded PrusaSlicer project settings."
                .into(),
        );
    }

    let seq = SLICE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_dir =
        std::env::temp_dir().join(format!("pmttm-desktop-slice-{}-{seq}", std::process::id()));
    fs::create_dir(&tmp_dir)
        .map_err(|e| format!("Failed to create temporary slice directory: {e}"))?;
    let _tmp_guard = TempSliceDir(tmp_dir.clone());

    let mut req = SliceRequest::new(model_path);
    req.output = Some(tmp_dir);
    req.slicer_bin = slicer_bin;
    req.config_paths = config_paths;

    let slice_cancel = Arc::clone(&cancel);
    let slice =
        tokio::task::spawn_blocking(move || slice_model_with_cancel(&req, Some(&slice_cancel)))
            .await
            .map_err(|e| format!("Slicer task failed: {e}"))?
            .map_err(|e| format!("Slice failed: {e}"))?;

    if cancel.load(Ordering::SeqCst) {
        return Err("Slice & upload cancelled".into());
    }

    let remote_name = slice
        .output_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sliced.bgcode")
        .to_owned();
    let bytes = read_upload_file(&slice.output_path)?;

    if cancel.load(Ordering::SeqCst) {
        return Err("Slice & upload cancelled".into());
    }

    let uploaded = tokio::select! {
        biased;
        _ = wait_shutdown(&mut cancel_rx) => {
            return Err("Slice & upload cancelled".into());
        }
        res = client.upload_file(&remote_name, bytes, true) => {
            res.map_err(|e| format!("Sliced ok, but upload failed: {e}"))?
        }
    };

    let mut msg = format!(
        "Sliced & uploaded {} ({} bytes",
        uploaded.remote_path, uploaded.bytes
    );
    if let Some(summary) = slice.metadata.short_summary() {
        msg.push_str(" · ");
        msg.push_str(&summary);
    }
    msg.push_str("; not started)");
    Ok(msg)
}

fn send_discrete(tx: &SyncSender<WorkerEvent>, ctx: &Context, ev: WorkerEvent) {
    let _ = tx.try_send(ev);
    ctx.request_repaint();
}

fn publish_live_frame(slots: &SharedSlots, ctx: &Context, frame: Result<DecodedImage, String>) {
    slots.set_live_frame(frame);
    ctx.request_repaint();
}

fn publish_status(slots: &SharedSlots, ctx: &Context, status: Result<Box<StatusResponse>, String>) {
    slots.set_status(status);
    ctx.request_repaint();
}

fn publish_runs(slots: &SharedSlots, ctx: &Context, runs: Result<Vec<RunMetadata>, String>) {
    slots.set_runs(runs);
    ctx.request_repaint();
}

async fn fetch_and_decode(http: &reqwest::Client, url: &str) -> Result<DecodedImage, String> {
    let resp = http.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    decode_image(&bytes)
}

async fn fetch_and_decode_query(
    http: &reqwest::Client,
    url: &str,
    query: &[(&str, &str)],
) -> Result<DecodedImage, String> {
    let resp = http
        .get(url)
        .query(query)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    decode_image(&bytes)
}

fn decode_image(bytes: &[u8]) -> Result<DecodedImage, String> {
    let img = image::load_from_memory(bytes)
        .map_err(|e| format!("image decode failed: {e}"))?
        .to_rgba8();
    let (width, height) = img.dimensions();
    let captured_ms = now_ms();
    Ok(DecodedImage {
        rgba: img.into_raw(),
        width,
        height,
        bytes_len: bytes.len(),
        captured_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_frame(seq: i64) -> DecodedImage {
        DecodedImage {
            rgba: vec![seq as u8; 16],
            width: 2,
            height: 2,
            bytes_len: 16,
            captured_ms: seq,
        }
    }

    #[test]
    fn live_frame_mailbox_overwrites_without_growing() {
        let slots = SharedSlots::new(1_000);
        for seq in 1..=1_000 {
            slots.set_live_frame(Ok(fake_frame(seq)));
        }
        let latest = slots
            .take_live_frame()
            .expect("latest frame present")
            .expect("ok frame");
        assert_eq!(latest.captured_ms, 1_000);
        assert!(slots.take_live_frame().is_none());
    }

    #[test]
    fn idle_and_hidden_ui_pauses_camera_polling() {
        let slots = SharedSlots::new(10_000);
        assert!(slots.should_poll_camera(10_000));
        assert!(slots.should_poll_camera(10_000 + UI_IDLE_CAMERA_PAUSE_MS));
        assert!(!slots.should_poll_camera(10_000 + UI_IDLE_CAMERA_PAUSE_MS + 1));

        // Waking up reports that polling had paused.
        assert!(slots.mark_ui_active(20_000, true));
        assert!(slots.should_poll_camera(20_500));

        // Switching away from the live tab pauses camera polling even while painting.
        assert!(!slots.mark_ui_active(20_600, false));
        assert!(!slots.should_poll_camera(20_700));
    }

    #[test]
    fn slow_vision_check_does_not_delay_emergency_stop() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop_hit = Arc::new(AtomicBool::new(false));
        let stop_hit_bg = Arc::clone(&stop_hit);
        let check_started = Arc::new(AtomicBool::new(false));
        let check_started_bg = Arc::clone(&check_started);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let stop_hit_bg = Arc::clone(&stop_hit_bg);
                let check_started_bg = Arc::clone(&check_started_bg);
                thread::spawn(move || {
                    let mut s = stream;
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let line = req.lines().next().unwrap_or("");
                    let body = if line.starts_with("POST /api/v1/health-check ") {
                        check_started_bg.store(true, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(1_500));
                        r#"{"checked_at_ms":1,"status":"ok","issue":"none","confidence":0.9,"summary":"ok"}"#
                    } else if line.starts_with("POST /api/v1/job/stop ") {
                        stop_hit_bg.store(true, Ordering::SeqCst);
                        r#"{"ok":true,"message":"stopped"}"#
                    } else if line.starts_with("GET /api/v1/files") {
                        r#"{"storage":"usb","path":"/usb/","files":[]}"#
                    } else if line.starts_with("GET /api/v1/runs") {
                        r#"{"runs":[]}"#
                    } else {
                        r#"{"ok":true,"message":"ok"}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                });
            }
        });

        let worker = DaemonWorker::spawn(format!("http://{addr}"), false, Context::default());
        worker.send(UiCommand::RunVisionCheck);
        let wait_start = Instant::now();
        while !check_started.load(Ordering::SeqCst) && wait_start.elapsed() < Duration::from_secs(2)
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(check_started.load(Ordering::SeqCst));

        // Send STOP while the 1.5s vision check is still blocked on HTTP response.
        let stop_sent = Instant::now();
        worker.send(UiCommand::Stop);
        while !stop_hit.load(Ordering::SeqCst) && stop_sent.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(stop_hit.load(Ordering::SeqCst));
        assert!(
            stop_sent.elapsed() < Duration::from_millis(400),
            "STOP was delayed by slow vision check: {:?}",
            stop_sent.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn slow_slice_and_upload_does_not_delay_emergency_stop() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;

        let seq = SLICE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pmttm-worker-slice-stop-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let model = dir.join("slow.stl");
        fs::write(&model, b"solid s\nendsolid s\n").unwrap();
        let cfg = dir.join("profile.ini");
        fs::write(&cfg, "printer_model = COREONE\n").unwrap();
        let marker = dir.join("started");
        let slicer = dir.join("slow-slicer.sh");
        fs::write(
            &slicer,
            format!("#!/bin/sh\ntouch \"{}\"\nexec sleep 5\n", marker.display()),
        )
        .unwrap();
        let mut perms = fs::metadata(&slicer).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&slicer, perms).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop_hit = Arc::new(AtomicBool::new(false));
        let stop_hit_bg = Arc::clone(&stop_hit);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let stop_hit_bg = Arc::clone(&stop_hit_bg);
                thread::spawn(move || {
                    let mut s = stream;
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let line = req.lines().next().unwrap_or("");
                    let body = if line.starts_with("POST /api/v1/job/stop ") {
                        stop_hit_bg.store(true, Ordering::SeqCst);
                        r#"{"ok":true,"message":"stopped"}"#
                    } else if line.starts_with("GET /api/v1/files") {
                        r#"{"storage":"usb","path":"/usb/","files":[]}"#
                    } else {
                        r#"{"ok":true,"message":"ok"}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                });
            }
        });

        let worker = DaemonWorker::spawn(format!("http://{addr}"), false, Context::default());
        worker.send(UiCommand::SliceAndUpload {
            model_path: model,
            slicer_bin: Some(slicer),
            config_paths: vec![cfg],
        });
        let wait_start = Instant::now();
        while !marker.exists() && wait_start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(marker.exists(), "mock slicer did not start");

        let stop_sent = Instant::now();
        worker.send(UiCommand::Stop);
        while !stop_hit.load(Ordering::SeqCst) && stop_sent.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(stop_hit.load(Ordering::SeqCst));
        assert!(
            stop_sent.elapsed() < Duration::from_millis(400),
            "STOP was delayed by slow slice: {:?}",
            stop_sent.elapsed()
        );

        drop(worker);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn slice_and_upload_uploads_bgcode_without_starting_print() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;

        let seq = SLICE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pmttm-worker-slice-ok-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let model = dir.join("mount.stl");
        fs::write(&model, b"solid m\nendsolid m\n").unwrap();
        let cfg = dir.join("profile.ini");
        fs::write(&cfg, "printer_model = COREONE\n").unwrap();

        let mut bgcode = Vec::new();
        bgcode.extend_from_slice(b"GCDE");
        bgcode.extend_from_slice(&1u32.to_le_bytes());
        bgcode.extend_from_slice(&0u16.to_le_bytes());
        let pmeta = b"printer_model=COREONE\nfilament_type=PLA\nlayer_height=0.2\n";
        bgcode.extend_from_slice(&3u16.to_le_bytes());
        bgcode.extend_from_slice(&0u16.to_le_bytes());
        bgcode.extend_from_slice(&(pmeta.len() as u32).to_le_bytes());
        bgcode.extend_from_slice(&0u16.to_le_bytes());
        bgcode.extend_from_slice(pmeta);
        let gcode = b"G28\nG1 X10 Y10 E0.5\n";
        bgcode.extend_from_slice(&1u16.to_le_bytes());
        bgcode.extend_from_slice(&0u16.to_le_bytes());
        bgcode.extend_from_slice(&(gcode.len() as u32).to_le_bytes());
        bgcode.extend_from_slice(&0u16.to_le_bytes());
        bgcode.extend_from_slice(gcode);
        let fixture = dir.join("fixture.bgcode");
        fs::write(&fixture, &bgcode).unwrap();

        let slicer = dir.join("fake-slicer.sh");
        fs::write(
            &slicer,
            format!(
                "#!/bin/sh\nset -eu\nfor a in \"$@\"; do case \"$a\" in --output=*) cp \"{}\" \"${{a#--output=}}\" ;; esac; done\n",
                fixture.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&slicer).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&slicer, perms).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let uploaded = Arc::new(Mutex::new(None::<(String, Vec<u8>)>));
        let uploaded_bg = Arc::clone(&uploaded);
        let start_called = Arc::new(AtomicBool::new(false));
        let start_bg = Arc::clone(&start_called);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let uploaded_bg = Arc::clone(&uploaded_bg);
                let start_bg = Arc::clone(&start_bg);
                thread::spawn(move || {
                    let mut s = stream;
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;
                    loop {
                        let n = s.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&raw[..pos]);
                            for line in hdr.lines() {
                                if let Some(v) =
                                    line.to_ascii_lowercase().strip_prefix("content-length:")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }
                    let end = header_end.unwrap_or(raw.len());
                    let head = String::from_utf8_lossy(&raw[..end]);
                    let line = head.lines().next().unwrap_or("").to_owned();
                    let body = if line.starts_with("POST /api/v1/files/upload") {
                        let payload = raw[end..].to_vec();
                        let len = payload.len();
                        *uploaded_bg.lock().unwrap() = Some((line, payload));
                        format!(r#"{{"ok":true,"remote_path":"/usb/mount.bgcode","bytes":{len}}}"#)
                    } else if line.starts_with("POST /api/v1/print/start") {
                        start_bg.store(true, Ordering::SeqCst);
                        r#"{"ok":true,"message":"started"}"#.to_owned()
                    } else if line.starts_with("GET /api/v1/files") {
                        r#"{"storage":"usb","path":"/usb/","files":[]}"#.to_owned()
                    } else {
                        r#"{"ok":true,"message":"ok"}"#.to_owned()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                });
            }
        });

        let worker = DaemonWorker::spawn(format!("http://{addr}"), false, Context::default());
        worker.send(UiCommand::SliceAndUpload {
            model_path: model,
            slicer_bin: Some(slicer),
            config_paths: vec![cfg],
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut action_msg = None;
        while Instant::now() < deadline && action_msg.is_none() {
            for ev in worker.poll() {
                if let WorkerEvent::Action(res) = ev {
                    action_msg = Some(res);
                }
            }
            thread::sleep(Duration::from_millis(15));
        }

        let msg = action_msg
            .expect("action event received")
            .expect("slice & upload succeeded");
        assert!(msg.contains("Sliced & uploaded /usb/mount.bgcode"), "{msg}");
        assert!(msg.contains("COREONE"), "{msg}");
        assert!(msg.contains("not started"), "{msg}");
        assert!(!start_called.load(Ordering::SeqCst));

        let (req_line, payload) = uploaded.lock().unwrap().clone().expect("upload captured");
        assert!(req_line.contains("name=mount.bgcode"), "{req_line}");
        assert_eq!(payload, bgcode);

        drop(worker);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn dropped_worker_cancels_slice_and_never_uploads_to_previous_daemon() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;

        let seq = SLICE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pmttm-worker-drop-cancel-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let model = dir.join("part.stl");
        fs::write(&model, b"solid p\nendsolid p\n").unwrap();
        let cfg = dir.join("profile.ini");
        fs::write(&cfg, "printer_model = COREONE\n").unwrap();

        let mut bgcode = Vec::new();
        bgcode.extend_from_slice(b"GCDE");
        bgcode.extend_from_slice(&1u32.to_le_bytes());
        bgcode.extend_from_slice(&0u16.to_le_bytes());
        let gcode = b"G28\nG1 X10 Y10\n";
        bgcode.extend_from_slice(&1u16.to_le_bytes());
        bgcode.extend_from_slice(&0u16.to_le_bytes());
        bgcode.extend_from_slice(&(gcode.len() as u32).to_le_bytes());
        bgcode.extend_from_slice(&0u16.to_le_bytes());
        bgcode.extend_from_slice(gcode);
        let fixture = dir.join("fixture.bgcode");
        fs::write(&fixture, &bgcode).unwrap();

        // Slicer writes valid bgcode, signals readiness, then finishes just as
        // the worker is dropped (simulating a daemon URL switch right at slice completion).
        let ready_marker = dir.join("ready");
        let slicer = dir.join("race-slicer.sh");
        fs::write(
            &slicer,
            format!(
                r#"#!/bin/sh
set -eu
out=""
for a in "$@"; do
  case "$a" in
    --output=*) out="${{a#--output=}}" ;;
  esac
done
cp "{}" "$out"
touch "{}"
sleep 0.08
"#,
                fixture.display(),
                ready_marker.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&slicer).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&slicer, perms).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let upload_hit = Arc::new(AtomicBool::new(false));
        let upload_bg = Arc::clone(&upload_hit);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let upload_bg = Arc::clone(&upload_bg);
                thread::spawn(move || {
                    let mut s = stream;
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let line = req.lines().next().unwrap_or("");
                    if line.starts_with("POST /api/v1/files/upload") {
                        upload_bg.store(true, Ordering::SeqCst);
                    }
                    let body = if line.starts_with("GET /api/v1/files") {
                        r#"{"storage":"usb","path":"/usb/","files":[]}"#
                    } else {
                        r#"{"ok":true,"remote_path":"/usb/part.bgcode","bytes":0}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                });
            }
        });

        let worker = DaemonWorker::spawn(format!("http://{addr}"), false, Context::default());
        worker.send(UiCommand::SliceAndUpload {
            model_path: model,
            slicer_bin: Some(slicer),
            config_paths: vec![cfg],
        });

        let wait_start = Instant::now();
        while !ready_marker.exists() && wait_start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(ready_marker.exists(), "mock slicer did not run");

        // Drop the worker right as slicing is completing (same as changing daemon URL).
        drop(worker);
        thread::sleep(Duration::from_millis(250));

        assert!(
            !upload_hit.load(Ordering::SeqCst),
            "dropped worker uploaded sliced file to previous daemon"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn slow_camera_snapshot_does_not_delay_emergency_stop() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let snap_started = Arc::new(AtomicBool::new(false));
        let snap_bg = Arc::clone(&snap_started);
        let stop_hit = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_hit);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let snap_bg = Arc::clone(&snap_bg);
                let stop_bg = Arc::clone(&stop_bg);
                thread::spawn(move || {
                    let mut s = stream;
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let line = req.lines().next().unwrap_or("");
                    if line.starts_with("GET /api/v1/camera/snapshot.jpg") {
                        snap_bg.store(true, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(1_500));
                        let body = b"not-a-jpeg";
                        let resp = format!(
                            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(resp.as_bytes());
                        let _ = s.write_all(body);
                        return;
                    }
                    let body = if line.starts_with("POST /api/v1/job/stop ") {
                        stop_bg.store(true, Ordering::SeqCst);
                        r#"{"ok":true,"message":"stopped"}"#
                    } else if line.starts_with("GET /api/v1/files") {
                        r#"{"storage":"usb","path":"/usb/","files":[]}"#
                    } else {
                        r#"{"ok":true,"message":"ok"}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                });
            }
        });

        let worker = DaemonWorker::spawn(format!("http://{addr}"), true, Context::default());
        let wait_start = Instant::now();
        while !snap_started.load(Ordering::SeqCst) && wait_start.elapsed() < Duration::from_secs(2)
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(snap_started.load(Ordering::SeqCst));

        let stop_sent = Instant::now();
        worker.send(UiCommand::Stop);
        while !stop_hit.load(Ordering::SeqCst) && stop_sent.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(stop_hit.load(Ordering::SeqCst));
        assert!(
            stop_sent.elapsed() < Duration::from_millis(400),
            "STOP was delayed by slow camera snapshot: {:?}",
            stop_sent.elapsed()
        );
    }
}
