//! Optional UDP listener for Prusa-Firmware-Buddy InfluxDB line-protocol metrics
//! (configured on the printer via `Settings -> Network -> Metrics` or `M334`/`M331`).
//!
//! Captures live filament-sensor state (`fsensor`, `side_fsensor`), toolhead
//! coordinates (`pos_x`/`ipos_x`, `pos_y`/`ipos_y`, `pos_z`/`ipos_z`), loadcell
//! readings, and loaded filament metadata without opening any port unless
//! `--metrics-bind` / `PMTTM_METRICS_BIND` is set.

use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use pmttm_core::LiveMetrics;
use tokio::net::UdpSocket;
use tokio::time::Instant;
use tracing::{info, warn};

use crate::camera::now_ms;

/// Maximum age for backfilling `PrinterStatus.axis_x`/`axis_y` from UDP metrics.
const FRESH_POSITION_MS: i64 = 15_000;

/// Independent per-sensor monotonic freshness timestamps for print-health checks.
#[derive(Clone, Debug, Default)]
pub struct FilamentTelemetryFreshness {
    pub filament_loaded: Option<bool>,
    pub filament_updated_at: Option<Instant>,
    pub side_filament_loaded: Option<bool>,
    pub side_filament_updated_at: Option<Instant>,
}

#[derive(Default)]
struct MetricsInner {
    snapshot: LiveMetrics,
    filament_updated_at: Option<Instant>,
    side_filament_updated_at: Option<Instant>,
}

pub struct MetricsHub {
    configured: bool,
    local_addr: Option<SocketAddr>,
    state: RwLock<MetricsInner>,
}

impl MetricsHub {
    pub fn disabled() -> Arc<Self> {
        Arc::new(Self {
            configured: false,
            local_addr: None,
            state: RwLock::new(MetricsInner::default()),
        })
    }

    pub async fn bind(addr: SocketAddr) -> std::io::Result<Arc<Self>> {
        let socket = UdpSocket::bind(addr).await?;
        let local_addr = socket.local_addr()?;
        let hub = Arc::new(Self {
            configured: true,
            local_addr: Some(local_addr),
            state: RwLock::new(MetricsInner {
                snapshot: LiveMetrics {
                    configured: true,
                    ..Default::default()
                },
                ..Default::default()
            }),
        });
        let reader = Arc::clone(&hub);
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let mut logged_first = false;
            let mut logged_unparsed = false;
            info!(bind = %local_addr, "Buddy UDP metrics listener active");
            loop {
                match socket.recv_from(&mut buf).await {
                    Ok((n, peer)) => {
                        let text = String::from_utf8_lossy(&buf[..n]);
                        let parsed = reader.ingest_packet(&text, now_ms());
                        if parsed > 0 && !logged_first {
                            logged_first = true;
                            info!(peer = %peer, bytes = n, metrics = parsed, "received first Buddy UDP metrics packet");
                        } else if parsed == 0 && !logged_unparsed {
                            logged_unparsed = true;
                            let preview: String = text.chars().take(160).collect();
                            warn!(peer = %peer, bytes = n, preview = %preview, "received UDP datagram with no recognized InfluxDB metrics");
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "UDP metrics recv error");
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    }
                }
            }
        });
        Ok(hub)
    }

    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local_addr
    }

    pub fn snapshot(&self) -> Option<LiveMetrics> {
        if !self.configured {
            return None;
        }
        self.state.read().ok().map(|s| s.snapshot.clone())
    }

    pub fn filament_freshness(&self) -> Option<FilamentTelemetryFreshness> {
        if !self.configured {
            return None;
        }
        self.state.read().ok().map(|s| FilamentTelemetryFreshness {
            filament_loaded: s.snapshot.filament_loaded,
            filament_updated_at: s.filament_updated_at,
            side_filament_loaded: s.snapshot.side_filament_loaded,
            side_filament_updated_at: s.side_filament_updated_at,
        })
    }

    pub fn fresh_xy(&self, now: i64) -> (Option<f64>, Option<f64>) {
        if !self.configured {
            return (None, None);
        }
        let Ok(guard) = self.state.read() else {
            return (None, None);
        };
        let fresh = guard
            .snapshot
            .last_packet_at_ms
            .is_some_and(|ts| now.saturating_sub(ts) <= FRESH_POSITION_MS);
        if fresh {
            (guard.snapshot.pos_x, guard.snapshot.pos_y)
        } else {
            (None, None)
        }
    }

    pub fn ingest_packet(&self, payload: &str, timestamp_ms: i64) -> usize {
        self.ingest_packet_at(payload, timestamp_ms, Instant::now())
    }

    pub fn ingest_packet_at(&self, payload: &str, timestamp_ms: i64, now_mono: Instant) -> usize {
        let Ok(mut inner) = self.state.write() else {
            return 0;
        };
        let mut parsed_count = 0usize;
        for raw_line in payload.lines() {
            let line = strip_syslog_header(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            if let Some((metric, value)) = parse_influx_line(line) {
                parsed_count += 1;
                apply_metric(&mut inner, metric, value, now_mono);
            }
        }
        if parsed_count > 0 {
            inner.snapshot.configured = true;
            inner.snapshot.last_packet_at_ms = Some(timestamp_ms);
            inner.snapshot.packet_count = inner.snapshot.packet_count.saturating_add(1);
        }
        parsed_count
    }
}

/// Strip an optional RFC5424 syslog prefix such as
/// `<14>1 - prusa buddy - - [metrics@64164 v="5" msg="1" tm="123"] `.
fn strip_syslog_header(line: &str) -> &str {
    let trimmed = line.trim();
    if trimmed.starts_with('<')
        && let Some(end_sd) = trimmed.find("] ")
    {
        return &trimmed[end_sd + 2..];
    }
    if trimmed.starts_with('<') && trimmed.ends_with(']') {
        return "";
    }
    trimmed
}

#[derive(Debug, PartialEq)]
enum FieldValue<'a> {
    Int(i64),
    Float(f64),
    Str(&'a str),
}

impl<'a> FieldValue<'a> {
    fn as_f64(&self) -> Option<f64> {
        match *self {
            Self::Int(v) => Some(v as f64),
            Self::Float(v) => Some(v),
            Self::Str(s) => s.parse().ok(),
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::Int(v) => Some(v),
            Self::Float(v) => Some(v.round() as i64),
            Self::Str(s) => s.strip_suffix('i').unwrap_or(s).parse().ok(),
        }
    }

    fn as_text(&self) -> String {
        match *self {
            Self::Int(v) => v.to_string(),
            Self::Float(v) => format!("{v}"),
            Self::Str(s) => s.to_owned(),
        }
    }
}

/// Parse `<measurement>[,tags...] <field=val[,...]> [timestamp]`.
fn parse_influx_line(line: &str) -> Option<(&str, FieldValue<'_>)> {
    let mut parts = line.split_whitespace();
    let head = parts.next()?;
    let fields = parts.next()?;
    let measurement = head.split(',').next()?.trim();
    if measurement.is_empty() {
        return None;
    }

    // Prefer `v=` (Buddy's standard scalar field); fall back to `st=`/`value=`/first field.
    let mut fallback = None;
    for pair in split_fields(fields) {
        let Some((k, raw_v)) = pair.split_once('=') else {
            continue;
        };
        let val = parse_field_value(raw_v)?;
        if k == "v" {
            return Some((measurement, val));
        }
        if fallback.is_none() || matches!(k, "st" | "value") {
            fallback = Some(val);
        }
    }
    fallback.map(|v| (measurement, v))
}

/// Split comma-separated InfluxDB `k=v` pairs while respecting quoted strings.
fn split_fields(fields: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut start = 0;
    for (idx, ch) in fields.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                out.push(&fields[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= fields.len() {
        out.push(&fields[start..]);
    }
    out
}

fn parse_field_value(raw: &str) -> Option<FieldValue<'_>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
        return Some(FieldValue::Str(&raw[1..raw.len() - 1]));
    }
    if let Some(int_str) = raw.strip_suffix('i')
        && let Ok(v) = int_str.parse::<i64>()
    {
        return Some(FieldValue::Int(v));
    }
    if let Ok(v) = raw.parse::<i64>() {
        return Some(FieldValue::Int(v));
    }
    if let Ok(v) = raw.parse::<f64>()
        && v.is_finite()
    {
        return Some(FieldValue::Float(v));
    }
    Some(FieldValue::Str(raw))
}

fn parse_fsensor_bool(val: &FieldValue<'_>) -> Option<bool> {
    match val {
        FieldValue::Int(1) => Some(true),
        FieldValue::Int(0) => Some(false),
        FieldValue::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "ha" | "has_filament" | "loaded" => Some(true),
            "0" | "false" | "nf" | "no_filament" | "empty" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn apply_metric(inner: &mut MetricsInner, metric: &str, value: FieldValue<'_>, now_mono: Instant) {
    let st = &mut inner.snapshot;
    match metric {
        "fsensor" | "fsensor_state" | "extruder_fsensor" => {
            st.filament_loaded = parse_fsensor_bool(&value);
            st.filament_sensor_state = Some(value.as_text());
            inner.filament_updated_at = Some(now_mono);
        }
        "side_fsensor" | "side_fsensor_state" => {
            st.side_filament_loaded = parse_fsensor_bool(&value);
            st.side_filament_sensor_state = Some(value.as_text());
            inner.side_filament_updated_at = Some(now_mono);
        }
        "fsensor_raw" => {
            st.fsensor_raw = value.as_i64();
        }
        "side_fsensor_raw" => {
            st.side_fsensor_raw = value.as_i64();
        }
        "pos_x" | "ipos_x" => {
            st.pos_x = value.as_f64();
        }
        "pos_y" | "ipos_y" => {
            st.pos_y = value.as_f64();
        }
        "pos_z" | "ipos_z" => {
            st.pos_z = value.as_f64();
        }
        "loadcell" | "loadcell_value" => {
            st.loadcell = value.as_f64();
        }
        "filament" | "loaded_filament" => {
            let text = value.as_text();
            if !text.is_empty() {
                st.loaded_filament = Some(text);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_buddy_syslog_and_influx_metrics_packet() {
        let hub = MetricsHub::disabled();
        let packet = concat!(
            "<14>1 - prusa buddy - - [metrics@64164 v=\"5\" msg=\"42\" tm=\"688660699\"] \n",
            "fsensor,n=0 v=\"HAS_FILAMENT\" 57157\n",
            "side_fsensor,n=0 v=\"HA\" 57157\n",
            "fsensor_raw,n=0 v=1873381i 57157\n",
            "ipos_x v=125.4 57158\n",
            "ipos_y v=88.2 57158\n",
            "pos_z v=12.4 57158\n",
            "loadcell v=-14.5 57159\n",
            "loaded_filament v=\"PLA\" 57160\n",
        );
        hub.ingest_packet(packet, 100_000);

        let st = hub.state.read().unwrap().snapshot.clone();
        assert_eq!(st.packet_count, 1);
        assert_eq!(st.last_packet_at_ms, Some(100_000));
        assert_eq!(st.filament_loaded, Some(true));
        assert_eq!(st.filament_sensor_state.as_deref(), Some("HAS_FILAMENT"));
        assert_eq!(st.side_filament_loaded, Some(true));
        assert_eq!(st.side_filament_sensor_state.as_deref(), Some("HA"));
        assert_eq!(st.fsensor_raw, Some(1_873_381));
        assert_eq!(st.pos_x, Some(125.4));
        assert_eq!(st.pos_y, Some(88.2));
        assert_eq!(st.pos_z, Some(12.4));
        assert_eq!(st.loadcell, Some(-14.5));
        assert_eq!(st.loaded_filament.as_deref(), Some("PLA"));
    }

    #[test]
    fn handles_no_filament_and_disabled_sensor_states() {
        let hub = MetricsHub::disabled();
        hub.ingest_packet(
            "fsensor,n=0 v=\"NF\" 10\nside_fsensor,n=0 v=\"DI\" 10\n",
            1_000,
        );

        let st = hub.state.read().unwrap().snapshot.clone();
        assert_eq!(st.filament_loaded, Some(false));
        assert_eq!(st.filament_sensor_state.as_deref(), Some("NF"));
        assert_eq!(st.side_filament_loaded, None);
        assert_eq!(st.side_filament_sensor_state.as_deref(), Some("DI"));
    }

    #[test]
    fn unrelated_metrics_do_not_refresh_filament_timestamps() {
        let hub = MetricsHub::disabled();
        let t0 = Instant::now();
        hub.ingest_packet_at("fsensor,n=0 v=\"NF\" 10\n", 1_000, t0);
        let t1 = t0 + std::time::Duration::from_secs(60);
        hub.ingest_packet_at("ipos_x v=120.0 20\n", 61_000, t1);

        let guard = hub.state.read().unwrap();
        assert_eq!(guard.filament_updated_at, Some(t0));
        assert_eq!(guard.side_filament_updated_at, None);
    }
}
