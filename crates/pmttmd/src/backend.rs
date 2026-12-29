use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use pmttm_core::{ActiveJob, PrinterStatus, StorageFile, StorageInfo};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use thiserror::Error;
use tokio::sync::RwLock;

#[derive(Debug, Error)]
pub enum BackendError {
    #[error("printer HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("printer rejected request ({status}): {message}")]
    Api { status: StatusCode, message: String },
    #[error("invalid path: {0}")]
    InvalidPath(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
}

#[derive(Clone, Debug)]
pub struct PrinterPoll {
    pub printer: PrinterStatus,
    pub job: Option<ActiveJob>,
    pub storage: StorageInfo,
}

#[async_trait]
pub trait PrinterBackend: Send + Sync {
    fn kind(&self) -> &'static str;
    async fn poll(&self) -> Result<PrinterPoll, BackendError>;
    async fn list_files(&self, subpath: Option<&str>) -> Result<Vec<StorageFile>, BackendError>;
    async fn thumbnail(&self, thumb_path: &str) -> Result<(Bytes, String), BackendError>;
    async fn upload_file(
        &self,
        remote_path: &str,
        data: Bytes,
        overwrite: bool,
    ) -> Result<String, BackendError>;
    async fn start_print(&self, remote_path: &str) -> Result<(), BackendError>;
    async fn pause_job(&self, job_id: u64) -> Result<(), BackendError>;
    async fn resume_job(&self, job_id: u64) -> Result<(), BackendError>;
    async fn stop_job(&self, job_id: u64) -> Result<(), BackendError>;
}

pub fn validate_relative_path(raw: &str) -> Result<String, BackendError> {
    let trimmed = raw.trim().trim_start_matches('/');
    let trimmed = trimmed.strip_prefix("usb/").unwrap_or(trimmed);
    if trimmed.is_empty() {
        return Err(BackendError::InvalidPath("path cannot be empty".into()));
    }
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment.contains('\\') {
            return Err(BackendError::InvalidPath(format!(
                "unsafe path segment in '{raw}'"
            )));
        }
    }
    Ok(trimmed.to_owned())
}

#[derive(Clone, Default)]
struct CachedStaticInfo {
    hostname: Option<String>,
    firmware: Option<String>,
    nozzle_diameter: Option<f64>,
    serial: Option<String>,
    loaded: bool,
}

pub struct PrusaLinkBackend {
    base_url: String,
    api_key: String,
    http: Client,
    static_info: RwLock<CachedStaticInfo>,
}

impl PrusaLinkBackend {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Result<Self, BackendError> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key: api_key.into(),
            http,
            static_info: RwLock::new(CachedStaticInfo::default()),
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    async fn ensure_static_info(&self) -> CachedStaticInfo {
        {
            let guard = self.static_info.read().await;
            if guard.loaded {
                return guard.clone();
            }
        }
        let mut info = CachedStaticInfo::default();
        if let Ok(resp) = self
            .http
            .get(self.url("/api/v1/info"))
            .header("X-Api-Key", &self.api_key)
            .send()
            .await
            && resp.status().is_success()
            && let Ok(v) = resp.json::<PrusaInfo>().await
        {
            info.hostname = v.hostname;
            info.nozzle_diameter = v.nozzle_diameter;
            info.serial = v.serial;
            info.loaded = true;
        }
        if let Ok(resp) = self
            .http
            .get(self.url("/api/version"))
            .header("X-Api-Key", &self.api_key)
            .send()
            .await
            && resp.status().is_success()
            && let Ok(v) = resp.json::<PrusaVersion>().await
        {
            info.firmware = v.firmware;
            if info.hostname.is_none() {
                info.hostname = v.hostname;
            }
            if info.nozzle_diameter.is_none() {
                info.nozzle_diameter = v.nozzle_diameter;
            }
            info.loaded = true;
        }
        if info.loaded {
            let mut guard = self.static_info.write().await;
            *guard = info.clone();
        }
        info
    }

    async fn check_status(resp: reqwest::Response) -> Result<reqwest::Response, BackendError> {
        let status = resp.status();
        if status.is_success() {
            Ok(resp)
        } else {
            let body = resp.text().await.unwrap_or_default();
            let message = if body.trim().is_empty() {
                status.to_string()
            } else {
                body.trim().to_owned()
            };
            Err(BackendError::Api { status, message })
        }
    }
}

#[derive(Deserialize)]
struct PrusaVersion {
    firmware: Option<String>,
    hostname: Option<String>,
    nozzle_diameter: Option<f64>,
}

#[derive(Deserialize)]
struct PrusaInfo {
    hostname: Option<String>,
    nozzle_diameter: Option<f64>,
    serial: Option<String>,
}

#[derive(Deserialize)]
struct PrusaStatusPayload {
    printer: PrusaPrinterPayload,
    job: Option<PrusaStatusJob>,
    storage: Option<PrusaStatusStorage>,
}

#[derive(Deserialize)]
struct PrusaPrinterPayload {
    state: String,
    temp_nozzle: Option<f64>,
    target_nozzle: Option<f64>,
    temp_bed: Option<f64>,
    target_bed: Option<f64>,
    axis_x: Option<f64>,
    axis_y: Option<f64>,
    axis_z: Option<f64>,
    flow: Option<u32>,
    speed: Option<u32>,
    fan_hotend: Option<u32>,
    fan_print: Option<u32>,
}

#[derive(Deserialize)]
struct PrusaStatusJob {
    id: u64,
    progress: Option<f64>,
    time_remaining: Option<u64>,
    time_printing: Option<u64>,
}

#[derive(Deserialize)]
struct PrusaStatusStorage {
    path: String,
    name: String,
    read_only: Option<bool>,
}

#[derive(Deserialize)]
struct PrusaJobPayload {
    id: u64,
    state: Option<String>,
    progress: Option<f64>,
    time_remaining: Option<u64>,
    time_printing: Option<u64>,
    file: Option<PrusaJobFile>,
}

#[derive(Deserialize)]
struct PrusaJobFile {
    name: Option<String>,
    display_name: Option<String>,
    path: Option<String>,
    size: Option<u64>,
}

#[derive(Deserialize)]
struct PrusaStorageList {
    storage_list: Vec<PrusaStorageEntry>,
}

#[derive(Deserialize)]
struct PrusaStorageEntry {
    path: String,
    name: String,
    read_only: Option<bool>,
    available: Option<bool>,
}

#[derive(Deserialize)]
struct PrusaFileFolder {
    children: Option<Vec<PrusaFileEntry>>,
}

#[derive(Deserialize)]
struct PrusaFileEntry {
    name: String,
    display_name: Option<String>,
    #[serde(rename = "type")]
    file_type: String,
    size: Option<u64>,
    m_timestamp: Option<u64>,
    refs: Option<PrusaFileRefs>,
}

#[derive(Deserialize)]
struct PrusaFileRefs {
    thumbnail: Option<String>,
    icon: Option<String>,
}

#[async_trait]
impl PrinterBackend for PrusaLinkBackend {
    fn kind(&self) -> &'static str {
        "prusalink"
    }

    async fn poll(&self) -> Result<PrinterPoll, BackendError> {
        let resp = Self::check_status(
            self.http
                .get(self.url("/api/v1/status"))
                .header("X-Api-Key", &self.api_key)
                .send()
                .await?,
        )
        .await?;
        let raw: PrusaStatusPayload = resp.json().await?;
        let static_info = self.ensure_static_info().await;

        let printer = PrinterStatus {
            state: raw.printer.state.clone(),
            temp_nozzle: raw.printer.temp_nozzle,
            target_nozzle: raw.printer.target_nozzle,
            temp_bed: raw.printer.temp_bed,
            target_bed: raw.printer.target_bed,
            axis_x: raw.printer.axis_x,
            axis_y: raw.printer.axis_y,
            axis_z: raw.printer.axis_z,
            flow: raw.printer.flow,
            speed: raw.printer.speed,
            fan_hotend: raw.printer.fan_hotend,
            fan_print: raw.printer.fan_print,
            hostname: static_info.hostname,
            firmware: static_info.firmware,
            nozzle_diameter: static_info.nozzle_diameter,
            serial: static_info.serial,
        };

        let mut job = raw.job.map(|j| ActiveJob {
            id: j.id,
            state: raw.printer.state.clone(),
            progress: j.progress.unwrap_or(0.0),
            time_remaining_s: j.time_remaining,
            time_printing_s: j.time_printing,
            file_name: None,
            display_name: None,
            file_path: None,
            size_bytes: None,
        });

        if job.is_some()
            && let Ok(job_resp) = self
                .http
                .get(self.url("/api/v1/job"))
                .header("X-Api-Key", &self.api_key)
                .send()
                .await
            && job_resp.status() == StatusCode::OK
            && let Ok(full) = job_resp.json::<PrusaJobPayload>().await
        {
            job = Some(ActiveJob {
                id: full.id,
                state: full.state.unwrap_or_else(|| raw.printer.state.clone()),
                progress: full.progress.unwrap_or(0.0),
                time_remaining_s: full.time_remaining,
                time_printing_s: full.time_printing,
                file_name: full.file.as_ref().and_then(|f| f.name.clone()),
                display_name: full.file.as_ref().and_then(|f| f.display_name.clone()),
                file_path: full.file.as_ref().and_then(|f| f.path.clone()),
                size_bytes: full.file.as_ref().and_then(|f| f.size),
            });
        }

        let mut storage = raw
            .storage
            .map(|s| StorageInfo {
                name: s.name,
                path: s.path,
                available: true,
                read_only: s.read_only.unwrap_or(false),
            })
            .unwrap_or_else(|| StorageInfo {
                name: "usb".into(),
                path: "/usb/".into(),
                available: false,
                read_only: false,
            });

        if let Ok(st_resp) = self
            .http
            .get(self.url("/api/v1/storage"))
            .header("X-Api-Key", &self.api_key)
            .send()
            .await
            && st_resp.status().is_success()
            && let Ok(list) = st_resp.json::<PrusaStorageList>().await
            && let Some(usb) = list
                .storage_list
                .into_iter()
                .find(|s| s.name.eq_ignore_ascii_case("usb") || s.path.contains("usb"))
        {
            storage = StorageInfo {
                name: usb.name,
                path: usb.path,
                available: usb.available.unwrap_or(false),
                read_only: usb.read_only.unwrap_or(false),
            };
        }

        Ok(PrinterPoll {
            printer,
            job,
            storage,
        })
    }

    async fn list_files(&self, subpath: Option<&str>) -> Result<Vec<StorageFile>, BackendError> {
        let prefix = match subpath.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => Some(validate_relative_path(p)?),
            None => None,
        };
        let url = match &prefix {
            Some(p) => self.url(&format!(
                "/api/v1/files/usb/{}",
                encode_url_path_segments(p)
            )),
            None => self.url("/api/v1/files/usb"),
        };
        let resp = Self::check_status(
            self.http
                .get(url)
                .header("X-Api-Key", &self.api_key)
                .send()
                .await?,
        )
        .await?;
        let folder: PrusaFileFolder = resp.json().await?;
        let files = folder
            .children
            .unwrap_or_default()
            .into_iter()
            .map(|c| {
                let path = match &prefix {
                    Some(p) => format!("{p}/{}", c.name),
                    None => c.name.clone(),
                };
                let display_name = c.display_name.unwrap_or_else(|| c.name.clone());
                let thumbnail_path = c.refs.and_then(|r| r.thumbnail.or(r.icon));
                StorageFile {
                    name: c.name,
                    display_name,
                    path,
                    file_type: c.file_type,
                    size_bytes: c.size,
                    m_timestamp: c.m_timestamp,
                    thumbnail_path,
                }
            })
            .collect();
        Ok(files)
    }

    async fn thumbnail(&self, thumb_path: &str) -> Result<(Bytes, String), BackendError> {
        if !thumb_path.starts_with("/thumb/") || thumb_path.contains("..") {
            return Err(BackendError::InvalidPath(
                "thumbnail path must start with /thumb/".into(),
            ));
        }
        let resp = Self::check_status(
            self.http
                .get(self.url(thumb_path))
                .header("X-Api-Key", &self.api_key)
                .send()
                .await?,
        )
        .await?;
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("image/png")
            .to_owned();
        let bytes = resp.bytes().await?;
        Ok((bytes, ct))
    }

    async fn upload_file(
        &self,
        remote_path: &str,
        data: Bytes,
        overwrite: bool,
    ) -> Result<String, BackendError> {
        let clean = validate_relative_path(remote_path)?;
        let encoded = encode_url_path_segments(&clean);
        let mut req = self
            .http
            .put(self.url(&format!("/api/v1/files/usb/{encoded}")))
            .header("X-Api-Key", &self.api_key)
            .header("Content-Type", "application/octet-stream")
            .header("Print-After-Upload", "?0")
            .body(data);
        if overwrite {
            req = req.header("Overwrite", "?1");
        }
        Self::check_status(req.send().await?).await?;
        Ok(clean)
    }

    async fn start_print(&self, remote_path: &str) -> Result<(), BackendError> {
        let clean = validate_relative_path(remote_path)?;
        let encoded = encode_url_path_segments(&clean);
        let resp = self
            .http
            .post(self.url(&format!("/api/v1/files/usb/{encoded}")))
            .header("X-Api-Key", &self.api_key)
            .send()
            .await?;
        Self::check_status(resp).await?;
        Ok(())
    }

    async fn pause_job(&self, job_id: u64) -> Result<(), BackendError> {
        let resp = self
            .http
            .put(self.url(&format!("/api/v1/job/{job_id}/pause")))
            .header("X-Api-Key", &self.api_key)
            .send()
            .await?;
        Self::check_status(resp).await?;
        Ok(())
    }

    async fn resume_job(&self, job_id: u64) -> Result<(), BackendError> {
        let resp = self
            .http
            .put(self.url(&format!("/api/v1/job/{job_id}/resume")))
            .header("X-Api-Key", &self.api_key)
            .send()
            .await?;
        Self::check_status(resp).await?;
        Ok(())
    }

    async fn stop_job(&self, job_id: u64) -> Result<(), BackendError> {
        let resp = self
            .http
            .delete(self.url(&format!("/api/v1/job/{job_id}")))
            .header("X-Api-Key", &self.api_key)
            .send()
            .await?;
        Self::check_status(resp).await?;
        Ok(())
    }
}

/// Deterministic in-memory simulated CORE One+ for tests and offline UI dev.
pub struct MockPrinterBackend {
    inner: Mutex<MockState>,
    progress_per_poll: f64,
}

struct MockFile {
    display_name: String,
    size_bytes: u64,
    m_timestamp: u64,
}

struct MockState {
    state: String,
    next_job_id: u64,
    job: Option<ActiveJob>,
    axis_z: f64,
    temp_nozzle: f64,
    target_nozzle: f64,
    temp_bed: f64,
    target_bed: f64,
    files: BTreeMap<String, MockFile>,
}

impl MockPrinterBackend {
    pub fn new(progress_per_poll: f64) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut files = BTreeMap::new();
        files.insert(
            "SPATUL~1.BGC".into(),
            MockFile {
                display_name: "Spatula_Printables_QOI_0.4n_0.2mm_PLA_COREONE_20m.bgcode".into(),
                size_bytes: 612_570,
                m_timestamp: now,
            },
        );
        files.insert(
            "BENCHY~2.BGC".into(),
            MockFile {
                display_name: "Benchy_Rules_0.4n_0.2mm_PLA_COREONE_14m.bgcode".into(),
                size_bytes: 1_056_468,
                m_timestamp: now,
            },
        );
        Self {
            inner: Mutex::new(MockState {
                state: "IDLE".into(),
                next_job_id: 1,
                job: None,
                axis_z: 168.0,
                temp_nozzle: 26.0,
                target_nozzle: 0.0,
                temp_bed: 24.5,
                target_bed: 0.0,
                files,
            }),
            progress_per_poll: progress_per_poll.max(0.5),
        }
    }
}

#[async_trait]
impl PrinterBackend for MockPrinterBackend {
    fn kind(&self) -> &'static str {
        "mock"
    }

    async fn poll(&self) -> Result<PrinterPoll, BackendError> {
        let mut st = self.inner.lock().expect("mock lock");
        if st.state == "PRINTING" {
            st.temp_nozzle = 215.0;
            st.target_nozzle = 215.0;
            st.temp_bed = 60.0;
            st.target_bed = 60.0;
            let mut next_z = None;
            let mut finished = false;
            if let Some(job) = st.job.as_mut() {
                job.progress = (job.progress + self.progress_per_poll).min(100.0);
                job.time_printing_s = Some(job.time_printing_s.unwrap_or(0) + 2);
                let remaining_frac = ((100.0 - job.progress) / 100.0).max(0.0);
                job.time_remaining_s = Some((remaining_frac * 600.0) as u64);
                next_z = Some(((job.progress / 10.0).floor() + 1.0) * 0.2);
                finished = job.progress >= 100.0;
            }
            if let Some(z) = next_z {
                st.axis_z = z;
            }
            if finished {
                st.state = "FINISHED".into();
                st.target_nozzle = 0.0;
                st.target_bed = 0.0;
                st.axis_z = 168.0;
                st.job = None;
            }
        }
        let fan_print = if st.state == "PRINTING" && st.axis_z >= 0.4 {
            3600
        } else {
            0
        };
        let fan_hotend = if st.temp_nozzle > 50.0 { 5200 } else { 0 };
        let printer = PrinterStatus {
            state: st.state.clone(),
            temp_nozzle: Some(st.temp_nozzle),
            target_nozzle: Some(st.target_nozzle),
            temp_bed: Some(st.temp_bed),
            target_bed: Some(st.target_bed),
            axis_x: Some(125.0),
            axis_y: Some(110.0),
            axis_z: Some(st.axis_z),
            flow: Some(100),
            speed: Some(100),
            fan_hotend: Some(fan_hotend),
            fan_print: Some(fan_print),
            hostname: Some("prusa-core-one-mock".into()),
            firmware: Some("mock-8.0.0".into()),
            nozzle_diameter: Some(0.40),
            serial: Some("MOCK-CORE-ONE-PLUS".into()),
        };
        Ok(PrinterPoll {
            printer,
            job: st.job.clone(),
            storage: StorageInfo {
                name: "usb".into(),
                path: "/usb/".into(),
                available: true,
                read_only: false,
            },
        })
    }

    async fn list_files(&self, _subpath: Option<&str>) -> Result<Vec<StorageFile>, BackendError> {
        let st = self.inner.lock().expect("mock lock");
        Ok(st
            .files
            .iter()
            .map(|(name, meta)| StorageFile {
                name: name.clone(),
                display_name: meta.display_name.clone(),
                path: name.clone(),
                file_type: "PRINT_FILE".into(),
                size_bytes: Some(meta.size_bytes),
                m_timestamp: Some(meta.m_timestamp),
                thumbnail_path: None,
            })
            .collect())
    }

    async fn thumbnail(&self, _thumb_path: &str) -> Result<(Bytes, String), BackendError> {
        Err(BackendError::NotFound("mock has no thumbnails".into()))
    }

    async fn upload_file(
        &self,
        remote_path: &str,
        data: Bytes,
        overwrite: bool,
    ) -> Result<String, BackendError> {
        let clean = validate_relative_path(remote_path)?;
        let mut st = self.inner.lock().expect("mock lock");
        if !overwrite && st.files.contains_key(&clean) {
            return Err(BackendError::Conflict(format!(
                "file '{clean}' already exists"
            )));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        st.files.insert(
            clean.clone(),
            MockFile {
                display_name: clean.clone(),
                size_bytes: data.len() as u64,
                m_timestamp: now,
            },
        );
        Ok(clean)
    }

    async fn start_print(&self, remote_path: &str) -> Result<(), BackendError> {
        let clean = validate_relative_path(remote_path)?;
        let mut st = self.inner.lock().expect("mock lock");
        if matches!(st.state.as_str(), "PRINTING" | "PAUSED" | "ATTENTION") {
            return Err(BackendError::Conflict(format!(
                "printer is currently {}",
                st.state
            )));
        }
        let (key, display_name, size_bytes) = st
            .files
            .iter()
            .find(|(k, v)| k.as_str() == clean || v.display_name == clean)
            .map(|(k, v)| (k.clone(), v.display_name.clone(), v.size_bytes))
            .ok_or_else(|| BackendError::NotFound(format!("file '{clean}' not on usb")))?;
        let job_id = st.next_job_id;
        st.next_job_id += 1;
        st.state = "PRINTING".into();
        st.axis_z = 0.2;
        st.temp_nozzle = 215.0;
        st.target_nozzle = 215.0;
        st.temp_bed = 60.0;
        st.target_bed = 60.0;
        st.job = Some(ActiveJob {
            id: job_id,
            state: "PRINTING".into(),
            progress: 0.0,
            time_remaining_s: Some(600),
            time_printing_s: Some(0),
            file_name: Some(key),
            display_name: Some(display_name),
            file_path: Some("/usb".into()),
            size_bytes: Some(size_bytes),
        });
        Ok(())
    }

    async fn pause_job(&self, job_id: u64) -> Result<(), BackendError> {
        let mut st = self.inner.lock().expect("mock lock");
        if st.job.as_ref().map(|j| j.id) != Some(job_id) {
            return Err(BackendError::NotFound(format!("job {job_id} not active")));
        }
        st.state = "PAUSED".into();
        if let Some(j) = st.job.as_mut() {
            j.state = "PAUSED".into();
        }
        Ok(())
    }

    async fn resume_job(&self, job_id: u64) -> Result<(), BackendError> {
        let mut st = self.inner.lock().expect("mock lock");
        if st.job.as_ref().map(|j| j.id) != Some(job_id) {
            return Err(BackendError::NotFound(format!("job {job_id} not active")));
        }
        st.state = "PRINTING".into();
        if let Some(j) = st.job.as_mut() {
            j.state = "PRINTING".into();
        }
        Ok(())
    }

    async fn stop_job(&self, job_id: u64) -> Result<(), BackendError> {
        let mut st = self.inner.lock().expect("mock lock");
        if st.job.as_ref().map(|j| j.id) != Some(job_id) {
            return Err(BackendError::NotFound(format!("job {job_id} not active")));
        }
        st.state = "STOPPED".into();
        st.target_nozzle = 0.0;
        st.target_bed = 0.0;
        st.job = None;
        Ok(())
    }
}

/// Percent-encode each `/`-delimited path segment using RFC 3986 unreserved
/// characters so filenames containing `#`, `?`, `%`, or spaces are not
/// truncated or misinterpreted as URL fragments/queries.
fn encode_url_path_segments(clean: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(clean.len());
    for (idx, seg) in clean.split('/').enumerate() {
        if idx > 0 {
            out.push('/');
        }
        for &b in seg.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                out.push(b as char);
            } else {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::encode_url_path_segments;

    #[test]
    fn encodes_reserved_characters_per_segment_while_preserving_slashes() {
        assert_eq!(
            encode_url_path_segments("sub/Bracket #2 (100%)?.bgcode"),
            "sub/Bracket%20%232%20%28100%25%29%3F.bgcode"
        );
        assert_eq!(encode_url_path_segments("SPATUL~1.BGC"), "SPATUL~1.BGC");
    }
}
