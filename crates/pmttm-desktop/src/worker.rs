//! Background Tokio worker talking to `pmttmd` over HTTP so the egui UI thread
//! never blocks on network calls or JPEG/PNG decoding.

use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use eframe::egui::Context;
use pmttm_core::{
    AddNoteRequest, FileListResponse, PmttmClient, RunDetailResponse, RunMetadata,
    SafetyUpdateRequest, StartPrintRequest, StatusResponse, TelemetryPoint,
};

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
    Pause,
    Resume,
    Stop,
    UploadFile {
        local_path: PathBuf,
        remote_name: String,
    },
    AddNote {
        run_id: String,
        req: AddNoteRequest,
    },
    SaveSnapshot(PathBuf),
    SetCameraLive(bool),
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

pub struct DaemonWorker {
    cmd_tx: tokio::sync::mpsc::UnboundedSender<UiCommand>,
    ev_rx: Receiver<WorkerEvent>,
}

impl DaemonWorker {
    pub fn spawn(base_url: String, camera_live_default: bool, ctx: Context) -> Self {
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<UiCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<WorkerEvent>();

        thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime");

            rt.block_on(async move {
                let Ok(client) = PmttmClient::new(base_url.clone()) else {
                    send(&ev_tx, &ctx, WorkerEvent::Action(Err("invalid pmttmd URL".into())));
                    return;
                };
                let raw_http = reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()
                    .expect("reqwest client");
                let base = base_url.trim_end_matches('/').to_owned();

                let mut camera_live = camera_live_default;
                let mut status_tick = tokio::time::interval(Duration::from_millis(1500));
                let mut runs_tick = tokio::time::interval(Duration::from_secs(10));
                let mut cam_tick = tokio::time::interval(Duration::from_millis(450));

                // Initial files fetch right away.
                let files_res = client.list_files(None).await.map_err(|e| e.to_string());
                send(&ev_tx, &ctx, WorkerEvent::Files(files_res));

                loop {
                    tokio::select! {
                        Some(cmd) = cmd_rx.recv() => {
                            match cmd {
                                UiCommand::RefreshAll => {
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Status(st));
                                    let fl = client.list_files(None).await.map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Files(fl));
                                    let rn = client.list_runs().await.map(|r| r.runs).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Runs(rn));
                                }
                                UiCommand::RefreshFiles => {
                                    let fl = client.list_files(None).await.map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Files(fl));
                                }
                                UiCommand::RefreshRuns => {
                                    let rn = client.list_runs().await.map(|r| r.runs).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Runs(rn));
                                }
                                UiCommand::OpenReview(id) => {
                                    let tx = ev_tx.clone();
                                    let context = ctx.clone();
                                    tokio::task::spawn_blocking(move || {
                                        let result = open_review(&id).map_err(|e| e.to_string());
                                        send(&tx, &context, WorkerEvent::Action(result));
                                    });
                                }
                                UiCommand::LoadRun(run_id) => {
                                    let detail = client.get_run(&run_id).await.map_err(|e| e.to_string());
                                    let telem = client
                                        .get_telemetry(&run_id)
                                        .await
                                        .map(|t| t.points)
                                        .unwrap_or_default();
                                    send(&ev_tx, &ctx, WorkerEvent::RunDetail(detail.map(|d| Box::new((d, telem)))));
                                }
                                UiCommand::LoadRunFrame { run_id, frame_name } => {
                                    let key = format!("{run_id}/{frame_name}");
                                    let url = format!("{base}/api/v1/runs/{run_id}/frames/{frame_name}");
                                    let img = fetch_and_decode(&raw_http, &url).await;
                                    send(&ev_tx, &ctx, WorkerEvent::RunFrame { key, image: img });
                                }
                                UiCommand::FetchThumbnail(thumb_path) => {
                                    let url = format!("{base}/api/v1/files/thumbnail");
                                    let img = fetch_and_decode_query(&raw_http, &url, &[("path", thumb_path.as_str())]).await;
                                    send(&ev_tx, &ctx, WorkerEvent::Thumbnail { path: thumb_path, image: img });
                                }
                                UiCommand::SetSafety(req) => {
                                    let res = client
                                        .set_safety(&req)
                                        .await
                                        .map(|s| format!("Safety updated: armed={}, bed_clear={}", s.armed, s.bed_clear_confirmed_at_ms.is_some()))
                                        .map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Status(st));
                                }
                                UiCommand::StartPrint { path, bed_clear } => {
                                    let res = client
                                        .start_print(&StartPrintRequest { path, bed_clear })
                                        .await
                                        .map(|a| a.message)
                                        .map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Status(st));
                                }
                                UiCommand::Pause => {
                                    let res = client.pause_job().await.map(|a| a.message).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Status(st));
                                }
                                UiCommand::Resume => {
                                    let res = client.resume_job().await.map(|a| a.message).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Status(st));
                                }
                                UiCommand::Stop => {
                                    let res = client.stop_job().await.map(|a| a.message).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Status(st));
                                }
                                UiCommand::UploadFile { local_path, remote_name } => {
                                    let res = match fs::read(&local_path) {
                                        Ok(bytes) => client
                                            .upload_file(&remote_name, Bytes::from(bytes), true)
                                            .await
                                            .map(|u| format!("Uploaded {} ({} bytes)", u.remote_path, u.bytes))
                                            .map_err(|e| e.to_string()),
                                        Err(e) => Err(format!("Failed to read {}: {e}", local_path.display())),
                                    };
                                    send(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let fl = client.list_files(None).await.map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Files(fl));
                                }
                                UiCommand::AddNote { run_id, req } => {
                                    let res = client
                                        .add_note(&run_id, &req)
                                        .await
                                        .map(|m| format!("Saved note on {} (notes={})", m.id, m.notes.len()))
                                        .map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Action(res));
                                    let detail = client.get_run(&run_id).await.map_err(|e| e.to_string());
                                    let telem = client.get_telemetry(&run_id).await.map(|t| t.points).unwrap_or_default();
                                    send(&ev_tx, &ctx, WorkerEvent::RunDetail(detail.map(|d| Box::new((d, telem)))));
                                    let rn = client.list_runs().await.map(|r| r.runs).map_err(|e| e.to_string());
                                    send(&ev_tx, &ctx, WorkerEvent::Runs(rn));
                                }
                                UiCommand::SaveSnapshot(dst) => {
                                    let res = match client.snapshot().await {
                                        Ok(bytes) => fs::write(&dst, &bytes)
                                            .map(|()| format!("Saved snapshot to {} ({} B)", dst.display(), bytes.len()))
                                            .map_err(|e| e.to_string()),
                                        Err(e) => Err(e.to_string()),
                                    };
                                    send(&ev_tx, &ctx, WorkerEvent::Action(res));
                                }
                                UiCommand::SetCameraLive(live) => {
                                    camera_live = live;
                                }
                            }
                        }
                        _ = status_tick.tick() => {
                            let st = client.status().await.map(Box::new).map_err(|e| e.to_string());
                            send(&ev_tx, &ctx, WorkerEvent::Status(st));
                        }
                        _ = runs_tick.tick() => {
                            let rn = client.list_runs().await.map(|r| r.runs).map_err(|e| e.to_string());
                            send(&ev_tx, &ctx, WorkerEvent::Runs(rn));
                        }
                        _ = cam_tick.tick(), if camera_live => {
                            let img = match client.snapshot().await {
                                Ok(bytes) => decode_image(&bytes),
                                Err(e) => Err(e.to_string()),
                            };
                            send(&ev_tx, &ctx, WorkerEvent::LiveFrame(img));
                        }
                        else => break,
                    }
                }
            });
        });

        Self { cmd_tx, ev_rx }
    }

    pub fn send(&self, cmd: UiCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn poll(&self) -> Vec<WorkerEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.ev_rx.try_recv() {
            out.push(ev);
        }
        out
    }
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

fn send(tx: &Sender<WorkerEvent>, ctx: &Context, ev: WorkerEvent) {
    let _ = tx.send(ev);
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
    let captured_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    Ok(DecodedImage {
        rgba: img.into_raw(),
        width,
        height,
        bytes_len: bytes.len(),
        captured_ms,
    })
}
