use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
    pub backend: String,
    pub printer_reachable: bool,
    pub camera_streaming: bool,
    pub active_run_id: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PrinterStatus {
    pub state: String,
    pub temp_nozzle: Option<f64>,
    pub target_nozzle: Option<f64>,
    pub temp_bed: Option<f64>,
    pub target_bed: Option<f64>,
    pub axis_x: Option<f64>,
    pub axis_y: Option<f64>,
    pub axis_z: Option<f64>,
    pub flow: Option<u32>,
    pub speed: Option<u32>,
    pub fan_hotend: Option<u32>,
    pub fan_print: Option<u32>,
    pub hostname: Option<String>,
    pub firmware: Option<String>,
    pub nozzle_diameter: Option<f64>,
    pub serial: Option<String>,
}

impl PrinterStatus {
    pub fn normalized_state(&self) -> String {
        self.state.trim().to_ascii_uppercase()
    }

    pub fn is_active_print(&self) -> bool {
        matches!(
            self.normalized_state().as_str(),
            "PRINTING" | "PAUSED" | "ATTENTION"
        )
    }

    pub fn is_ready_to_start(&self) -> bool {
        matches!(
            self.normalized_state().as_str(),
            "IDLE" | "FINISHED" | "STOPPED"
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActiveJob {
    pub id: u64,
    pub state: String,
    pub progress: f64,
    pub time_remaining_s: Option<u64>,
    pub time_printing_s: Option<u64>,
    pub file_name: Option<String>,
    pub display_name: Option<String>,
    pub file_path: Option<String>,
    pub size_bytes: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StorageInfo {
    pub name: String,
    pub path: String,
    pub available: bool,
    pub read_only: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StorageFile {
    pub name: String,
    pub display_name: String,
    pub path: String,
    pub file_type: String,
    pub size_bytes: Option<u64>,
    pub m_timestamp: Option<u64>,
    pub thumbnail_path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileListResponse {
    pub storage: String,
    pub path: String,
    pub files: Vec<StorageFile>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CameraStatus {
    pub configured: bool,
    pub streaming: bool,
    pub last_frame_at_ms: Option<i64>,
    pub last_frame_bytes: Option<usize>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActiveRecording {
    pub run_id: String,
    pub started_at_ms: i64,
    pub frame_count: u64,
    pub sample_count: u64,
    #[serde(default)]
    pub video_recording: bool,
    #[serde(default)]
    pub video_segments: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SafetyState {
    pub armed: bool,
    pub bed_clear_confirmed_at_ms: Option<i64>,
}

/// Optional live telemetry streamed by Prusa-Firmware-Buddy over UDP
/// (`Settings -> Network -> Metrics`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LiveMetrics {
    pub configured: bool,
    pub last_packet_at_ms: Option<i64>,
    pub packet_count: u64,
    pub filament_loaded: Option<bool>,
    pub filament_sensor_state: Option<String>,
    pub side_filament_loaded: Option<bool>,
    pub side_filament_sensor_state: Option<String>,
    pub fsensor_raw: Option<i64>,
    pub side_fsensor_raw: Option<i64>,
    pub loadcell: Option<f64>,
    pub pos_x: Option<f64>,
    pub pos_y: Option<f64>,
    pub pos_z: Option<f64>,
    pub loaded_filament: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertSeverity {
    Info,
    Warning,
    Critical,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HealthAlert {
    pub id: String,
    pub kind: String,
    pub severity: AlertSeverity,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_action: Option<String>,
    pub detected_at_ms: i64,
    pub updated_at_ms: i64,
    pub active: bool,
    pub acknowledged: bool,
    pub auto_paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VisionCheckSummary {
    pub checked_at_ms: i64,
    pub status: String,
    pub issue: String,
    pub confidence: f64,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HealthWatcherStatus {
    pub auto_pause_enabled: bool,
    pub vision_configured: bool,
    pub active_alerts: Vec<HealthAlert>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_vision_check: Option<VisionCheckSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatusResponse {
    pub timestamp_ms: i64,
    pub backend: String,
    pub printer_reachable: bool,
    pub last_printer_error: Option<String>,
    pub printer: PrinterStatus,
    pub job: Option<ActiveJob>,
    pub storage: StorageInfo,
    pub camera: CameraStatus,
    pub recording: Option<ActiveRecording>,
    pub safety: SafetyState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<LiveMetrics>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<HealthWatcherStatus>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SafetyUpdateRequest {
    pub armed: Option<bool>,
    pub bed_clear: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StartPrintRequest {
    pub path: String,
    #[serde(default)]
    pub bed_clear: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct InspectBedRequest {
    /// Optional target Z clearance in mm (strictly moves bed away from nozzle; never lowers clearance).
    pub target_z: Option<f64>,
    /// Optional printer model for `M862.3 P "..."` (defaults to `"COREONE"`; empty string omits check).
    pub model: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionResponse {
    pub ok: bool,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UploadResponse {
    pub ok: bool,
    pub remote_path: String,
    pub bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    InProgress,
    Finished,
    Stopped,
    Failed,
    Unknown,
}

/// Video cadence only. Capture intervals during a print are irregular.
pub const TIMELAPSE_FPS: u32 = 12;

/// One row in frames.ndjson, preserving capture time across archive copies.
#[derive(Serialize, Deserialize)]
pub struct FrameTime {
    pub name: String,
    pub timestamp_ms: i64,
}

/// One row in video.ndjson describing a stall-resilient normal-speed MP4 segment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoSegment {
    /// Relative path inside the run directory, e.g. `"video/segment_001.mp4"`.
    pub path: String,
    /// Wall-clock timestamp (Unix ms) of the first frame in this segment.
    pub started_at_ms: i64,
    /// Wall-clock timestamp (Unix ms) of the end of this segment.
    pub ended_at_ms: i64,
    /// Nominal playback duration in seconds (`frame_count / fps`).
    pub duration_s: f64,
    /// Encoded frame rate of this segment.
    pub fps: u32,
    /// Total frames written into the segment (including short jitter fills).
    pub frame_count: u64,
    /// Distinct fresh camera frames received during this segment.
    pub source_frame_count: u64,
    /// Why this segment closed (`"print_ended"`, `"camera_stall"`, `"encoder_error"`, etc.).
    pub end_reason: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunNote {
    pub timestamp_ms: i64,
    pub author: String,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunMetadata {
    pub id: String,
    pub job_id: Option<u64>,
    pub file_name: String,
    pub display_name: String,
    pub file_path: Option<String>,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub duration_s: Option<u64>,
    pub outcome: RunOutcome,
    pub final_progress: f64,
    pub max_z: Option<f64>,
    pub frame_count: u64,
    pub sample_count: u64,
    pub timelapse_ready: bool,
    #[serde(default)]
    pub video_ready: bool,
    #[serde(default)]
    pub video_segments: u32,
    #[serde(default)]
    pub alert_count: u32,
    pub rating: Option<u8>,
    pub notes: Vec<RunNote>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunListResponse {
    pub runs: Vec<RunMetadata>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunDetailResponse {
    pub run: RunMetadata,
    pub frames: Vec<String>,
    #[serde(default)]
    pub video_segments: Vec<VideoSegment>,
    #[serde(default)]
    pub alerts: Vec<HealthAlert>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TelemetryPoint {
    pub timestamp_ms: i64,
    pub state: String,
    pub progress: Option<f64>,
    pub temp_nozzle: Option<f64>,
    pub target_nozzle: Option<f64>,
    pub temp_bed: Option<f64>,
    pub target_bed: Option<f64>,
    pub axis_z: Option<f64>,
    pub fan_hotend: Option<u32>,
    pub fan_print: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TelemetryResponse {
    pub run_id: String,
    pub points: Vec<TelemetryPoint>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AddNoteRequest {
    pub author: Option<String>,
    pub text: String,
    pub outcome: Option<RunOutcome>,
    pub rating: Option<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
}
