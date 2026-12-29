//! Local 3D model (STL / 3MF / OBJ / STEP) slicing via PrusaSlicer CLI into
//! `.bgcode` (default) or ASCII `.gcode`, plus metadata extraction.
//!
//! Subprocess invocations never use a shell, drain stdout and stderr
//! concurrently into bounded tail buffers, enforce a hard wall-clock timeout
//! (plus optional cooperative cancellation), write to an atomic sibling temp
//! file, and clean up temporary files/directories on every exit path.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use flate2::read::ZlibDecoder;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default wall-clock timeout for a single PrusaSlicer invocation (5 minutes).
pub const DEFAULT_SLICE_TIMEOUT_SECS: u64 = 300;

/// Maximum bytes retained from the tail of each child output stream.
const MAX_OUTPUT_TAIL_BYTES: usize = 64 * 1024;
/// Maximum uncompressed size accepted for a single `.bgcode` metadata block.
const MAX_METADATA_BLOCK_BYTES: usize = 1024 * 1024;
/// Upper bound on `.bgcode` blocks scanned to guard against corrupted streams.
const MAX_BGCODE_BLOCKS: usize = 100_000;
/// Polling cadence while waiting for child exit / timeout / cancellation.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Bounded wait when collecting stdout/stderr reader threads after child exit.
const PIPE_DRAIN_AFTER_EXIT: Duration = Duration::from_millis(500);
/// Bounded wait when collecting stdout/stderr reader threads after killing child.
const PIPE_DRAIN_AFTER_KILL: Duration = Duration::from_millis(200);

const BGCODE_MAGIC: &[u8; 4] = b"GCDE";
const SLICEABLE_EXTENSIONS: &[&str] = &["stl", "3mf", "obj", "step", "stp", "amf"];
const PRINTABLE_EXTENSIONS: &[&str] = &["bgcode", "bgc", "gcode", "gco", "g"];
const SLICER_CANDIDATES: &[&str] = &["prusa-slicer", "prusa-slicer-console", "prusaslicer"];

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum SlicerError {
    #[error("{0}")]
    InvalidInput(String),
    #[error("{0}")]
    SlicerNotFound(String),
    #[error("failed to launch PrusaSlicer ({bin}): {source}")]
    SpawnFailed { bin: PathBuf, source: io::Error },
    #[error("PrusaSlicer exited with {code:?}: {output}")]
    SlicerFailed { code: Option<i32>, output: String },
    #[error("PrusaSlicer timed out after {timeout_s}s{detail}", detail = format_optional_detail(.output))]
    TimedOut { timeout_s: u64, output: String },
    #[error("slicing cancelled")]
    Cancelled,
    #[error("invalid slicer output: {0}")]
    InvalidOutput(String),
    #[error("{context}: {source}")]
    Io { context: String, source: io::Error },
}

fn format_optional_detail(output: &str) -> String {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        format!(": {trimmed}")
    }
}

/// Parameters for a single local PrusaSlicer CLI invocation.
#[derive(Clone, Debug)]
pub struct SliceRequest {
    pub input: PathBuf,
    pub output: Option<PathBuf>,
    pub slicer_bin: Option<PathBuf>,
    pub config_paths: Vec<PathBuf>,
    pub printer_profile: Option<String>,
    pub print_profile: Option<String>,
    pub material_profile: Option<String>,
    pub datadir: Option<PathBuf>,
    pub binary_gcode: bool,
    pub layer_height: Option<f64>,
    pub fill_density: Option<String>,
    pub perimeters: Option<u32>,
    pub brim_width: Option<f64>,
    pub supports: Option<bool>,
    pub center: Option<(f64, f64)>,
    pub scale: Option<f64>,
    pub timeout: Duration,
    pub extra_args: Vec<String>,
}

impl SliceRequest {
    pub fn new(input: PathBuf) -> Self {
        Self {
            input,
            output: None,
            slicer_bin: None,
            config_paths: Vec::new(),
            printer_profile: None,
            print_profile: None,
            material_profile: None,
            datadir: None,
            binary_gcode: true,
            layer_height: None,
            fill_density: None,
            perimeters: None,
            brim_width: None,
            supports: None,
            center: None,
            scale: None,
            timeout: Duration::from_secs(DEFAULT_SLICE_TIMEOUT_SECS),
            extra_args: Vec::new(),
        }
    }
}

/// Summary metadata extracted from a produced `.bgcode` or ASCII `.gcode` file.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SliceMetadata {
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub printer_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filament_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nozzle_diameter: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer_height: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_density: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nozzle_temp_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bed_temp_c: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_layer_z: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filament_used_g: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filament_used_mm: Option<f64>,
}

impl SliceMetadata {
    /// Compact one-line summary for CLI and desktop status banners.
    pub fn short_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(model) = &self.printer_model {
            parts.push(model.clone());
        }
        if let Some(mat) = &self.filament_type {
            parts.push(mat.clone());
        }
        if let Some(lh) = self.layer_height {
            parts.push(format!("{lh:.2}mm"));
        }
        if let Some(est) = &self.estimated_time {
            parts.push(format!("est {est}"));
        }
        if let Some(g) = self.filament_used_g {
            parts.push(format!("{g:.1}g"));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" · "))
        }
    }
}

/// Output summary returned after a successful slice.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SliceResult {
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub slicer_bin: PathBuf,
    pub binary_gcode: bool,
    pub bytes: u64,
    pub duration_ms: u64,
    pub metadata: SliceMetadata,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Return `true` if `path` has a recognized 3D model extension sliceable by PrusaSlicer.
pub fn is_sliceable_model(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            SLICEABLE_EXTENSIONS
                .iter()
                .any(|cand| ext.eq_ignore_ascii_case(cand))
        })
}

/// Return `true` if `path` is a `.3mf` project archive (which may embed slicer settings).
pub fn is_3mf_project(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("3mf"))
}

/// Return `true` if `path` has a directly printable G-code / binary G-code extension.
pub fn is_printable_gcode(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            PRINTABLE_EXTENSIONS
                .iter()
                .any(|cand| ext.eq_ignore_ascii_case(cand))
        })
}

/// Derive the default sibling `.bgcode` or `.gcode` path for `model_path`.
pub fn default_output_path(model_path: &Path, binary_gcode: bool) -> PathBuf {
    let parent = model_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(default_output_filename(model_path, binary_gcode))
}

fn default_output_filename(model_path: &Path, binary_gcode: bool) -> OsString {
    let ext = if binary_gcode { "bgcode" } else { "gcode" };
    let stem = model_path
        .file_stem()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| OsStr::new("sliced"));
    let mut name = stem.to_os_string();
    name.push(".");
    name.push(ext);
    name
}

/// Parse a `X,Y` bed center specification (e.g. `"125,110"`).
pub fn parse_center_xy(raw: &str) -> Result<(f64, f64), String> {
    let mut parts = raw.split(',');
    let x_str = parts
        .next()
        .ok_or_else(|| "center must be formatted as X,Y (e.g. 125,110)".to_owned())?
        .trim();
    let y_str = parts
        .next()
        .ok_or_else(|| "center must be formatted as X,Y (e.g. 125,110)".to_owned())?
        .trim();
    if parts.next().is_some() {
        return Err("center must contain exactly two comma-separated coordinates (X,Y)".to_owned());
    }
    let x: f64 = x_str
        .parse()
        .map_err(|_| format!("invalid center X coordinate: {x_str:?}"))?;
    let y: f64 = y_str
        .parse()
        .map_err(|_| format!("invalid center Y coordinate: {y_str:?}"))?;
    if !x.is_finite() || !y.is_finite() {
        return Err("center coordinates must be finite numbers".to_owned());
    }
    Ok((x, y))
}

/// Locate the PrusaSlicer CLI binary, using `explicit` if supplied or searching `PATH`.
pub fn resolve_slicer_bin(explicit: Option<&Path>) -> Result<PathBuf, SlicerError> {
    if let Some(bin) = explicit {
        let trimmed = trim_path(bin);
        let Some(bin) = trimmed else {
            return Err(SlicerError::InvalidInput(
                "slicer binary path cannot be empty".into(),
            ));
        };
        if has_path_separator(&bin) {
            let meta = fs::metadata(&bin).map_err(|e| {
                SlicerError::SlicerNotFound(format!(
                    "configured PrusaSlicer executable '{}' is not accessible: {e}",
                    bin.display()
                ))
            })?;
            if !meta.is_file() {
                return Err(SlicerError::SlicerNotFound(format!(
                    "configured PrusaSlicer path '{}' is not a file",
                    bin.display()
                )));
            }
            if !is_executable_file(&bin, &meta) {
                return Err(SlicerError::SlicerNotFound(format!(
                    "configured PrusaSlicer path '{}' is not executable",
                    bin.display()
                )));
            }
            return Ok(bin);
        }
        return find_on_path(&bin).ok_or_else(|| {
            SlicerError::SlicerNotFound(format!(
                "PrusaSlicer executable '{}' not found on PATH (pass --slicer or set PMTTM_SLICER_BIN)",
                bin.display()
            ))
        });
    }

    for candidate in SLICER_CANDIDATES {
        if let Some(found) = find_on_path(Path::new(candidate)) {
            return Ok(found);
        }
    }

    #[cfg(target_os = "macos")]
    for mac_path in [
        "/Applications/Original Prusa Drivers/PrusaSlicer.app/Contents/MacOS/PrusaSlicer",
        "/Applications/PrusaSlicer.app/Contents/MacOS/PrusaSlicer",
    ] {
        let p = Path::new(mac_path);
        if let Ok(meta) = fs::metadata(p)
            && meta.is_file()
            && is_executable_file(p, &meta)
        {
            return Ok(p.to_path_buf());
        }
    }

    Err(SlicerError::SlicerNotFound(
        "PrusaSlicer executable not found on PATH (tried prusa-slicer, prusa-slicer-console, prusaslicer); install PrusaSlicer or pass --slicer / PMTTM_SLICER_BIN".into(),
    ))
}

/// Slice a 3D model into `.bgcode` (default) or `.gcode` via PrusaSlicer CLI.
pub fn slice_model(req: &SliceRequest) -> Result<SliceResult, SlicerError> {
    slice_model_with_cancel(req, None)
}

/// Slice a 3D model with optional cooperative cancellation flag.
pub fn slice_model_with_cancel(
    req: &SliceRequest,
    cancel: Option<&AtomicBool>,
) -> Result<SliceResult, SlicerError> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(SlicerError::Cancelled);
    }

    validate_input_model(&req.input)?;
    let config_paths = validate_config_paths(&req.config_paths)?;
    let normalized_fill = match req.fill_density.as_deref() {
        Some(raw) => Some(normalize_fill_density(raw)?),
        None => None,
    };
    validate_numeric_options(req)?;
    validate_profile_names(req)?;
    validate_extra_args(&req.extra_args)?;

    let output_path = resolve_output_path(&req.input, req.output.as_deref(), req.binary_gcode)?;
    reject_output_collision(&output_path, &req.input, &config_paths)?;

    let slicer_bin = resolve_slicer_bin(req.slicer_bin.as_deref())?;

    let output_parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(output_parent).map_err(|source| SlicerError::Io {
        context: format!(
            "failed to create output directory {}",
            output_parent.display()
        ),
        source,
    })?;

    let mut warnings = Vec::new();
    let has_profiles = req.printer_profile.is_some()
        || req.print_profile.is_some()
        || req.material_profile.is_some();
    if config_paths.is_empty() && !has_profiles && !is_3mf_project(&req.input) {
        warnings.push(
            "No --config .ini or --printer-profile supplied for non-3MF model; PrusaSlicer will use its built-in default profile."
                .to_owned(),
        );
    }

    // Use an isolated temporary --datadir when loading standalone .ini configs
    // without installed profile presets so slicing stays reproducible and never
    // touches or requires ~/.config/PrusaSlicer.
    let mut temp_datadir_guard = TempDirGuard::none();
    let effective_datadir = if let Some(dir) = req.datadir.as_deref().and_then(trim_path) {
        Some(dir)
    } else if !config_paths.is_empty() && !has_profiles {
        let dir = create_temp_datadir()?;
        temp_datadir_guard = TempDirGuard::new(dir.clone());
        Some(dir)
    } else {
        None
    };

    let tmp_output = make_temp_output_path(output_parent, req.binary_gcode);
    let mut temp_output_guard = TempFileGuard::new(tmp_output.clone());

    let args = build_slicer_args(
        req,
        &config_paths,
        effective_datadir.as_deref(),
        normalized_fill.as_deref(),
        &tmp_output,
    );

    let start = Instant::now();
    let run_outcome = run_slicer_process(&slicer_bin, &args, req.timeout, cancel)?;
    let duration_ms = start.elapsed().as_millis() as u64;

    if !run_outcome.success {
        return Err(SlicerError::SlicerFailed {
            code: run_outcome.code,
            output: run_outcome.combined_tail,
        });
    }

    let tmp_meta = fs::metadata(&tmp_output).map_err(|_| {
        SlicerError::InvalidOutput(format!(
            "PrusaSlicer exited cleanly but did not create expected output file{}",
            format_optional_detail(&run_outcome.combined_tail)
        ))
    })?;
    if !tmp_meta.is_file() || tmp_meta.len() == 0 {
        return Err(SlicerError::InvalidOutput(
            "PrusaSlicer produced an empty output file".into(),
        ));
    }
    let bytes = tmp_meta.len();

    let (metadata, parse_warnings) = parse_and_validate_output(&tmp_output, req.binary_gcode)?;
    warnings.extend(parse_warnings);

    fs::rename(&tmp_output, &output_path).map_err(|source| SlicerError::Io {
        context: format!(
            "failed to move sliced output into place at {}",
            output_path.display()
        ),
        source,
    })?;
    temp_output_guard.disarm();
    drop(temp_datadir_guard);

    Ok(SliceResult {
        input_path: req.input.clone(),
        output_path,
        slicer_bin,
        binary_gcode: req.binary_gcode,
        bytes,
        duration_ms,
        metadata,
        warnings,
    })
}

/// Inspect an existing `.bgcode` or ASCII `.gcode` file and extract summary metadata.
pub fn parse_gcode_metadata(path: &Path) -> Result<(SliceMetadata, Vec<String>), SlicerError> {
    let mut file = File::open(path).map_err(|source| SlicerError::Io {
        context: format!("failed to open {}", path.display()),
        source,
    })?;
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic).map_err(|source| SlicerError::Io {
        context: format!("failed to read {}", path.display()),
        source,
    })?;
    if n == 0 {
        return Err(SlicerError::InvalidOutput("file is empty".into()));
    }
    if n == 4 && &magic == BGCODE_MAGIC {
        parse_bgcode_metadata(path)
    } else {
        Ok((parse_ascii_gcode_metadata(path)?, Vec::new()))
    }
}

fn parse_and_validate_output(
    path: &Path,
    expect_binary: bool,
) -> Result<(SliceMetadata, Vec<String>), SlicerError> {
    let mut file = File::open(path).map_err(|source| SlicerError::Io {
        context: format!("failed to read sliced output {}", path.display()),
        source,
    })?;
    let mut head = [0u8; 4];
    let n = file.read(&mut head).map_err(|source| SlicerError::Io {
        context: format!("failed to read header of {}", path.display()),
        source,
    })?;
    let is_bgcode = n == 4 && &head == BGCODE_MAGIC;

    if expect_binary && !is_bgcode {
        return Err(SlicerError::InvalidOutput(
            "expected binary G-code (GCDE header), but PrusaSlicer wrote non-binary output (use --ascii-gcode for text .gcode)".into(),
        ));
    }
    if !expect_binary && is_bgcode {
        return Err(SlicerError::InvalidOutput(
            "expected ASCII G-code (--ascii-gcode), but PrusaSlicer wrote binary GCDE output"
                .into(),
        ));
    }

    if is_bgcode {
        parse_bgcode_metadata(path)
    } else {
        Ok((parse_ascii_gcode_metadata(path)?, Vec::new()))
    }
}

fn validate_input_model(input: &Path) -> Result<(), SlicerError> {
    if input.as_os_str().is_empty() {
        return Err(SlicerError::InvalidInput(
            "input model path cannot be empty".into(),
        ));
    }
    if !is_sliceable_model(input) {
        return Err(SlicerError::InvalidInput(format!(
            "unsupported model file '{}': expected one of .stl, .3mf, .obj, .step, .stp, .amf",
            input.display()
        )));
    }
    let meta = fs::metadata(input).map_err(|e| {
        SlicerError::InvalidInput(format!(
            "input model '{}' is not readable: {e}",
            input.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(SlicerError::InvalidInput(format!(
            "input model '{}' is not a regular file",
            input.display()
        )));
    }
    if meta.len() == 0 {
        return Err(SlicerError::InvalidInput(format!(
            "input model '{}' is empty",
            input.display()
        )));
    }
    Ok(())
}

fn validate_config_paths(raw_paths: &[PathBuf]) -> Result<Vec<PathBuf>, SlicerError> {
    let mut out = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let Some(path) = trim_path(raw) else {
            continue;
        };
        let meta = fs::metadata(&path).map_err(|e| {
            SlicerError::InvalidInput(format!(
                "slicer config '{}' is not readable: {e}",
                path.display()
            ))
        })?;
        if !meta.is_file() {
            return Err(SlicerError::InvalidInput(format!(
                "slicer config '{}' is not a regular file",
                path.display()
            )));
        }
        out.push(path);
    }
    Ok(out)
}

fn normalize_fill_density(raw: &str) -> Result<String, SlicerError> {
    let trimmed = raw.trim();
    let numeric = trimmed.strip_suffix('%').unwrap_or(trimmed).trim();
    let value: f64 = numeric.parse().map_err(|_| {
        SlicerError::InvalidInput(format!(
            "invalid --fill-density {raw:?}: expected a percentage between 0 and 100 (e.g. 15%)"
        ))
    })?;
    if !value.is_finite() || !(0.0..=100.0).contains(&value) {
        return Err(SlicerError::InvalidInput(format!(
            "invalid --fill-density {raw:?}: percentage must be between 0 and 100"
        )));
    }
    Ok(format!("{value}%"))
}

fn validate_numeric_options(req: &SliceRequest) -> Result<(), SlicerError> {
    if let Some(lh) = req.layer_height
        && (!lh.is_finite() || lh <= 0.0 || lh > 2.0)
    {
        return Err(SlicerError::InvalidInput(format!(
            "invalid --layer-height {lh}: expected a finite value in (0, 2.0] mm"
        )));
    }
    if let Some(perim) = req.perimeters
        && (perim == 0 || perim > 100)
    {
        return Err(SlicerError::InvalidInput(format!(
            "invalid --perimeters {perim}: expected an integer in 1..=100"
        )));
    }
    if let Some(brim) = req.brim_width
        && (!brim.is_finite() || !(0.0..=100.0).contains(&brim))
    {
        return Err(SlicerError::InvalidInput(format!(
            "invalid --brim-width {brim}: expected a finite value in [0, 100] mm"
        )));
    }
    if let Some((x, y)) = req.center
        && (!x.is_finite() || !y.is_finite())
    {
        return Err(SlicerError::InvalidInput(
            "invalid --center: coordinates must be finite numbers".into(),
        ));
    }
    if let Some(scale) = req.scale
        && (!scale.is_finite() || scale <= 0.0 || scale > 100.0)
    {
        return Err(SlicerError::InvalidInput(format!(
            "invalid --scale {scale}: expected a finite positive scale factor in (0, 100]"
        )));
    }
    if req.timeout.is_zero() {
        return Err(SlicerError::InvalidInput(
            "slicer timeout must be greater than 0 seconds".into(),
        ));
    }
    Ok(())
}

fn validate_profile_names(req: &SliceRequest) -> Result<(), SlicerError> {
    for (flag, val) in [
        ("--printer-profile", req.printer_profile.as_deref()),
        ("--print-profile", req.print_profile.as_deref()),
        ("--material-profile", req.material_profile.as_deref()),
    ] {
        if let Some(v) = val
            && v.trim().is_empty()
        {
            return Err(SlicerError::InvalidInput(format!(
                "{flag} cannot be empty or whitespace"
            )));
        }
    }
    Ok(())
}

fn validate_extra_args(extra_args: &[String]) -> Result<(), SlicerError> {
    for arg in extra_args {
        if arg == "--output" || arg.starts_with("--output=") || arg.starts_with("-o") {
            return Err(SlicerError::InvalidInput(
                "do not pass -o/--output via --extra-arg; use --output instead".into(),
            ));
        }
        if arg == "--binary-gcode" || arg == "--no-binary-gcode" {
            return Err(SlicerError::InvalidInput(
                "do not pass --binary-gcode/--no-binary-gcode via --extra-arg; use --ascii-gcode instead"
                    .into(),
            ));
        }
    }
    Ok(())
}

fn resolve_output_path(
    input: &Path,
    explicit_output: Option<&Path>,
    binary_gcode: bool,
) -> Result<PathBuf, SlicerError> {
    let Some(raw) = explicit_output else {
        return Ok(default_output_path(input, binary_gcode));
    };
    let Some(out) = trim_path(raw) else {
        return Err(SlicerError::InvalidInput(
            "output path cannot be empty".into(),
        ));
    };
    let looks_like_dir = out.is_dir()
        || out
            .to_str()
            .is_some_and(|s| s.ends_with('/') || s.ends_with(std::path::MAIN_SEPARATOR));
    if looks_like_dir {
        Ok(out.join(default_output_filename(input, binary_gcode)))
    } else {
        Ok(out)
    }
}

fn reject_output_collision(
    output_path: &Path,
    input_path: &Path,
    config_paths: &[PathBuf],
) -> Result<(), SlicerError> {
    let norm_out = normalize_path_for_compare(output_path);
    if norm_out == normalize_path_for_compare(input_path) {
        return Err(SlicerError::InvalidInput(format!(
            "output path '{}' cannot overwrite the input model file",
            output_path.display()
        )));
    }
    for cfg in config_paths {
        if norm_out == normalize_path_for_compare(cfg) {
            return Err(SlicerError::InvalidInput(format!(
                "output path '{}' cannot overwrite config file '{}'",
                output_path.display(),
                cfg.display()
            )));
        }
    }
    Ok(())
}

fn normalize_path_for_compare(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name())
        && let Ok(canon_parent) = fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    abs
}

fn build_slicer_args(
    req: &SliceRequest,
    config_paths: &[PathBuf],
    datadir: Option<&Path>,
    normalized_fill: Option<&str>,
    tmp_output: &Path,
) -> Vec<OsString> {
    let mut args = Vec::new();

    if let Some(dir) = datadir {
        args.push(flag_path("--datadir=", &safe_cli_path(dir)));
    }
    for cfg in config_paths {
        args.push(flag_path("--load=", &safe_cli_path(cfg)));
    }
    if let Some(p) = req.printer_profile.as_deref() {
        args.push(OsString::from(format!("--printer-profile={}", p.trim())));
    }
    if let Some(p) = req.print_profile.as_deref() {
        args.push(OsString::from(format!("--print-profile={}", p.trim())));
    }
    if let Some(p) = req.material_profile.as_deref() {
        args.push(OsString::from(format!("--material-profile={}", p.trim())));
    }
    if let Some(lh) = req.layer_height {
        args.push(OsString::from(format!("--layer-height={lh}")));
    }
    if let Some(fill) = normalized_fill {
        args.push(OsString::from(format!("--fill-density={fill}")));
    }
    if let Some(perim) = req.perimeters {
        args.push(OsString::from(format!("--perimeters={perim}")));
    }
    if let Some(brim) = req.brim_width {
        args.push(OsString::from(format!("--brim-width={brim}")));
    }
    if let Some(supports) = req.supports {
        args.push(OsString::from(if supports {
            "--support-material"
        } else {
            "--no-support-material"
        }));
    }
    if let Some((x, y)) = req.center {
        args.push(OsString::from(format!("--center={x},{y}")));
    }
    if let Some(scale) = req.scale {
        args.push(OsString::from(format!("--scale={scale}")));
    }

    args.push(OsString::from(if req.binary_gcode {
        "--binary-gcode"
    } else {
        "--no-binary-gcode"
    }));

    for extra in &req.extra_args {
        args.push(OsString::from(extra));
    }

    args.push(OsString::from("--export-gcode"));
    args.push(flag_path("--output=", &safe_cli_path(tmp_output)));
    args.push(safe_cli_path(&req.input).into_os_string());
    args
}

/// Prefix relative paths starting with `-` with `./` so PrusaSlicer never
/// mistakes a filename like `-part.stl` for a CLI option.
fn safe_cli_path(path: &Path) -> PathBuf {
    if path.is_relative() && path.as_os_str().as_encoded_bytes().starts_with(b"-") {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

fn flag_path(prefix: &str, path: &Path) -> OsString {
    let mut s = OsString::from(prefix);
    s.push(path.as_os_str());
    s
}

struct ProcessOutcome {
    success: bool,
    code: Option<i32>,
    combined_tail: String,
}

fn run_slicer_process(
    slicer_bin: &Path,
    args: &[OsString],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<ProcessOutcome, SlicerError> {
    let mut child = Command::new(slicer_bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| SlicerError::SpawnFailed {
            bin: slicer_bin.to_path_buf(),
            source,
        })?;

    let stdout_rx = child.stdout.take().map(spawn_bounded_reader);
    let stderr_rx = child.stderr.take().map(spawn_bounded_reader);
    let deadline = Instant::now() + timeout;

    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = collect_tails(stdout_rx, stderr_rx, PIPE_DRAIN_AFTER_KILL);
            return Err(SlicerError::Cancelled);
        }

        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let combined_tail = collect_tails(stdout_rx, stderr_rx, PIPE_DRAIN_AFTER_KILL);
                    return Err(SlicerError::TimedOut {
                        timeout_s: timeout.as_secs().max(1),
                        output: combined_tail,
                    });
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                thread::sleep(remaining.min(WAIT_POLL_INTERVAL));
            }
            Err(source) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(SlicerError::Io {
                    context: "failed while waiting for PrusaSlicer".into(),
                    source,
                });
            }
        }
    };

    let combined_tail = collect_tails(stdout_rx, stderr_rx, PIPE_DRAIN_AFTER_EXIT);
    Ok(ProcessOutcome {
        success: status.success(),
        code: status.code(),
        combined_tail,
    })
}

fn spawn_bounded_reader<R: Read + Send + 'static>(mut reader: R) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut ring = VecDeque::with_capacity(4096);
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    for &b in &buf[..n] {
                        if ring.len() == MAX_OUTPUT_TAIL_BYTES {
                            ring.pop_front();
                        }
                        ring.push_back(b);
                    }
                }
                Err(_) => break,
            }
        }
        let bytes: Vec<u8> = ring.into_iter().collect();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let _ = tx.send(text);
    });
    rx
}

fn collect_tails(
    stdout_rx: Option<mpsc::Receiver<String>>,
    stderr_rx: Option<mpsc::Receiver<String>>,
    wait: Duration,
) -> String {
    let deadline = Instant::now() + wait;
    let recv = |rx: Option<mpsc::Receiver<String>>| -> String {
        let Some(rx) = rx else {
            return String::new();
        };
        let rem = deadline.saturating_duration_since(Instant::now());
        rx.recv_timeout(rem).unwrap_or_default()
    };
    let stderr = recv(stderr_rx);
    let stdout = recv(stdout_rx);
    let stderr_trim = stderr.trim();
    let stdout_trim = stdout.trim();
    match (stderr_trim.is_empty(), stdout_trim.is_empty()) {
        (false, false) => format!("{stderr_trim}\n{stdout_trim}"),
        (false, true) => stderr_trim.to_owned(),
        (true, false) => stdout_trim.to_owned(),
        (true, true) => String::new(),
    }
}

fn parse_bgcode_metadata(path: &Path) -> Result<(SliceMetadata, Vec<String>), SlicerError> {
    let mut file = File::open(path).map_err(|source| SlicerError::Io {
        context: format!("failed to open {}", path.display()),
        source,
    })?;
    let file_len = file
        .metadata()
        .map_err(|source| SlicerError::Io {
            context: format!("failed to stat {}", path.display()),
            source,
        })?
        .len();

    let mut hdr = [0u8; 10];
    file.read_exact(&mut hdr).map_err(|_| {
        SlicerError::InvalidOutput("binary G-code header is shorter than 10 bytes".into())
    })?;
    if &hdr[0..4] != BGCODE_MAGIC {
        return Err(SlicerError::InvalidOutput(
            "file does not start with binary G-code GCDE magic".into(),
        ));
    }
    let version = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let checksum_type = u16::from_le_bytes([hdr[8], hdr[9]]);

    let mut meta = SliceMetadata {
        format: "bgcode".into(),
        ..Default::default()
    };
    let mut warnings = Vec::new();

    if version != 1 {
        warnings.push(format!(
            "Unrecognized binary G-code version {version}; skipped metadata block parsing."
        ));
        return Ok((meta, warnings));
    }

    let checksum_len: u64 = match checksum_type {
        0 => 0,
        1 => 4,
        other => {
            warnings.push(format!(
                "Unrecognized binary G-code checksum type {other}; skipped metadata block parsing."
            ));
            return Ok((meta, warnings));
        }
    };

    let mut pos: u64 = 10;
    for _ in 0..MAX_BGCODE_BLOCKS {
        if pos >= file_len {
            break;
        }
        if file_len.saturating_sub(pos) < 8 {
            warnings.push("Binary G-code ended with a truncated block header.".into());
            break;
        }
        let mut bh = [0u8; 8];
        if file.read_exact(&mut bh).is_err() {
            warnings.push("Failed reading binary G-code block header.".into());
            break;
        }
        pos += 8;

        let block_type = u16::from_le_bytes([bh[0], bh[1]]);
        let compression = u16::from_le_bytes([bh[2], bh[3]]);
        let uncompressed_size = u32::from_le_bytes([bh[4], bh[5], bh[6], bh[7]]) as u64;

        let payload_size: u64 = match compression {
            0 => uncompressed_size,
            1..=3 => {
                if file_len.saturating_sub(pos) < 4 {
                    warnings.push("Binary G-code ended mid-compressed-size field.".into());
                    break;
                }
                let mut cs = [0u8; 4];
                if file.read_exact(&mut cs).is_err() {
                    break;
                }
                pos += 4;
                u32::from_le_bytes(cs) as u64
            }
            other => {
                warnings.push(format!(
                    "Stopped scanning binary G-code at unknown compression type {other}."
                ));
                break;
            }
        };

        let type_params_len: usize = match block_type {
            0..=4 => 2,
            5 => 6, // Thumbnail: format(u16) + width(u16) + height(u16)
            other => {
                warnings.push(format!(
                    "Stopped scanning binary G-code at unknown block type {other}."
                ));
                break;
            }
        };

        if file_len.saturating_sub(pos) < type_params_len as u64 {
            warnings.push("Binary G-code ended mid-block parameters.".into());
            break;
        }
        let mut params = [0u8; 6];
        if file.read_exact(&mut params[..type_params_len]).is_err() {
            break;
        }
        pos += type_params_len as u64;

        let Some(after_payload) = pos
            .checked_add(payload_size)
            .and_then(|v| v.checked_add(checksum_len))
        else {
            warnings.push("Binary G-code block size overflowed bounds.".into());
            break;
        };
        if after_payload > file_len {
            warnings.push("Binary G-code block extends past end of file.".into());
            break;
        }

        let is_text_metadata_block = matches!(block_type, 0 | 3 | 4);
        let encoding = u16::from_le_bytes([params[0], params[1]]);

        if is_text_metadata_block
            && encoding == 0
            && matches!(compression, 0 | 1)
            && payload_size <= MAX_METADATA_BLOCK_BYTES as u64
        {
            let mut raw = vec![0u8; payload_size as usize];
            if file.read_exact(&mut raw).is_err() {
                break;
            }
            let decoded = if compression == 0 {
                Some(raw)
            } else {
                let mut dec =
                    ZlibDecoder::new(raw.as_slice()).take((MAX_METADATA_BLOCK_BYTES as u64) + 1);
                let mut out = Vec::new();
                match dec.read_to_end(&mut out) {
                    Ok(_) if out.len() <= MAX_METADATA_BLOCK_BYTES => Some(out),
                    Ok(_) => {
                        warnings.push("Skipped oversized compressed bgcode metadata block.".into());
                        None
                    }
                    Err(e) => {
                        warnings.push(format!("Failed decompressing bgcode metadata block: {e}"));
                        None
                    }
                }
            };
            if let Some(bytes) = decoded {
                let text = String::from_utf8_lossy(&bytes);
                apply_kv_metadata(&mut meta, &text);
            }
            if checksum_len > 0 && file.seek(SeekFrom::Current(checksum_len as i64)).is_err() {
                break;
            }
        } else {
            let skip = (payload_size + checksum_len) as i64;
            if file.seek(SeekFrom::Current(skip)).is_err() {
                break;
            }
        }
        pos = after_payload;
    }

    Ok((meta, warnings))
}

fn parse_ascii_gcode_metadata(path: &Path) -> Result<SliceMetadata, SlicerError> {
    const HEAD_WINDOW: u64 = 64 * 1024;
    const TAIL_WINDOW: u64 = 128 * 1024;

    let mut file = File::open(path).map_err(|source| SlicerError::Io {
        context: format!("failed to open {}", path.display()),
        source,
    })?;
    let file_len = file
        .metadata()
        .map_err(|source| SlicerError::Io {
            context: format!("failed to stat {}", path.display()),
            source,
        })?
        .len();

    let mut meta = SliceMetadata {
        format: "gcode".into(),
        ..Default::default()
    };

    let head_len = file_len.min(HEAD_WINDOW) as usize;
    let mut head_buf = vec![0u8; head_len];
    file.read_exact(&mut head_buf)
        .map_err(|source| SlicerError::Io {
            context: format!("failed to read header of {}", path.display()),
            source,
        })?;
    apply_gcode_comment_metadata(&mut meta, &String::from_utf8_lossy(&head_buf));

    if file_len > HEAD_WINDOW {
        let tail_start = file_len.saturating_sub(TAIL_WINDOW).max(HEAD_WINDOW);
        let tail_len = (file_len - tail_start) as usize;
        file.seek(SeekFrom::Start(tail_start))
            .map_err(|source| SlicerError::Io {
                context: format!("failed to seek tail of {}", path.display()),
                source,
            })?;
        let mut tail_buf = vec![0u8; tail_len];
        file.read_exact(&mut tail_buf)
            .map_err(|source| SlicerError::Io {
                context: format!("failed to read tail of {}", path.display()),
                source,
            })?;
        apply_gcode_comment_metadata(&mut meta, &String::from_utf8_lossy(&tail_buf));
    }

    Ok(meta)
}

fn apply_gcode_comment_metadata(meta: &mut SliceMetadata, text: &str) {
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(comment) = trimmed.strip_prefix(';') else {
            continue;
        };
        let comment = comment.trim();
        if meta.producer.is_none()
            && let Some(rest) = comment.strip_prefix("generated by ")
        {
            let prod = rest.split(" on ").next().unwrap_or(rest).trim();
            if !prod.is_empty() {
                meta.producer = Some(prod.to_owned());
            }
            continue;
        }
        if let Some((k, v)) = comment.split_once('=') {
            apply_kv_pair(meta, k.trim(), v.trim());
        }
    }
}

fn apply_kv_metadata(meta: &mut SliceMetadata, text: &str) {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            apply_kv_pair(meta, k.trim(), v.trim());
        }
    }
}

fn apply_kv_pair(meta: &mut SliceMetadata, key: &str, val: &str) {
    if val.is_empty() {
        return;
    }
    match key {
        "Producer" => {
            meta.producer = Some(val.to_owned());
        }
        "printer_model" => {
            meta.printer_model = Some(val.to_owned());
        }
        "filament_type" => {
            meta.filament_type = Some(first_list_item(val).to_owned());
        }
        "nozzle_diameter" => {
            if let Some(v) = parse_first_f64(val) {
                meta.nozzle_diameter = Some(v);
            }
        }
        "layer_height" => {
            if let Some(v) = parse_first_f64(val) {
                meta.layer_height = Some(v);
            }
        }
        "fill_density" => {
            meta.fill_density = Some(val.to_owned());
        }
        "temperature" => {
            if let Some(v) = parse_first_f64(val) {
                meta.nozzle_temp_c = Some(v);
            }
        }
        "bed_temperature" => {
            if let Some(v) = parse_first_f64(val) {
                meta.bed_temp_c = Some(v);
            }
        }
        "max_layer_z" => {
            if let Some(v) = parse_first_f64(val) {
                meta.max_layer_z = Some(v);
            }
        }
        "estimated printing time (normal mode)" => {
            meta.estimated_time = Some(val.to_owned());
        }
        "total filament used [g]" => {
            if let Some(v) = parse_first_f64(val) {
                meta.filament_used_g = Some(v);
            }
        }
        "filament used [g]" => {
            if meta.filament_used_g.is_none()
                && let Some(v) = parse_first_f64(val)
            {
                meta.filament_used_g = Some(v);
            }
        }
        "filament used [mm]" => {
            if let Some(v) = parse_first_f64(val) {
                meta.filament_used_mm = Some(v);
            }
        }
        _ => {}
    }
}

fn first_list_item(val: &str) -> &str {
    val.split([';', ','])
        .next()
        .unwrap_or(val)
        .trim()
        .trim_matches('"')
}

fn parse_first_f64(val: &str) -> Option<f64> {
    first_list_item(val)
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
}

fn trim_path(path: &Path) -> Option<PathBuf> {
    match path.to_str() {
        Some(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        }
        None => (!path.as_os_str().is_empty()).then(|| path.to_path_buf()),
    }
}

fn has_path_separator(path: &Path) -> bool {
    path.components().count() > 1
        || path.is_absolute()
        || path
            .to_str()
            .is_some_and(|s| s.contains('/') || s.contains('\\'))
}

fn find_on_path(bin: &Path) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let cand = dir.join(bin);
        if let Ok(meta) = fs::metadata(&cand)
            && meta.is_file()
            && is_executable_file(&cand, &meta)
        {
            return Some(cand);
        }
        #[cfg(windows)]
        if bin.extension().is_none() {
            let mut exe = bin.as_os_str().to_os_string();
            exe.push(".exe");
            let cand_exe = dir.join(exe);
            if let Ok(meta) = fs::metadata(&cand_exe)
                && meta.is_file()
            {
                return Some(cand_exe);
            }
        }
    }
    None
}

fn is_executable_file(_path: &Path, meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn make_temp_output_path(dir: &Path, binary_gcode: bool) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let ext = if binary_gcode { "bgcode" } else { "gcode" };
    dir.join(format!(
        ".pmttm-slice-{}-{seq}.tmp.{ext}",
        std::process::id()
    ))
}

fn create_temp_datadir() -> Result<PathBuf, SlicerError> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("pmttm-slicer-datadir-{}-{seq}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|source| SlicerError::Io {
        context: format!(
            "failed to create temporary slicer datadir {}",
            dir.display()
        ),
        source,
    })?;
    Ok(dir)
}

struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

struct TempDirGuard(Option<PathBuf>);

impl TempDirGuard {
    fn none() -> Self {
        Self(None)
    }

    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    fn temp_test_dir(label: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pmttm-slicer-test-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    fn build_fake_bgcode(
        file_meta: &str,
        printer_meta: &str,
        print_meta_compressed: &str,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(BGCODE_MAGIC);
        out.extend_from_slice(&1u32.to_le_bytes()); // version 1
        out.extend_from_slice(&1u16.to_le_bytes()); // checksum CRC32 (4 dummy bytes)

        let push_raw_block = |buf: &mut Vec<u8>, btype: u16, body: &[u8]| {
            buf.extend_from_slice(&btype.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes()); // no compression
            buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes()); // encoding = INI
            buf.extend_from_slice(body);
            buf.extend_from_slice(&0u32.to_le_bytes()); // checksum placeholder
        };

        push_raw_block(&mut out, 0, file_meta.as_bytes());
        push_raw_block(&mut out, 3, printer_meta.as_bytes());

        // Add a compressed PrintMetadata block (type 4, comp 1 = deflate/zlib).
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(print_meta_compressed.as_bytes()).unwrap();
        let compressed = enc.finish().unwrap();
        out.extend_from_slice(&4u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // deflate
        out.extend_from_slice(&(print_meta_compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // encoding = INI
        out.extend_from_slice(&compressed);
        out.extend_from_slice(&0u32.to_le_bytes());

        // Add a thumbnail block (type 5, 6-byte params) + a GCode block (type 1) to verify skipping.
        out.extend_from_slice(&5u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0, 0, 16, 0, 16, 0]);
        out.extend_from_slice(&[1, 2, 3, 4]);
        out.extend_from_slice(&0u32.to_le_bytes());

        push_raw_block(&mut out, 1, b"G28\nG1 X10 Y10\n");
        out
    }

    #[cfg(unix)]
    fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        fs::write(&p, body).expect("write script");
        let mut perms = fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&p, perms).unwrap();
        p
    }

    #[test]
    fn extension_and_output_path_helpers() {
        assert!(is_sliceable_model(Path::new("part.stl")));
        assert!(is_sliceable_model(Path::new("PART.3MF")));
        assert!(is_sliceable_model(Path::new("mesh.obj")));
        assert!(is_sliceable_model(Path::new("bracket.STEP")));
        assert!(!is_sliceable_model(Path::new("model.bgcode")));
        assert!(!is_sliceable_model(Path::new("profile.ini")));

        assert!(is_3mf_project(Path::new("plate.3MF")));
        assert!(!is_3mf_project(Path::new("part.stl")));

        assert!(is_printable_gcode(Path::new("part.bgcode")));
        assert!(is_printable_gcode(Path::new("SPATUL~1.BGC")));
        assert!(is_printable_gcode(Path::new("part.gcode")));
        assert!(!is_printable_gcode(Path::new("part.stl")));

        assert_eq!(
            default_output_path(Path::new("/cad/bracket.stl"), true),
            PathBuf::from("/cad/bracket.bgcode")
        );
        assert_eq!(
            default_output_path(Path::new("bracket.3mf"), false),
            PathBuf::from("./bracket.gcode")
        );
    }

    #[test]
    fn parses_center_and_fill_density_with_validation() {
        assert_eq!(parse_center_xy("125,110").unwrap(), (125.0, 110.0));
        assert_eq!(
            parse_center_xy(" 125.5 , 109.25 ").unwrap(),
            (125.5, 109.25)
        );
        assert!(parse_center_xy("125").is_err());
        assert!(parse_center_xy("125,110,5").is_err());
        assert!(parse_center_xy("NaN,110").is_err());

        assert_eq!(normalize_fill_density("15").unwrap(), "15%");
        assert_eq!(normalize_fill_density("20%").unwrap(), "20%");
        assert_eq!(normalize_fill_density(" 12.5 % ").unwrap(), "12.5%");
        assert!(normalize_fill_density("-5%").is_err());
        assert!(normalize_fill_density("101%").is_err());
        assert!(normalize_fill_density("--evil").is_err());
    }

    #[test]
    fn build_args_escapes_leading_dash_paths_and_orders_flags() {
        let mut req = SliceRequest::new(PathBuf::from("-dash-part.stl"));
        req.layer_height = Some(0.2);
        req.perimeters = Some(3);
        req.brim_width = Some(4.0);
        req.supports = Some(false);
        req.center = Some((125.0, 110.0));
        req.scale = Some(1.25);
        req.extra_args = vec!["--avoid-crossing-perimeters".into()];

        let args = build_slicer_args(
            &req,
            &[PathBuf::from("-cfg.ini")],
            Some(Path::new("/tmp/dd")),
            Some("15%"),
            Path::new("./.tmp.bgcode"),
        );
        let strs: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            strs,
            vec![
                "--datadir=/tmp/dd",
                "--load=./-cfg.ini",
                "--layer-height=0.2",
                "--fill-density=15%",
                "--perimeters=3",
                "--brim-width=4",
                "--no-support-material",
                "--center=125,110",
                "--scale=1.25",
                "--binary-gcode",
                "--avoid-crossing-perimeters",
                "--export-gcode",
                "--output=./.tmp.bgcode",
                "./-dash-part.stl",
            ]
        );
    }

    #[test]
    fn parses_bgcode_and_ascii_gcode_metadata() {
        let dir = temp_test_dir("meta");
        let bgcode_path = dir.join("sample.bgcode");
        let bgcode = build_fake_bgcode(
            "Producer=PrusaSlicer 2.9.4\nProduced on=2026-12-29\n",
            "printer_model=COREONE\nfilament_type=PLA\nnozzle_diameter=0.4\nlayer_height=0.2\nfill_density=15%\ntemperature=225\nbed_temperature=60\nmax_layer_z=24.00\n",
            "filament used [mm]=2035.35\nfilament used [g]=6.07\ntotal filament used [g]=6.07\nestimated printing time (normal mode)=20m 6s\n",
        );
        fs::write(&bgcode_path, bgcode).unwrap();

        let (meta, warnings) = parse_gcode_metadata(&bgcode_path).expect("parse bgcode");
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(meta.format, "bgcode");
        assert_eq!(meta.producer.as_deref(), Some("PrusaSlicer 2.9.4"));
        assert_eq!(meta.printer_model.as_deref(), Some("COREONE"));
        assert_eq!(meta.filament_type.as_deref(), Some("PLA"));
        assert_eq!(meta.nozzle_diameter, Some(0.4));
        assert_eq!(meta.layer_height, Some(0.2));
        assert_eq!(meta.fill_density.as_deref(), Some("15%"));
        assert_eq!(meta.nozzle_temp_c, Some(225.0));
        assert_eq!(meta.bed_temp_c, Some(60.0));
        assert_eq!(meta.max_layer_z, Some(24.0));
        assert_eq!(meta.estimated_time.as_deref(), Some("20m 6s"));
        assert_eq!(meta.filament_used_g, Some(6.07));
        assert_eq!(meta.filament_used_mm, Some(2035.35));
        assert_eq!(
            meta.short_summary().as_deref(),
            Some("COREONE · PLA · 0.20mm · est 20m 6s · 6.1g")
        );

        let gcode_path = dir.join("sample.gcode");
        fs::write(
            &gcode_path,
            "; generated by PrusaSlicer 2.9.4 on 2026-12-29\nG28\n; filament used [g] = 4.25\n; estimated printing time (normal mode) = 12m 3s\n; printer_model = COREONE\n; filament_type = PETG\n; layer_height = 0.15\n",
        )
        .unwrap();
        let (ascii, warnings) = parse_gcode_metadata(&gcode_path).expect("parse ascii");
        assert!(warnings.is_empty());
        assert_eq!(ascii.format, "gcode");
        assert_eq!(ascii.producer.as_deref(), Some("PrusaSlicer 2.9.4"));
        assert_eq!(ascii.printer_model.as_deref(), Some("COREONE"));
        assert_eq!(ascii.filament_type.as_deref(), Some("PETG"));
        assert_eq!(ascii.layer_height, Some(0.15));
        assert_eq!(ascii.estimated_time.as_deref(), Some("12m 3s"));
        assert_eq!(ascii.filament_used_g, Some(4.25));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn mock_slicer_produces_atomic_bgcode_and_cleans_temp_datadir() {
        let dir = temp_test_dir("mock-ok");
        let model = dir.join("mount.stl");
        fs::write(&model, b"solid mount\nendsolid mount\n").unwrap();
        let cfg = dir.join("profile.ini");
        fs::write(&cfg, "printer_model = COREONE\n").unwrap();
        let fixture = dir.join("fixture.bgcode");
        fs::write(
            &fixture,
            build_fake_bgcode(
                "Producer=FakeSlicer 1.0\n",
                "printer_model=COREONE\nfilament_type=PLA\nlayer_height=0.2\n",
                "estimated printing time (normal mode)=15m 0s\ntotal filament used [g]=5.50\n",
            ),
        )
        .unwrap();
        let log_args = dir.join("args.txt");
        let script = write_exec_script(
            &dir,
            "fake-slicer.sh",
            &format!(
                r#"#!/bin/sh
set -eu
out=""
datadir=""
for a in "$@"; do
  printf '%s\n' "$a" >> "{log}"
  case "$a" in
    --output=*) out="${{a#--output=}}" ;;
    --datadir=*) datadir="${{a#--datadir=}}" ;;
  esac
done
# Emit >96 KiB to both stdout and stderr to prove pipe draining does not deadlock.
i=0
while [ "$i" -lt 1500 ]; do
  printf 'stdout-line-%04d-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n' "$i"
  printf 'stderr-line-%04d-yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy\n' "$i" >&2
  i=$((i + 1))
done
if [ -n "$datadir" ]; then
  touch "$datadir/marker"
fi
cp "{fixture}" "$out"
"#,
                log = log_args.display(),
                fixture = fixture.display(),
            ),
        );

        let mut req = SliceRequest::new(model.clone());
        req.slicer_bin = Some(script);
        req.config_paths = vec![cfg];
        req.fill_density = Some("15".into());
        req.layer_height = Some(0.2);

        let res = slice_model(&req).expect("slice should succeed");
        assert_eq!(res.output_path, dir.join("mount.bgcode"));
        assert!(res.output_path.is_file());
        assert!(res.binary_gcode);
        assert!(res.warnings.is_empty());
        assert_eq!(res.metadata.printer_model.as_deref(), Some("COREONE"));
        assert_eq!(res.metadata.estimated_time.as_deref(), Some("15m 0s"));

        // Verify the isolated temp datadir was passed and cleaned up afterwards.
        let recorded = fs::read_to_string(&log_args).unwrap();
        let datadir_line = recorded
            .lines()
            .find(|l| l.starts_with("--datadir="))
            .expect("isolated datadir should be used for --config");
        let temp_datadir = PathBuf::from(datadir_line.trim_start_matches("--datadir="));
        assert!(
            !temp_datadir.exists(),
            "temp datadir {} was not cleaned up",
            temp_datadir.display()
        );

        // No stray .tmp.bgcode files left behind in target directory.
        let stray_tmps: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(stray_tmps.is_empty(), "leftover temp files: {stray_tmps:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn mock_slicer_failure_and_timeout_cleanup_temp_files() {
        let dir = temp_test_dir("mock-fail");
        let model = dir.join("part.stl");
        fs::write(&model, b"solid p\nendsolid p\n").unwrap();
        let existing_out = dir.join("part.bgcode");
        fs::write(&existing_out, b"KEEP-EXISTING").unwrap();

        // 1. Failing slicer must NOT clobber existing output or leave temp files behind.
        let fail_script = write_exec_script(
            &dir,
            "fail-slicer.sh",
            r#"#!/bin/sh
for a in "$@"; do
  case "$a" in
    --output=*) printf 'partial' > "${a#--output=}" ;;
  esac
done
echo "mesh is non-manifold" >&2
exit 2
"#,
        );
        let mut req = SliceRequest::new(model.clone());
        req.slicer_bin = Some(fail_script);
        let err = slice_model(&req).expect_err("failing slicer must error");
        assert!(matches!(
            err,
            SlicerError::SlicerFailed { code: Some(2), .. }
        ));
        assert!(err.to_string().contains("mesh is non-manifold"));
        assert_eq!(fs::read(&existing_out).unwrap(), b"KEEP-EXISTING");

        // 2. Non-binary output when binary_gcode=true must be rejected cleanly.
        let ascii_script = write_exec_script(
            &dir,
            "ascii-slicer.sh",
            r#"#!/bin/sh
for a in "$@"; do
  case "$a" in
    --output=*) printf '; plain text\nG28\n' > "${a#--output=}" ;;
  esac
done
"#,
        );
        req.slicer_bin = Some(ascii_script);
        let err = slice_model(&req).expect_err("mismatched format must error");
        assert!(matches!(err, SlicerError::InvalidOutput(_)));
        assert_eq!(fs::read(&existing_out).unwrap(), b"KEEP-EXISTING");

        // 3. Hanging slicer times out promptly and cleans up.
        let hang_script = write_exec_script(&dir, "hang-slicer.sh", "#!/bin/sh\nexec sleep 60\n");
        req.slicer_bin = Some(hang_script);
        req.timeout = Duration::from_millis(250);
        let t0 = Instant::now();
        let err = slice_model(&req).expect_err("hanging slicer must time out");
        assert!(matches!(err, SlicerError::TimedOut { .. }));
        assert!(t0.elapsed() < Duration::from_secs(3));

        // 4. Cooperative cancellation aborts promptly.
        let cancel = AtomicBool::new(false);
        req.timeout = Duration::from_secs(30);
        let t1 = Instant::now();
        let res = thread::scope(|s| {
            s.spawn(|| {
                thread::sleep(Duration::from_millis(120));
                cancel.store(true, Ordering::Relaxed);
            });
            slice_model_with_cancel(&req, Some(&cancel))
        });
        assert!(matches!(res, Err(SlicerError::Cancelled)));
        assert!(t1.elapsed() < Duration::from_secs(3));

        let stray_tmps: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(stray_tmps.is_empty(), "leftover temp files: {stray_tmps:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_output_overwriting_input_or_config() {
        let dir = temp_test_dir("collision");
        let model = dir.join("box.stl");
        fs::write(&model, b"solid b\nendsolid b\n").unwrap();
        let cfg = dir.join("profile.ini");
        fs::write(&cfg, "layer_height = 0.2\n").unwrap();

        let mut req = SliceRequest::new(model.clone());
        req.config_paths = vec![cfg.clone()];
        req.output = Some(model.clone());
        let err = slice_model(&req).expect_err("overwriting input must fail before slicer lookup");
        assert!(matches!(err, SlicerError::InvalidInput(_)));
        req.output = Some(cfg.clone());
        let err = slice_model(&req).expect_err("overwriting config must fail before slicer lookup");
        assert!(matches!(err, SlicerError::InvalidInput(_)));
        assert!(reject_output_collision(&dir.join("box.bgcode"), &model, &[cfg]).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }
}
