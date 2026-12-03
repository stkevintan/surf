//! Persisted user interface preferences (`data_dir()/settings.json`).
//!
//! Stores layout and workflow toggles that belong to the user rather than to a
//! specific `.surf` project (`docs/architecture.md §3.12`).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use surf_core::song::DEFAULT_HAND_SPLIT_KEY;

use crate::theme::size;

/// Current on-disk schema version for `settings.json`.
pub const SETTINGS_VERSION: u32 = 1;
/// Inclusive bounds for Musical Typing octave transpose (`C0..=C7` around `C3`).
pub const TYPING_OCTAVE_MIN: i8 = -3;
pub const TYPING_OCTAVE_MAX: i8 = 4;

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

/// User-scoped UI preferences persisted across launches.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    pub version: u32,
    pub show_library: bool,
    pub show_inspector: bool,
    pub show_toolbar: bool,
    pub show_editor: bool,
    pub editor_h: f32,
    pub show_global_tracks: bool,
    pub perform_live_stage: bool,
    pub metronome: bool,
    pub count_in: bool,
    pub typing_octave: i8,
    pub hand_split_key: u8,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            show_library: false,
            show_inspector: true,
            show_toolbar: true,
            show_editor: true,
            editor_h: size::EDITOR_H,
            show_global_tracks: false,
            perform_live_stage: true,
            metronome: false,
            count_in: false,
            typing_octave: 0,
            hand_split_key: DEFAULT_HAND_SPLIT_KEY,
        }
    }
}

impl UiSettings {
    /// Clamp numeric fields into valid ranges and normalize the schema version.
    pub fn repair(&mut self) {
        self.version = SETTINGS_VERSION;
        if !self.editor_h.is_finite() {
            self.editor_h = size::EDITOR_H;
        }
        self.editor_h = self.editor_h.clamp(size::EDITOR_MIN_H, 1200.0);
        self.typing_octave = self
            .typing_octave
            .clamp(TYPING_OCTAVE_MIN, TYPING_OCTAVE_MAX);
        self.hand_split_key = self.hand_split_key.clamp(21, 108);
    }

    /// Whether desktop startup/shutdown should read and write `settings.json`.
    /// Disabled under `SURF_UI` screenshot runs and `SURF_NO_SETTINGS`.
    pub fn persistence_enabled() -> bool {
        std::env::var_os("SURF_UI").is_none() && std::env::var_os("SURF_NO_SETTINGS").is_none()
    }

    /// Default file location inside Surf's per-user data directory.
    pub fn default_path() -> Option<PathBuf> {
        Some(surf_platform::dirs::data_dir().join("settings.json"))
    }

    /// Load settings from `path`, returning `None` if missing, unreadable,
    /// corrupt, or written by a newer incompatible schema version.
    pub fn load_from(path: &Path) -> Option<Self> {
        let raw = fs::read_to_string(path).ok()?;
        let mut parsed: Self = serde_json::from_str(&raw).ok()?;
        if parsed.version == 0 || parsed.version > SETTINGS_VERSION {
            return None;
        }
        parsed.repair();
        Some(parsed)
    }

    /// Load settings from the default location when persistence is enabled.
    pub fn load_default() -> Option<Self> {
        if !Self::persistence_enabled() {
            return None;
        }
        Self::default_path().and_then(|p| Self::load_from(&p))
    }

    /// Atomically write settings JSON to `path` via a sibling temporary file.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        let mut normalized = self.clone();
        normalized.repair();
        let bytes =
            serde_json::to_vec_pretty(&normalized).context("serializing Surf UI settings")?;

        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)
            .with_context(|| format!("creating settings directory {}", parent.display()))?;

        let tmp_name = format!(
            ".settings.{}.{}.tmp",
            std::process::id(),
            NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed)
        );
        let tmp_path = parent.join(tmp_name);
        let write_result = (|| -> Result<()> {
            let mut file = fs::File::create(&tmp_path)
                .with_context(|| format!("creating temp settings file {}", tmp_path.display()))?;
            file.write_all(&bytes)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp_path, path)
                .with_context(|| format!("replacing settings file {}", path.display()))?;
            Ok(())
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
        write_result
    }

    /// Persist to the default path when persistence is enabled, ignoring I/O
    /// errors so UI interactions never crash if the disk is read-only.
    pub fn save_default(&self) {
        if !Self::persistence_enabled() {
            return;
        }
        if let Some(path) = Self::default_path() {
            let _ = self.save_to(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "surf-settings-test-{}-{}",
            std::process::id(),
            NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::create_dir_all(&dir);
        dir.join(name)
    }

    #[test]
    fn settings_roundtrip_and_repair() {
        let path = temp_path("settings.json");
        let mut s = UiSettings {
            version: SETTINGS_VERSION,
            show_library: true,
            show_inspector: false,
            show_toolbar: false,
            show_editor: true,
            editor_h: 9999.0, // out of range -> clamped on save
            show_global_tracks: true,
            perform_live_stage: false,
            metronome: true,
            count_in: true,
            typing_octave: 9, // out of range -> clamped to TYPING_OCTAVE_MAX (4)
            hand_split_key: 55,
        };
        s.save_to(&path).unwrap();

        let loaded = UiSettings::load_from(&path).expect("settings should load");
        assert!(loaded.show_library);
        assert!(!loaded.show_inspector);
        assert!(!loaded.show_toolbar);
        assert!(loaded.show_global_tracks);
        assert!(!loaded.perform_live_stage);
        assert!(loaded.metronome);
        assert!(loaded.count_in);
        assert_eq!(loaded.editor_h, 1200.0);
        assert_eq!(loaded.typing_octave, TYPING_OCTAVE_MAX);
        assert_eq!(loaded.hand_split_key, 55);

        // Clean up temp directory.
        s.repair();
        assert_eq!(loaded, s);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn corrupt_and_future_version_settings_fall_back_safely() {
        let path = temp_path("bad.json");
        fs::write(&path, "{not valid json").unwrap();
        assert!(UiSettings::load_from(&path).is_none());

        fs::write(&path, r#"{"version": 999, "show_library": true}"#).unwrap();
        assert!(UiSettings::load_from(&path).is_none());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
