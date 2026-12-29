//! Persistent user settings for `pmttm-desktop`.
//!
//! Stored as human-readable JSON under `$XDG_CONFIG_HOME/pmttm/desktop.json`
//! (or `~/.config/pmttm/desktop.json`). Explicit CLI flags and environment
//! variables override saved values for a single launch without mutating the
//! file until the user saves or changes a setting in the UI.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use pmttm_core::DEFAULT_DAEMON_URL;
use serde::{Deserialize, Serialize};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn default_daemon_url() -> String {
    DEFAULT_DAEMON_URL.to_owned()
}

fn default_true() -> bool {
    true
}

/// Persistent preferences for `pmttm-desktop`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopSettings {
    #[serde(default = "default_daemon_url")]
    pub daemon_url: String,
    pub chat_profile: Option<String>,
    pub chat_launcher: Option<PathBuf>,
    pub chat_bin: Option<PathBuf>,
    pub chat_state_dir: Option<PathBuf>,
    pub slicer_bin: Option<PathBuf>,
    pub slicer_config: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub chat_open: bool,
    #[serde(default = "default_true")]
    pub camera_live: bool,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            daemon_url: default_daemon_url(),
            chat_profile: None,
            chat_launcher: None,
            chat_bin: None,
            chat_state_dir: None,
            slicer_bin: None,
            slicer_config: None,
            chat_open: true,
            camera_live: true,
        }
    }
}

impl DesktopSettings {
    /// Return a copy with trimmed strings and empty paths cleared to `None`.
    pub fn normalized(&self) -> Self {
        let daemon_url = self.daemon_url.trim();
        let daemon_url = if daemon_url.is_empty() {
            default_daemon_url()
        } else {
            daemon_url.to_owned()
        };
        Self {
            daemon_url,
            chat_profile: trim_opt_str(self.chat_profile.as_deref()),
            chat_launcher: trim_opt_path(self.chat_launcher.as_deref()),
            chat_bin: trim_opt_path(self.chat_bin.as_deref()),
            chat_state_dir: trim_opt_path(self.chat_state_dir.as_deref()),
            slicer_bin: trim_opt_path(self.slicer_bin.as_deref()),
            slicer_config: trim_opt_path(self.slicer_config.as_deref()),
            chat_open: self.chat_open,
            camera_live: self.camera_live,
        }
    }

    /// Load settings from `path`, returning defaults if the file does not exist.
    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(raw) => serde_json::from_str::<Self>(&raw)
                .map(|s| s.normalized())
                .map_err(|err| format!("failed to parse {}: {err}", path.display())),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(format!("failed to read {}: {err}", path.display())),
        }
    }

    /// Atomically write pretty-printed JSON settings to `path`.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let normalized = self.normalized();
        let mut json = serde_json::to_string_pretty(&normalized)
            .map_err(|err| format!("failed to serialize desktop settings: {err}"))?;
        json.push('\n');

        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;

        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("desktop.json");
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));

        fs::write(&tmp_path, json.as_bytes())
            .map_err(|err| format!("failed to write {}: {err}", tmp_path.display()))?;
        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("failed to save {}: {err}", path.display()));
        }
        Ok(())
    }
}

fn trim_opt_str(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn trim_opt_path(raw: Option<&Path>) -> Option<PathBuf> {
    raw.and_then(|p| match p.to_str() {
        Some(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        }
        None => (!p.as_os_str().is_empty()).then(|| p.to_path_buf()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_settings_path(name: &str) -> PathBuf {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir()
            .join(format!("pmttm-settings-test-{}-{seq}", std::process::id()))
            .join(name)
    }

    #[test]
    fn missing_file_returns_defaults() {
        let path = temp_settings_path("missing.json");
        let loaded = DesktopSettings::load(&path).expect("load missing");
        assert_eq!(loaded, DesktopSettings::default());
    }

    #[test]
    fn save_and_load_round_trip_normalizes_empty_fields() {
        let path = temp_settings_path("desktop.json");
        let raw = DesktopSettings {
            daemon_url: "  http://127.0.0.1:8888  ".into(),
            chat_profile: Some("  my-vl-profile  ".into()),
            chat_launcher: Some(PathBuf::from("   ")),
            chat_bin: Some(PathBuf::from(" /opt/playtime-chat ")),
            chat_state_dir: Some(PathBuf::from("")),
            slicer_bin: Some(PathBuf::from(" /usr/bin/prusa-slicer ")),
            slicer_config: Some(PathBuf::from("   ")),
            chat_open: false,
            camera_live: false,
        };
        raw.save(&path).expect("save settings");
        let loaded = DesktopSettings::load(&path).expect("reload settings");
        assert_eq!(loaded.daemon_url, "http://127.0.0.1:8888");
        assert_eq!(loaded.chat_profile.as_deref(), Some("my-vl-profile"));
        assert_eq!(loaded.chat_launcher, None);
        assert_eq!(loaded.chat_bin, Some(PathBuf::from("/opt/playtime-chat")));
        assert_eq!(loaded.chat_state_dir, None);
        assert_eq!(
            loaded.slicer_bin,
            Some(PathBuf::from("/usr/bin/prusa-slicer"))
        );
        assert_eq!(loaded.slicer_config, None);
        assert!(!loaded.chat_open);
        assert!(!loaded.camera_live);

        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn partial_json_fills_defaults_for_missing_fields() {
        let path = temp_settings_path("partial.json");
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, r#"{"chat_profile": "qwen-vl"}"#).expect("write");

        let loaded = DesktopSettings::load(&path).expect("load partial");
        assert_eq!(loaded.daemon_url, DEFAULT_DAEMON_URL);
        assert_eq!(loaded.chat_profile.as_deref(), Some("qwen-vl"));
        assert_eq!(loaded.slicer_bin, None);
        assert_eq!(loaded.slicer_config, None);
        assert!(loaded.chat_open);
        assert!(loaded.camera_live);

        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn invalid_json_returns_error() {
        let path = temp_settings_path("broken.json");
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, "{not valid json").expect("write");

        let err = DesktopSettings::load(&path).expect_err("broken json should fail");
        assert!(err.contains("failed to parse"));

        let _ = fs::remove_dir_all(path.parent().expect("parent"));
    }
}
