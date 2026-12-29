//! Local 3D model (STL / 3MF / OBJ / STEP) slicing via PrusaSlicer CLI into
//! `.bgcode` (default) or ASCII `.gcode`, plus metadata extraction.
//!
//! Subprocess invocations never use a shell, isolate the slicer into its own
//! process group on Unix so timeouts and cancellation terminate wrapper
//! grandchildren as well, drain stdout and stderr concurrently into bounded
//! tail buffers, stage outputs inside a uniquely owned sibling directory on the
//! target filesystem, validate produced G-code structurally before atomic
//! rename, and clean up temporary directories on every exit path.

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::read::ZlibDecoder;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default wall-clock timeout for a single PrusaSlicer invocation (5 minutes).
pub const DEFAULT_SLICE_TIMEOUT_SECS: u64 = 300;
/// Maximum permitted timeout for a single PrusaSlicer invocation (24 hours).
pub const MAX_SLICE_TIMEOUT_SECS: u64 = 86_400;

/// Maximum bytes retained from the tail of each child output stream.
const MAX_OUTPUT_TAIL_BYTES: usize = 64 * 1024;
/// Maximum uncompressed size accepted for a single `.bgcode` metadata block.
const MAX_METADATA_BLOCK_BYTES: usize = 1024 * 1024;
/// Aggregate decompression/parsing budget across all `.bgcode` metadata blocks.
const MAX_TOTAL_METADATA_BYTES: usize = 4 * 1024 * 1024;
/// Upper bound on `.bgcode` blocks scanned to guard against corrupted streams.
const MAX_BGCODE_BLOCKS: usize = 100_000;
/// Polling cadence while waiting for child exit / timeout / cancellation.
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Bounded wait when collecting stdout/stderr reader threads after child exit.
const PIPE_DRAIN_AFTER_EXIT: Duration = Duration::from_millis(500);
/// Bounded wait when collecting stdout/stderr reader threads after killing child.
const PIPE_DRAIN_AFTER_KILL: Duration = Duration::from_millis(200);
/// Maximum tail bytes scanned when locating a ZIP End of Central Directory record.
const ZIP_EOCD_SEARCH_BYTES: u64 = 66 * 1024;
/// Maximum ZIP central directory entries inspected when probing `.3mf` config files.
const ZIP_MAX_ENTRIES: usize = 4_096;

const BGCODE_MAGIC: &[u8; 4] = b"GCDE";
const SLICEABLE_EXTENSIONS: &[&str] = &["stl", "3mf", "obj", "step", "stp", "amf"];
const BINARY_GCODE_EXTENSIONS: &[&str] = &["bgcode", "bgc"];
const ASCII_GCODE_EXTENSIONS: &[&str] = &["gcode", "gco", "g"];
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
    #[error("PrusaSlicer {status}{detail}", status = format_exit_status(*.code, *.signal), detail = format_optional_detail(.output))]
    SlicerFailed {
        code: Option<i32>,
        signal: Option<i32>,
        output: String,
    },
    #[error("PrusaSlicer timed out after {timeout_s}s{detail}", detail = format_optional_detail(.output))]
    TimedOut { timeout_s: u64, output: String },
    #[error("slicing cancelled")]
    Cancelled,
    #[error("invalid slicer output: {0}")]
    InvalidOutput(String),
    #[error("{context}: {source}")]
    Io { context: String, source: io::Error },
}

fn format_exit_status(code: Option<i32>, signal: Option<i32>) -> String {
    match (code, signal) {
        (Some(c), _) => format!("exited with code {c}"),
        (None, Some(sig)) => format!("terminated by signal {sig}"),
        (None, None) => "exited abnormally".to_owned(),
    }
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
    has_extension(path, SLICEABLE_EXTENSIONS)
}

/// Return `true` if `path` has a `.3mf` extension.
pub fn is_3mf_project(path: &Path) -> bool {
    has_extension(path, &["3mf"])
}

/// Return `true` if `path` is a `.3mf` ZIP archive containing embedded PrusaSlicer
/// project configuration (`Metadata/Slic3r_PE.config` or `Metadata/PrusaSlicer.config`),
/// as distinct from a geometry-only `.3mf` export.
pub fn is_3mf_with_slicer_config(path: &Path) -> bool {
    if !is_3mf_project(path) {
        return false;
    }
    zip_contains_prusa_config(path).unwrap_or(false)
}

/// Return `true` if `path` has a directly printable G-code / binary G-code extension.
pub fn is_printable_gcode(path: &Path) -> bool {
    has_extension(path, PRINTABLE_EXTENSIONS)
}

fn has_extension(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| exts.iter().any(|cand| ext.eq_ignore_ascii_case(cand)))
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
        let Some(bin) = trim_path(bin) else {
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
    validate_output_extension(&output_path, req.binary_gcode)?;

    let canonical_input = fs::canonicalize(&req.input).map_err(|source| SlicerError::Io {
        context: format!("failed to canonicalize input '{}'", req.input.display()),
        source,
    })?;
    let canonical_configs: Vec<(PathBuf, PathBuf)> = config_paths
        .iter()
        .map(|cfg| {
            fs::canonicalize(cfg)
                .map(|c| (cfg.clone(), c))
                .map_err(|source| SlicerError::Io {
                    context: format!("failed to canonicalize config '{}'", cfg.display()),
                    source,
                })
        })
        .collect::<Result<_, _>>()?;

    // Pre-check lexical path resolution before creating any missing parent
    // directories (catches e.g. `-o new-subdir/../ref.stl` without creating
    // `new-subdir`).
    reject_lexical_collision(&output_path, &canonical_input, &canonical_configs)?;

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

    // Definitive collision check after parent creation using canonicalized paths
    // (also catches symlinks targeting the input model or any config file).
    let canonical_output_parent =
        fs::canonicalize(output_parent).map_err(|source| SlicerError::Io {
            context: format!(
                "failed to canonicalize output directory {}",
                output_parent.display()
            ),
            source,
        })?;
    let output_file_name = output_path.file_name().ok_or_else(|| {
        SlicerError::InvalidInput(format!(
            "output path '{}' does not include a filename",
            output_path.display()
        ))
    })?;
    let resolved_output = canonical_output_parent.join(output_file_name);
    reject_canonical_collision(
        &resolved_output,
        &output_path,
        &canonical_input,
        &canonical_configs,
    )?;

    let mut warnings = Vec::new();
    let has_profiles = req.printer_profile.is_some()
        || req.print_profile.is_some()
        || req.material_profile.is_some();
    let has_embedded_3mf_cfg = is_3mf_with_slicer_config(&req.input);
    if config_paths.is_empty() && !has_profiles {
        if is_3mf_project(&req.input) && !has_embedded_3mf_cfg {
            warnings.push(
                "Input .3mf appears to contain geometry only (no embedded PrusaSlicer config); PrusaSlicer will use its built-in default profile."
                    .to_owned(),
            );
        } else if !is_3mf_project(&req.input) {
            warnings.push(
                "No --config .ini or installed preset profiles supplied for non-3MF model; PrusaSlicer will use its built-in default profile."
                    .to_owned(),
            );
        }
    }

    // Use an isolated temporary --datadir when loading standalone .ini configs
    // without installed profile presets so slicing stays reproducible and never
    // touches or requires ~/.config/PrusaSlicer.
    let mut temp_datadir_guard = TempDirGuard::none();
    let effective_datadir = if let Some(dir) = req.datadir.as_deref().and_then(trim_path) {
        Some(dir)
    } else if !config_paths.is_empty() && !has_profiles {
        let dir = create_unique_owned_dir(&std::env::temp_dir(), "pmttm-slicer-datadir")?;
        temp_datadir_guard = TempDirGuard::new(dir.clone());
        Some(dir)
    } else {
        None
    };

    // Stage output inside a uniquely owned sibling directory on the target
    // filesystem so atomic rename still works AND PrusaSlicer intermediate files
    // (such as `*.tmp` and `*.tmp.postprocess`) are wiped cleanly on exit.
    let staging_dir = create_unique_owned_dir(&canonical_output_parent, ".pmttm-slice")?;
    let staging_guard = TempDirGuard::new(staging_dir.clone());
    let ext = if req.binary_gcode { "bgcode" } else { "gcode" };
    let staged_output = staging_dir.join(format!("out.{ext}"));

    let args = build_slicer_args(
        req,
        &config_paths,
        effective_datadir.as_deref(),
        normalized_fill.as_deref(),
        &staged_output,
    );

    let start = Instant::now();
    let run_outcome = run_slicer_process(&slicer_bin, &args, req.timeout, cancel)?;
    let duration_ms = start.elapsed().as_millis() as u64;

    if !run_outcome.success {
        return Err(SlicerError::SlicerFailed {
            code: run_outcome.code,
            signal: run_outcome.signal,
            output: run_outcome.combined_tail,
        });
    }

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(SlicerError::Cancelled);
    }

    let staged_meta = fs::metadata(&staged_output).map_err(|_| {
        SlicerError::InvalidOutput(format!(
            "PrusaSlicer exited cleanly but did not create expected output file{}",
            format_optional_detail(&run_outcome.combined_tail)
        ))
    })?;
    if !staged_meta.is_file() || staged_meta.len() == 0 {
        return Err(SlicerError::InvalidOutput(
            "PrusaSlicer produced an empty output file".into(),
        ));
    }
    let bytes = staged_meta.len();

    let (metadata, parse_warnings) =
        validate_and_parse_sliced_output(&staged_output, req.binary_gcode)?;
    warnings.extend(parse_warnings);
    if config_paths.is_empty()
        && !has_profiles
        && metadata.printer_model.is_none()
        && warnings.is_empty()
    {
        warnings.push(
            "Sliced output did not report a printer_model; verify profile settings before printing."
                .to_owned(),
        );
    }

    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(SlicerError::Cancelled);
    }

    fs::rename(&staged_output, &resolved_output).map_err(|source| SlicerError::Io {
        context: format!(
            "failed to move sliced output into place at {}",
            output_path.display()
        ),
        source,
    })?;
    drop(staging_guard);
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

/// Best-effort inspection of an existing `.bgcode` or ASCII `.gcode` file.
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
        parse_bgcode_metadata_impl(path, false)
    } else {
        Ok((parse_ascii_gcode_metadata_impl(path, false)?, Vec::new()))
    }
}

/// Strict validation + metadata extraction for newly produced slicer output.
fn validate_and_parse_sliced_output(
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
        parse_bgcode_metadata_impl(path, true)
    } else {
        Ok((parse_ascii_gcode_metadata_impl(path, true)?, Vec::new()))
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
    if req.timeout.is_zero()
        || req.timeout > Duration::from_secs(MAX_SLICE_TIMEOUT_SECS)
        || Instant::now().checked_add(req.timeout).is_none()
    {
        return Err(SlicerError::InvalidInput(format!(
            "slicer timeout must be between 1 and {MAX_SLICE_TIMEOUT_SECS} seconds"
        )));
    }
    Ok(())
}

fn validate_profile_names(req: &SliceRequest) -> Result<(), SlicerError> {
    let presets = [
        ("--printer-profile", req.printer_profile.as_deref()),
        ("--print-profile", req.print_profile.as_deref()),
        ("--material-profile", req.material_profile.as_deref()),
    ];
    for (flag, val) in presets {
        if let Some(v) = val
            && v.trim().is_empty()
        {
            return Err(SlicerError::InvalidInput(format!(
                "{flag} cannot be empty or whitespace"
            )));
        }
    }
    let present_count = presets.iter().filter(|(_, v)| v.is_some()).count();
    if present_count > 0 && present_count < presets.len() {
        let missing: Vec<&str> = presets
            .iter()
            .filter_map(|(flag, v)| v.is_none().then_some(*flag))
            .collect();
        return Err(SlicerError::InvalidInput(format!(
            "PrusaSlicer installed presets require all three of --printer-profile, --print-profile, and --material-profile (missing: {})",
            missing.join(", ")
        )));
    }
    Ok(())
}

fn validate_extra_args(extra_args: &[String]) -> Result<(), SlicerError> {
    for arg in extra_args {
        let flag = arg.split('=').next().unwrap_or(arg);
        if flag == "--output" || flag == "-o" || arg.starts_with("-o") {
            return Err(SlicerError::InvalidInput(
                "do not pass -o/--output via --extra-arg; use --output instead".into(),
            ));
        }
        if flag == "--binary-gcode" || flag == "--no-binary-gcode" {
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

fn validate_output_extension(output_path: &Path, binary_gcode: bool) -> Result<(), SlicerError> {
    if binary_gcode && has_extension(output_path, ASCII_GCODE_EXTENSIONS) {
        return Err(SlicerError::InvalidInput(format!(
            "binary G-code output '{}' cannot use a text G-code extension; pass --ascii-gcode or use a .bgcode filename",
            output_path.display()
        )));
    }
    if !binary_gcode && has_extension(output_path, BINARY_GCODE_EXTENSIONS) {
        return Err(SlicerError::InvalidInput(format!(
            "ASCII G-code (--ascii-gcode) output '{}' cannot use a binary .bgcode extension; omit --ascii-gcode or use a .gcode filename",
            output_path.display()
        )));
    }
    Ok(())
}

fn reject_lexical_collision(
    output_path: &Path,
    canonical_input: &Path,
    canonical_configs: &[(PathBuf, PathBuf)],
) -> Result<(), SlicerError> {
    let lex_out = lexical_absolute_path(output_path)?;
    if lex_out == canonical_input {
        return Err(SlicerError::InvalidInput(format!(
            "output path '{}' cannot overwrite the input model file",
            output_path.display()
        )));
    }
    for (orig_cfg, canon_cfg) in canonical_configs {
        if lex_out == *canon_cfg {
            return Err(SlicerError::InvalidInput(format!(
                "output path '{}' cannot overwrite config file '{}'",
                output_path.display(),
                orig_cfg.display()
            )));
        }
    }
    Ok(())
}

fn reject_canonical_collision(
    resolved_output: &Path,
    display_output: &Path,
    canonical_input: &Path,
    canonical_configs: &[(PathBuf, PathBuf)],
) -> Result<(), SlicerError> {
    // Check both the resolved destination path AND, if an entry already exists
    // at that path (such as a symlink pointing at the input/config), its
    // canonical target.
    let existing_target = fs::canonicalize(resolved_output).ok();
    let matches_target =
        |target: &Path| resolved_output == target || existing_target.as_deref() == Some(target);

    if matches_target(canonical_input) {
        return Err(SlicerError::InvalidInput(format!(
            "output path '{}' cannot overwrite the input model file",
            display_output.display()
        )));
    }
    for (orig_cfg, canon_cfg) in canonical_configs {
        if matches_target(canon_cfg) {
            return Err(SlicerError::InvalidInput(format!(
                "output path '{}' cannot overwrite config file '{}'",
                display_output.display(),
                orig_cfg.display()
            )));
        }
    }
    Ok(())
}

fn lexical_absolute_path(path: &Path) -> Result<PathBuf, SlicerError> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|source| SlicerError::Io {
                context: "failed to determine current working directory".into(),
                source,
            })?
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(SlicerError::InvalidInput(format!(
                        "output path '{}' traverses above filesystem root",
                        path.display()
                    )));
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    // Canonicalize the deepest existing ancestor prefix so lexical comparison
    // matches canonicalized paths even when `/tmp` -> `/private/tmp` or similar
    // directory symlinks exist.
    let mut suffix = Vec::new();
    let mut probe = normalized.as_path();
    loop {
        if let Ok(canon) = fs::canonicalize(probe) {
            let mut full = canon;
            for seg in suffix.into_iter().rev() {
                full.push(seg);
            }
            return Ok(full);
        }
        let Some(name) = probe.file_name() else {
            return Ok(normalized);
        };
        suffix.push(name.to_os_string());
        let Some(parent) = probe.parent() else {
            return Ok(normalized);
        };
        probe = parent;
    }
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
    signal: Option<i32>,
    combined_tail: String,
}

fn exit_signal(status: &ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

fn terminate_process_group(child: &mut Child) {
    #[cfg(unix)]
    {
        let pgid = child.id();
        let _ = Command::new("kill")
            .args(["-s", "KILL", "--", &format!("-{pgid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_slicer_process(
    slicer_bin: &Path,
    args: &[OsString],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<ProcessOutcome, SlicerError> {
    let deadline = Instant::now().checked_add(timeout).ok_or_else(|| {
        SlicerError::InvalidInput(format!(
            "slicer timeout must be between 1 and {MAX_SLICE_TIMEOUT_SECS} seconds"
        ))
    })?;

    let mut cmd = Command::new(slicer_bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Place the slicer (and any wrapper grandchildren) into its own process
    // group so timeouts and cancellations terminate the entire subtree cleanly.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(|source| SlicerError::SpawnFailed {
        bin: slicer_bin.to_path_buf(),
        source,
    })?;

    let stdout_rx = child.stdout.take().map(spawn_bounded_reader);
    let stderr_rx = child.stderr.take().map(spawn_bounded_reader);

    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            terminate_process_group(&mut child);
            let _ = collect_tails(stdout_rx, stderr_rx, PIPE_DRAIN_AFTER_KILL);
            return Err(SlicerError::Cancelled);
        }

        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    terminate_process_group(&mut child);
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
                terminate_process_group(&mut child);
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
        signal: exit_signal(&status),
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

fn parse_bgcode_metadata_impl(
    path: &Path,
    strict: bool,
) -> Result<(SliceMetadata, Vec<String>), SlicerError> {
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

    let handle_issue = |msg: String, warnings: &mut Vec<String>| -> Result<(), SlicerError> {
        if strict {
            Err(SlicerError::InvalidOutput(msg))
        } else {
            warnings.push(msg);
            Ok(())
        }
    };

    if version != 1 {
        handle_issue(
            format!("unrecognized binary G-code version {version}"),
            &mut warnings,
        )?;
        return Ok((meta, warnings));
    }

    let checksum_len: u64 = match checksum_type {
        0 => 0,
        1 => 4,
        other => {
            handle_issue(
                format!("unrecognized binary G-code checksum type {other}"),
                &mut warnings,
            )?;
            return Ok((meta, warnings));
        }
    };

    let mut pos: u64 = 10;
    let mut gcode_blocks: u64 = 0;
    let mut metadata_budget_used: usize = 0;
    let mut metadata_budget_warned = false;

    for _ in 0..MAX_BGCODE_BLOCKS {
        if pos >= file_len {
            break;
        }
        if file_len.saturating_sub(pos) < 8 {
            handle_issue(
                "binary G-code ended with a truncated block header".into(),
                &mut warnings,
            )?;
            break;
        }
        let mut bh = [0u8; 8];
        if file.read_exact(&mut bh).is_err() {
            handle_issue(
                "failed reading binary G-code block header".into(),
                &mut warnings,
            )?;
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
                    handle_issue(
                        "binary G-code ended mid-compressed-size field".into(),
                        &mut warnings,
                    )?;
                    break;
                }
                let mut cs = [0u8; 4];
                if file.read_exact(&mut cs).is_err() {
                    handle_issue(
                        "failed reading binary G-code compressed size".into(),
                        &mut warnings,
                    )?;
                    break;
                }
                pos += 4;
                u32::from_le_bytes(cs) as u64
            }
            other => {
                handle_issue(
                    format!("binary G-code contains unknown compression type {other}"),
                    &mut warnings,
                )?;
                break;
            }
        };

        let type_params_len: usize = match block_type {
            0..=4 => 2,
            5 => 6, // Thumbnail: format(u16) + width(u16) + height(u16)
            other => {
                handle_issue(
                    format!("binary G-code contains unknown block type {other}"),
                    &mut warnings,
                )?;
                break;
            }
        };

        if file_len.saturating_sub(pos) < type_params_len as u64 {
            handle_issue(
                "binary G-code ended mid-block parameters".into(),
                &mut warnings,
            )?;
            break;
        }
        let mut params = [0u8; 6];
        if file.read_exact(&mut params[..type_params_len]).is_err() {
            handle_issue(
                "failed reading binary G-code block parameters".into(),
                &mut warnings,
            )?;
            break;
        }
        pos += type_params_len as u64;

        let Some(after_payload) = pos
            .checked_add(payload_size)
            .and_then(|v| v.checked_add(checksum_len))
        else {
            handle_issue(
                "binary G-code block size overflowed bounds".into(),
                &mut warnings,
            )?;
            break;
        };
        if after_payload > file_len {
            handle_issue(
                "binary G-code block is truncated past end of file".into(),
                &mut warnings,
            )?;
            break;
        }

        if block_type == 1 && uncompressed_size > 0 && payload_size > 0 {
            gcode_blocks += 1;
        }

        let is_text_metadata_block = matches!(block_type, 0 | 3 | 4);
        let encoding = u16::from_le_bytes([params[0], params[1]]);

        if is_text_metadata_block
            && encoding == 0
            && matches!(compression, 0 | 1)
            && payload_size <= MAX_METADATA_BLOCK_BYTES as u64
        {
            let remaining_budget = MAX_TOTAL_METADATA_BYTES.saturating_sub(metadata_budget_used);
            if remaining_budget == 0 {
                if !metadata_budget_warned {
                    warnings.push(
                        "Binary G-code metadata exceeded aggregate budget; skipped remaining metadata blocks."
                            .into(),
                    );
                    metadata_budget_warned = true;
                }
                let skip = (payload_size + checksum_len) as i64;
                if file.seek(SeekFrom::Current(skip)).is_err() {
                    handle_issue(
                        "failed seeking past binary G-code metadata block".into(),
                        &mut warnings,
                    )?;
                    break;
                }
            } else {
                let mut raw = vec![0u8; payload_size as usize];
                if file.read_exact(&mut raw).is_err() {
                    handle_issue(
                        "failed reading binary G-code metadata block".into(),
                        &mut warnings,
                    )?;
                    break;
                }
                let max_for_block = MAX_METADATA_BLOCK_BYTES.min(remaining_budget);
                let decoded = if compression == 0 {
                    if raw.len() <= max_for_block {
                        metadata_budget_used += raw.len();
                        Some(raw)
                    } else {
                        if !metadata_budget_warned {
                            warnings.push(
                                "Binary G-code metadata exceeded aggregate budget; skipped remaining metadata blocks."
                                    .into(),
                            );
                            metadata_budget_warned = true;
                        }
                        None
                    }
                } else {
                    let mut dec = ZlibDecoder::new(raw.as_slice()).take((max_for_block as u64) + 1);
                    let mut out = Vec::new();
                    match dec.read_to_end(&mut out) {
                        Ok(_) if out.len() <= max_for_block => {
                            metadata_budget_used += out.len();
                            Some(out)
                        }
                        Ok(_) => {
                            if !metadata_budget_warned {
                                warnings.push(
                                    "Binary G-code metadata exceeded decompression budget; skipped remaining metadata blocks."
                                        .into(),
                                );
                                metadata_budget_warned = true;
                            }
                            None
                        }
                        Err(e) => {
                            handle_issue(
                                format!("failed decompressing binary G-code metadata block: {e}"),
                                &mut warnings,
                            )?;
                            None
                        }
                    }
                };
                if let Some(bytes) = decoded {
                    let text = String::from_utf8_lossy(&bytes);
                    apply_kv_metadata(&mut meta, &text);
                }
                if checksum_len > 0 && file.seek(SeekFrom::Current(checksum_len as i64)).is_err() {
                    handle_issue(
                        "failed seeking past binary G-code block checksum".into(),
                        &mut warnings,
                    )?;
                    break;
                }
            }
        } else {
            let skip = (payload_size + checksum_len) as i64;
            if file.seek(SeekFrom::Current(skip)).is_err() {
                handle_issue(
                    "failed seeking past binary G-code block".into(),
                    &mut warnings,
                )?;
                break;
            }
        }
        pos = after_payload;
    }

    if strict {
        if pos != file_len {
            return Err(SlicerError::InvalidOutput(
                "binary G-code exceeded block limit or left unparsed trailing bytes".into(),
            ));
        }
        if gcode_blocks == 0 {
            return Err(SlicerError::InvalidOutput(
                "binary G-code contains no G-code toolpath blocks".into(),
            ));
        }
    }

    Ok((meta, warnings))
}

fn parse_ascii_gcode_metadata_impl(
    path: &Path,
    strict: bool,
) -> Result<SliceMetadata, SlicerError> {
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

    if file_len <= HEAD_WINDOW + TAIL_WINDOW {
        let mut all = vec![0u8; file_len as usize];
        file.read_exact(&mut all)
            .map_err(|source| SlicerError::Io {
                context: format!("failed to read {}", path.display()),
                source,
            })?;
        if strict && all.contains(&0) {
            return Err(SlicerError::InvalidOutput(
                "ASCII G-code output contains unexpected NUL bytes".into(),
            ));
        }
        apply_gcode_comment_metadata(&mut meta, &String::from_utf8_lossy(&all));
    } else {
        let mut head_buf = vec![0u8; HEAD_WINDOW as usize];
        file.read_exact(&mut head_buf)
            .map_err(|source| SlicerError::Io {
                context: format!("failed to read header of {}", path.display()),
                source,
            })?;
        if strict && head_buf.contains(&0) {
            return Err(SlicerError::InvalidOutput(
                "ASCII G-code output contains unexpected NUL bytes".into(),
            ));
        }
        // Discard any partial trailing line crossing the 64 KiB boundary so a
        // truncated comment cannot corrupt a numeric metadata field.
        let head_slice = match head_buf.iter().rposition(|&b| b == b'\n') {
            Some(pos) => &head_buf[..pos],
            None => &head_buf[..0],
        };
        apply_gcode_comment_metadata(&mut meta, &String::from_utf8_lossy(head_slice));

        let tail_start = file_len - TAIL_WINDOW;
        file.seek(SeekFrom::Start(tail_start))
            .map_err(|source| SlicerError::Io {
                context: format!("failed to seek tail of {}", path.display()),
                source,
            })?;
        let mut tail_buf = vec![0u8; TAIL_WINDOW as usize];
        file.read_exact(&mut tail_buf)
            .map_err(|source| SlicerError::Io {
                context: format!("failed to read tail of {}", path.display()),
                source,
            })?;
        if strict && tail_buf.contains(&0) {
            return Err(SlicerError::InvalidOutput(
                "ASCII G-code output contains unexpected NUL bytes".into(),
            ));
        }
        // Discard any partial leading line crossing the tail window start.
        let tail_slice = match tail_buf.iter().position(|&b| b == b'\n') {
            Some(pos) => &tail_buf[pos + 1..],
            None => &tail_buf[..0],
        };
        apply_gcode_comment_metadata(&mut meta, &String::from_utf8_lossy(tail_slice));
    }

    if strict && !ascii_file_has_gcode_commands(path)? {
        return Err(SlicerError::InvalidOutput(
            "ASCII G-code output contains no recognizable G/M/T commands".into(),
        ));
    }

    Ok(meta)
}

fn ascii_file_has_gcode_commands(path: &Path) -> Result<bool, SlicerError> {
    let file = File::open(path).map_err(|source| SlicerError::Io {
        context: format!("failed to validate {}", path.display()),
        source,
    })?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader
            .read_until(b'\n', &mut buf)
            .map_err(|source| SlicerError::Io {
                context: format!("failed reading {}", path.display()),
                source,
            })?;
        if n == 0 {
            return Ok(false);
        }
        if buf.contains(&0) {
            return Err(SlicerError::InvalidOutput(
                "ASCII G-code output contains unexpected NUL bytes".into(),
            ));
        }
        let line = String::from_utf8_lossy(&buf);
        if is_gcode_command_line(&line) {
            return Ok(true);
        }
    }
}

fn is_gcode_command_line(raw: &str) -> bool {
    let code = raw.split(';').next().unwrap_or("").trim();
    if code.is_empty() {
        return false;
    }
    // Skip optional N<digits> line number prefix.
    let rest = if let Some(after_n) = code.strip_prefix(['N', 'n']) {
        let digits = after_n.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 {
            after_n[digits..].trim_start()
        } else {
            code
        }
    } else {
        code
    };
    let bytes = rest.as_bytes();
    bytes.len() >= 2
        && matches!(bytes[0], b'G' | b'g' | b'M' | b'm' | b'T' | b't')
        && bytes[1].is_ascii_digit()
}

/// Inspect a `.3mf` ZIP archive's Central Directory without external ZIP crates
/// to detect whether PrusaSlicer project settings are embedded.
fn zip_contains_prusa_config(path: &Path) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    if file_len < 22 {
        return Ok(false);
    }

    let tail_len = file_len.min(ZIP_EOCD_SEARCH_BYTES) as usize;
    let tail_start = file_len - tail_len as u64;
    file.seek(SeekFrom::Start(tail_start))?;
    let mut tail = vec![0u8; tail_len];
    file.read_exact(&mut tail)?;

    // Scan backwards for End of Central Directory signature `PK\x05\x06`.
    let eocd_pos = (0..=tail_len.saturating_sub(22)).rev().find(|&i| {
        &tail[i..i + 4] == b"PK\x05\x06" && {
            let comment_len = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            i + 22 + comment_len == tail_len
        }
    });
    let Some(eocd_pos) = eocd_pos else {
        return Ok(false);
    };

    let entries = u16::from_le_bytes([tail[eocd_pos + 10], tail[eocd_pos + 11]]) as usize;
    let cd_size = u32::from_le_bytes([
        tail[eocd_pos + 12],
        tail[eocd_pos + 13],
        tail[eocd_pos + 14],
        tail[eocd_pos + 15],
    ]) as u64;
    let cd_offset = u32::from_le_bytes([
        tail[eocd_pos + 16],
        tail[eocd_pos + 17],
        tail[eocd_pos + 18],
        tail[eocd_pos + 19],
    ]) as u64;

    if cd_offset
        .checked_add(cd_size)
        .is_none_or(|end| end > file_len)
    {
        return Ok(false);
    }

    file.seek(SeekFrom::Start(cd_offset))?;
    let mut cd_pos = 0u64;
    for _ in 0..entries.min(ZIP_MAX_ENTRIES) {
        if cd_size.saturating_sub(cd_pos) < 46 {
            break;
        }
        let mut hdr = [0u8; 46];
        if file.read_exact(&mut hdr).is_err() || &hdr[0..4] != b"PK\x01\x02" {
            break;
        }
        cd_pos += 46;
        let name_len = u16::from_le_bytes([hdr[28], hdr[29]]) as u64;
        let extra_len = u16::from_le_bytes([hdr[30], hdr[31]]) as u64;
        let comment_len = u16::from_le_bytes([hdr[32], hdr[33]]) as u64;
        let Some(next_pos) = cd_pos
            .checked_add(name_len)
            .and_then(|v| v.checked_add(extra_len))
            .and_then(|v| v.checked_add(comment_len))
        else {
            break;
        };
        if next_pos > cd_size {
            break;
        }
        if name_len <= 1024 {
            let mut name_buf = vec![0u8; name_len as usize];
            if file.read_exact(&mut name_buf).is_err() {
                break;
            }
            let name = String::from_utf8_lossy(&name_buf);
            let normalized = name.replace('\\', "/");
            if normalized.eq_ignore_ascii_case("Metadata/Slic3r_PE.config")
                || normalized.eq_ignore_ascii_case("Metadata/PrusaSlicer.config")
            {
                return Ok(true);
            }
            let skip = (extra_len + comment_len) as i64;
            if skip > 0 && file.seek(SeekFrom::Current(skip)).is_err() {
                break;
            }
        } else {
            let skip = (name_len + extra_len + comment_len) as i64;
            if file.seek(SeekFrom::Current(skip)).is_err() {
                break;
            }
        }
        cd_pos = next_pos;
    }

    Ok(false)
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

/// Atomically create a fresh, uniquely named directory inside `parent` using
/// `fs::create_dir` (never reusing an existing directory).
fn create_unique_owned_dir(parent: &Path, prefix: &str) -> Result<PathBuf, SlicerError> {
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    for _ in 0..128 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("{prefix}-{pid}-{nanos:09}-{seq}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(SlicerError::Io {
                    context: format!("failed to create temporary directory {}", dir.display()),
                    source,
                });
            }
        }
    }
    Err(SlicerError::InvalidOutput(format!(
        "could not allocate a unique temporary directory under {}",
        parent.display()
    )))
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

        // Add a thumbnail block (type 5, 6-byte params) + a GCode block (type 1).
        out.extend_from_slice(&5u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&4u32.to_le_bytes());
        out.extend_from_slice(&[0, 0, 16, 0, 16, 0]);
        out.extend_from_slice(&[1, 2, 3, 4]);
        out.extend_from_slice(&0u32.to_le_bytes());

        push_raw_block(&mut out, 1, b"G28\nG1 X10 Y10\n");
        out
    }

    fn build_minimal_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = Vec::new();
        let mut central = Vec::new();
        for (name, data) in entries {
            let offset = buf.len() as u32;
            let name_bytes = name.as_bytes();
            // Local file header
            buf.extend_from_slice(b"PK\x03\x04");
            buf.extend_from_slice(&20u16.to_le_bytes()); // version
            buf.extend_from_slice(&0u16.to_le_bytes()); // flags
            buf.extend_from_slice(&0u16.to_le_bytes()); // stored
            buf.extend_from_slice(&0u16.to_le_bytes()); // time
            buf.extend_from_slice(&0u16.to_le_bytes()); // date
            buf.extend_from_slice(&0u32.to_le_bytes()); // crc
            buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
            buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
            buf.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
            buf.extend_from_slice(name_bytes);
            buf.extend_from_slice(data);

            // Central directory header
            central.extend_from_slice(b"PK\x01\x02");
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
        }
        let cd_offset = buf.len() as u32;
        let cd_size = central.len() as u32;
        buf.extend_from_slice(&central);

        // End of central directory
        buf.extend_from_slice(b"PK\x05\x06");
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        buf.extend_from_slice(&cd_size.to_le_bytes());
        buf.extend_from_slice(&cd_offset.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf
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
    fn detects_embedded_prusa_config_in_3mf_archives() {
        let dir = temp_test_dir("3mf");
        let geom = dir.join("geometry-only.3mf");
        fs::write(
            &geom,
            build_minimal_zip(&[
                ("[Content_Types].xml", b"<Types/>"),
                ("3D/3dmodel.model", b"<model/>"),
                ("Metadata/Slic3r_PE_model.config", b"<config/>"),
            ]),
        )
        .unwrap();
        assert!(!is_3mf_with_slicer_config(&geom));

        let proj = dir.join("project.3mf");
        fs::write(
            &proj,
            build_minimal_zip(&[
                ("[Content_Types].xml", b"<Types/>"),
                ("3D/3dmodel.model", b"<model/>"),
                ("Metadata/Slic3r_PE.config", b"; printer_model = COREONE\n"),
            ]),
        )
        .unwrap();
        assert!(is_3mf_with_slicer_config(&proj));

        let _ = fs::remove_dir_all(&dir);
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
    fn validates_timeout_presets_extra_args_and_output_extension() {
        let dir = temp_test_dir("validate");
        let model = dir.join("part.stl");
        fs::write(&model, b"solid p\nendsolid p\n").unwrap();

        // Huge timeout rejected before spawning (never panics on Instant + Duration).
        let mut req = SliceRequest::new(model.clone());
        req.timeout = Duration::from_secs(u64::MAX);
        assert!(matches!(
            slice_model(&req),
            Err(SlicerError::InvalidInput(_))
        ));

        // Partial preset combination rejected clearly.
        let mut req = SliceRequest::new(model.clone());
        req.printer_profile = Some("Prusa CORE One".into());
        let err = slice_model(&req).expect_err("partial preset must fail");
        assert!(err.to_string().contains("--print-profile"), "{err}");
        assert!(err.to_string().contains("--material-profile"), "{err}");

        // Reserved flags with attached values rejected cleanly.
        assert!(validate_extra_args(&["--binary-gcode=0".into()]).is_err());
        assert!(validate_extra_args(&["--no-binary-gcode=1".into()]).is_err());
        assert!(validate_extra_args(&["--output=/tmp/x".into()]).is_err());
        assert!(validate_extra_args(&["-o/tmp/x".into()]).is_err());

        // Mismatched output extension vs binary/ASCII mode rejected.
        assert!(validate_output_extension(Path::new("out.gcode"), true).is_err());
        assert!(validate_output_extension(Path::new("out.bgcode"), false).is_err());
        assert!(validate_output_extension(Path::new("out.bgcode"), true).is_ok());
        assert!(validate_output_extension(Path::new("out.gcode"), false).is_ok());

        let _ = fs::remove_dir_all(&dir);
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
    fn parses_bgcode_and_ascii_gcode_metadata_and_handles_window_boundaries() {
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

        // Contiguous ASCII file (~90 KiB) with `; layer_height = 0.25` crossing byte 65536.
        let crossing_contig = dir.join("crossing_contig.gcode");
        let pad_len = 65_536 - 18; // put "; layer_height = 0" before 64KiB and ".25" after
        let mut content = format!("{}\n", ";".repeat(pad_len - 1));
        content.push_str("; layer_height = 0.25\nG28\n");
        content.push_str(&"G1 X1 Y1\n".repeat(3_000));
        fs::write(&crossing_contig, &content).unwrap();
        let (ascii, _) = parse_gcode_metadata(&crossing_contig).expect("parse contiguous ascii");
        assert_eq!(ascii.layer_height, Some(0.25));

        // Disjoint ASCII file (>220 KiB) with `; layer_height = 0.25` crossing 64KiB
        // must drop the split boundary line rather than corrupting it to 0.0,
        // and still read the intact footer metadata.
        let crossing_disjoint = dir.join("crossing_disjoint.gcode");
        let mut big = format!("{}\n", ";".repeat(pad_len - 1));
        big.push_str("; layer_height = 0.25\n");
        big.push_str(&"G1 X1 Y1\n".repeat(25_000));
        big.push_str("; filament used [g] = 4.25\n; printer_model = COREONE\n");
        fs::write(&crossing_disjoint, &big).unwrap();
        let (big_meta, _) = parse_gcode_metadata(&crossing_disjoint).expect("parse disjoint ascii");
        assert_eq!(big_meta.layer_height, None);
        assert_eq!(big_meta.printer_model.as_deref(), Some("COREONE"));
        assert_eq!(big_meta.filament_used_g, Some(4.25));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strict_validation_rejects_header_only_truncated_and_non_gcode_outputs() {
        let dir = temp_test_dir("strict");

        // 1. 10-byte bgcode header only (no G-code blocks).
        let header_only = dir.join("hdr.bgcode");
        let mut hdr = Vec::new();
        hdr.extend_from_slice(BGCODE_MAGIC);
        hdr.extend_from_slice(&1u32.to_le_bytes());
        hdr.extend_from_slice(&1u16.to_le_bytes());
        fs::write(&header_only, hdr).unwrap();
        assert!(validate_and_parse_sliced_output(&header_only, true).is_err());

        // 2. Real-looking bgcode missing its final 12 bytes (truncated G-code block).
        let full = build_fake_bgcode(
            "Producer=PrusaSlicer 2.9.4\n",
            "printer_model=COREONE\n",
            "estimated printing time (normal mode)=5m\n",
        );
        let truncated = dir.join("trunc.bgcode");
        fs::write(&truncated, &full[..full.len() - 12]).unwrap();
        assert!(validate_and_parse_sliced_output(&truncated, true).is_err());

        // 3. ASCII file containing only "error" (no G/M/T commands).
        let garbage = dir.join("garbage.gcode");
        fs::write(&garbage, "error\n").unwrap();
        assert!(validate_and_parse_sliced_output(&garbage, false).is_err());

        // 4. Valid ASCII G-code passes strict validation.
        let valid_ascii = dir.join("valid.gcode");
        fs::write(&valid_ascii, "; comment\nG28\nM104 S215\n").unwrap();
        assert!(validate_and_parse_sliced_output(&valid_ascii, false).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn mock_slicer_produces_atomic_bgcode_and_cleans_staging_and_datadir() {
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
# Simulate PrusaSlicer intermediate files in the staging directory.
printf 'intermediate' > "${{out}}.tmp"
printf 'postprocess' > "${{out}}.tmp.postprocess"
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

        // No stray staging dirs or .tmp/.postprocess files left behind in target dir.
        let stray: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with(".pmttm-slice") || n.contains(".tmp")
            })
            .collect();
        assert!(stray.is_empty(), "leftover staging files: {stray:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn mock_slicer_failure_timeout_and_wrapper_grandchild_cleanup() {
        let dir = temp_test_dir("mock-fail");
        let model = dir.join("part.stl");
        fs::write(&model, b"solid p\nendsolid p\n").unwrap();
        let existing_out = dir.join("part.bgcode");
        fs::write(&existing_out, b"KEEP-EXISTING").unwrap();

        // 1. Failing slicer must NOT clobber existing output or leave staging files behind.
        let fail_script = write_exec_script(
            &dir,
            "fail-slicer.sh",
            r#"#!/bin/sh
for a in "$@"; do
  case "$a" in
    --output=*)
      printf 'partial' > "${a#--output=}"
      printf 'partial2' > "${a#--output=}.tmp.postprocess"
      ;;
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

        // 2. Truncated/header-only binary output must be rejected without touching existing output.
        let trunc_script = write_exec_script(
            &dir,
            "trunc-slicer.sh",
            r#"#!/bin/sh
for a in "$@"; do
  case "$a" in
    --output=*) printf 'GCDE\001\000\000\000\001\000' > "${a#--output=}" ;;
  esac
done
"#,
        );
        req.slicer_bin = Some(trunc_script);
        let err = slice_model(&req).expect_err("header-only bgcode must fail");
        assert!(matches!(err, SlicerError::InvalidOutput(_)));
        assert_eq!(fs::read(&existing_out).unwrap(), b"KEEP-EXISTING");

        // 3. Wrapper spawning a grandchild that would write a marker after timeout
        //    must have its entire process group terminated cleanly.
        let marker = dir.join("grandchild-survived");
        let wrapper_script = write_exec_script(
            &dir,
            "wrapper-hang.sh",
            &format!(
                "#!/bin/sh\n(sleep 0.5 && touch \"{}\") &\nwait\n",
                marker.display()
            ),
        );
        req.slicer_bin = Some(wrapper_script);
        req.timeout = Duration::from_millis(150);
        let t0 = Instant::now();
        let err = slice_model(&req).expect_err("hanging wrapper must time out");
        assert!(matches!(err, SlicerError::TimedOut { .. }));
        assert!(t0.elapsed() < Duration::from_secs(3));
        thread::sleep(Duration::from_millis(650));
        assert!(
            !marker.exists(),
            "wrapper grandchild survived process-group kill"
        );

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

        let stray: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with(".pmttm-slice") || n.contains(".tmp")
            })
            .collect();
        assert!(stray.is_empty(), "leftover staging files: {stray:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_output_overwriting_input_or_config_including_dotdot_and_symlinks() {
        let dir = temp_test_dir("collision");
        let model = dir.join("box.stl");
        fs::write(&model, b"solid b\nendsolid b\n").unwrap();
        let cfg = dir.join("profile.ini");
        fs::write(&cfg, "layer_height = 0.2\n").unwrap();

        // Direct collision
        let mut req = SliceRequest::new(model.clone());
        req.config_paths = vec![cfg.clone()];
        req.output = Some(model.clone());
        assert!(matches!(
            slice_model(&req),
            Err(SlicerError::InvalidInput(_))
        ));
        req.output = Some(cfg.clone());
        assert!(matches!(
            slice_model(&req),
            Err(SlicerError::InvalidInput(_))
        ));

        // Missing intermediate subdir + `..` pointing back at input or config!
        req.output = Some(dir.join("new-subdir").join("..").join("box.stl"));
        assert!(matches!(
            slice_model(&req),
            Err(SlicerError::InvalidInput(_))
        ));
        assert!(
            !dir.join("new-subdir").exists(),
            "collision rejection should not create missing intermediate directory"
        );
        req.output = Some(dir.join("new-folder").join("..").join("profile.ini"));
        assert!(matches!(
            slice_model(&req),
            Err(SlicerError::InvalidInput(_))
        ));
        assert!(!dir.join("new-folder").exists());

        // Symlink pointing at input model or config must also be rejected.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link_to_model = dir.join("alias-model.bgcode");
            symlink(&model, &link_to_model).unwrap();
            let link_to_cfg = dir.join("alias-cfg.bgcode");
            symlink(&cfg, &link_to_cfg).unwrap();
            let dummy_slicer = write_exec_script(&dir, "dummy.sh", "#!/bin/sh\nexit 1\n");

            req.slicer_bin = Some(dummy_slicer);
            req.output = Some(link_to_model);
            assert!(matches!(
                slice_model(&req),
                Err(SlicerError::InvalidInput(_))
            ));
            req.output = Some(link_to_cfg);
            assert!(matches!(
                slice_model(&req),
                Err(SlicerError::InvalidInput(_))
            ));
        }

        // Originals remain untouched.
        assert_eq!(fs::read(&model).unwrap(), b"solid b\nendsolid b\n");
        assert_eq!(fs::read(&cfg).unwrap(), b"layer_height = 0.2\n");

        let _ = fs::remove_dir_all(&dir);
    }
}
