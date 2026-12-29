use std::path::PathBuf;

pub const DEFAULT_BIND: &str = "127.0.0.1:7431";
pub const DEFAULT_DAEMON_URL: &str = "http://127.0.0.1:7431";
pub const DEFAULT_PRINTER_URL: &str = "http://prusalink.local";
/// Maximum upload payload size accepted by `pmttmd` (`POST /api/v1/files/upload`).
pub const MAX_UPLOAD_BYTES: u64 = 128 * 1024 * 1024;

pub fn default_data_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("pmttm");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".local/share/pmttm");
    }
    PathBuf::from(".pmttm")
}

pub fn default_config_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("pmttm");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".config/pmttm");
    }
    PathBuf::from(".pmttm")
}

pub fn default_desktop_settings_path() -> PathBuf {
    default_config_dir().join("desktop.json")
}

pub fn default_api_key_file() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("prusa/prusalink");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".config/prusa/prusalink");
    }
    PathBuf::from("prusalink")
}

/// Normalize an arbitrary job or file name into a safe filesystem slug.
pub fn sanitize_slug(raw: &str) -> String {
    let base = raw
        .rsplit('/')
        .next()
        .unwrap_or(raw)
        .strip_suffix(".bgcode")
        .or_else(|| raw.rsplit('/').next().unwrap_or(raw).strip_suffix(".gcode"))
        .or_else(|| raw.rsplit('/').next().unwrap_or(raw).strip_suffix(".BGC"))
        .unwrap_or_else(|| raw.rsplit('/').next().unwrap_or(raw));

    let mut out = String::with_capacity(base.len().min(48));
    let mut prev_dash = false;
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        "print".to_owned()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_slug;

    #[test]
    fn slug_strips_extensions_and_special_chars() {
        assert_eq!(
            sanitize_slug("Spatula_Printables_QOI_0.4n_0.2mm_PLA_COREONE_20m.bgcode"),
            "spatula-printables-qoi-0-4n-0-2mm-pla-coreone-20"
        );
        assert_eq!(sanitize_slug("/usb/Benchy Rules!.bgcode"), "benchy-rules");
        assert_eq!(sanitize_slug("///"), "print");
    }
}
