use std::time::Duration;

use bytes::Bytes;
use reqwest::{Client, StatusCode};
use thiserror::Error;

use crate::types::{
    ActionResponse, AddNoteRequest, ErrorResponse, FileListResponse, HealthResponse,
    InspectBedRequest, RunDetailResponse, RunListResponse, RunMetadata, SafetyState,
    SafetyUpdateRequest, StartPrintRequest, StatusResponse, TelemetryResponse, UploadResponse,
    VisionCheckSummary,
};

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("daemon returned {status}: {message}")]
    Api { status: StatusCode, message: String },
}

#[derive(Clone)]
pub struct PmttmClient {
    base_url: String,
    http: Client,
}

impl PmttmClient {
    pub fn new(base_url: impl Into<String>) -> Result<Self, ClientError> {
        let http = Client::builder().timeout(Duration::from_secs(30)).build()?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            http,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    async fn parse_json<T: serde::de::DeserializeOwned>(
        resp: reqwest::Response,
    ) -> Result<T, ClientError> {
        let status = resp.status();
        if status.is_success() {
            Ok(resp.json::<T>().await?)
        } else {
            let body = resp.text().await.unwrap_or_default();
            let message = serde_json::from_str::<ErrorResponse>(&body)
                .map(|e| e.error)
                .unwrap_or_else(|_| {
                    if body.is_empty() {
                        status.to_string()
                    } else {
                        body
                    }
                });
            Err(ClientError::Api { status, message })
        }
    }

    pub async fn health(&self) -> Result<HealthResponse, ClientError> {
        let resp = self.http.get(self.url("/health")).send().await?;
        Self::parse_json(resp).await
    }

    pub async fn status(&self) -> Result<StatusResponse, ClientError> {
        let resp = self.http.get(self.url("/api/v1/status")).send().await?;
        Self::parse_json(resp).await
    }

    pub async fn list_files(&self, subpath: Option<&str>) -> Result<FileListResponse, ClientError> {
        let mut req = self.http.get(self.url("/api/v1/files"));
        if let Some(path) = subpath.filter(|p| !p.is_empty()) {
            req = req.query(&[("path", path)]);
        }
        let resp = req.send().await?;
        Self::parse_json(resp).await
    }

    pub async fn upload_file(
        &self,
        remote_name: &str,
        data: Bytes,
        overwrite: bool,
    ) -> Result<UploadResponse, ClientError> {
        let resp = self
            .http
            .post(self.url("/api/v1/files/upload"))
            .query(&[
                ("name", remote_name),
                ("overwrite", if overwrite { "true" } else { "false" }),
            ])
            .header("Content-Type", "application/octet-stream")
            .body(data)
            .send()
            .await?;
        Self::parse_json(resp).await
    }

    pub async fn set_safety(&self, req: &SafetyUpdateRequest) -> Result<SafetyState, ClientError> {
        let resp = self
            .http
            .post(self.url("/api/v1/safety"))
            .json(req)
            .send()
            .await?;
        Self::parse_json(resp).await
    }

    pub async fn start_print(
        &self,
        req: &StartPrintRequest,
    ) -> Result<ActionResponse, ClientError> {
        let resp = self
            .http
            .post(self.url("/api/v1/print/start"))
            .json(req)
            .send()
            .await?;
        Self::parse_json(resp).await
    }

    pub async fn inspect_bed(
        &self,
        req: &InspectBedRequest,
    ) -> Result<ActionResponse, ClientError> {
        let resp = self
            .http
            .post(self.url("/api/v1/inspect-bed"))
            .json(req)
            .send()
            .await?;
        Self::parse_json(resp).await
    }

    pub async fn pause_job(&self) -> Result<ActionResponse, ClientError> {
        let resp = self.http.post(self.url("/api/v1/job/pause")).send().await?;
        Self::parse_json(resp).await
    }

    pub async fn resume_job(&self) -> Result<ActionResponse, ClientError> {
        let resp = self
            .http
            .post(self.url("/api/v1/job/resume"))
            .send()
            .await?;
        Self::parse_json(resp).await
    }

    pub async fn stop_job(&self) -> Result<ActionResponse, ClientError> {
        let resp = self.http.post(self.url("/api/v1/job/stop")).send().await?;
        Self::parse_json(resp).await
    }

    pub async fn snapshot(&self) -> Result<Bytes, ClientError> {
        let resp = self
            .http
            .get(self.url("/api/v1/camera/snapshot.jpg"))
            .send()
            .await?;
        let status = resp.status();
        if status.is_success() {
            Ok(resp.bytes().await?)
        } else {
            let body = resp.text().await.unwrap_or_default();
            let message = serde_json::from_str::<ErrorResponse>(&body)
                .map(|e| e.error)
                .unwrap_or(body);
            Err(ClientError::Api { status, message })
        }
    }

    pub async fn list_runs(&self) -> Result<RunListResponse, ClientError> {
        let resp = self.http.get(self.url("/api/v1/runs")).send().await?;
        Self::parse_json(resp).await
    }

    pub async fn get_run(&self, run_id: &str) -> Result<RunDetailResponse, ClientError> {
        let resp = self
            .http
            .get(self.url(&format!("/api/v1/runs/{run_id}")))
            .send()
            .await?;
        Self::parse_json(resp).await
    }

    pub async fn get_telemetry(&self, run_id: &str) -> Result<TelemetryResponse, ClientError> {
        let resp = self
            .http
            .get(self.url(&format!("/api/v1/runs/{run_id}/telemetry")))
            .send()
            .await?;
        Self::parse_json(resp).await
    }

    pub async fn add_note(
        &self,
        run_id: &str,
        req: &AddNoteRequest,
    ) -> Result<RunMetadata, ClientError> {
        let resp = self
            .http
            .post(self.url(&format!("/api/v1/runs/{run_id}/notes")))
            .json(req)
            .send()
            .await?;
        Self::parse_json(resp).await
    }

    pub async fn ack_alert(&self, alert_id: &str) -> Result<ActionResponse, ClientError> {
        let resp = self
            .http
            .post(self.url(&format!("/api/v1/alerts/{alert_id}/ack")))
            .send()
            .await?;
        Self::parse_json(resp).await
    }

    pub async fn run_vision_check(&self) -> Result<VisionCheckSummary, ClientError> {
        let resp = self
            .http
            .post(self.url("/api/v1/health-check"))
            .send()
            .await?;
        Self::parse_json(resp).await
    }
}
