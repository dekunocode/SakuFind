use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::app_meta::DATA_DIR_NAME;
use crate::i18n::Language;
use crate::ui::theme::ThemeMode;

pub const DEFAULT_WINDOW_WIDTH: f32 = 1200.0;
pub const DEFAULT_WINDOW_HEIGHT: f32 = 720.0;
pub const MIN_WINDOW_WIDTH: f32 = 920.0;
pub const MIN_WINDOW_HEIGHT: f32 = 560.0;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FolderEntry {
    pub path: PathBuf,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

fn default_win_w() -> f64 {
    DEFAULT_WINDOW_WIDTH as f64
}

fn default_win_h() -> f64 {
    DEFAULT_WINDOW_HEIGHT as f64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub folders: Vec<FolderEntry>,
    pub respect_gitignore: bool,
    pub theme: ThemeMode,
    pub language: Language,
    pub window_width: f64,
    pub window_height: f64,
    pub window_maximized: bool,
    #[cfg(not(feature = "offline"))]
    pub auto_check_updates: bool,
    #[cfg(not(feature = "offline"))]
    pub last_update_check_epoch: u64,
}

impl Default for AppSettings {
    fn default() -> Self {
        let locale = crate::win32::system_locale_name();
        let language = if locale.to_ascii_lowercase().starts_with("ja") {
            Language::Ja
        } else {
            Language::En
        };
        Self {
            folders: Vec::new(),
            respect_gitignore: true,
            theme: ThemeMode::Dark,
            language,
            window_width: default_win_w(),
            window_height: default_win_h(),
            window_maximized: false,
            #[cfg(not(feature = "offline"))]
            auto_check_updates: true,
            #[cfg(not(feature = "offline"))]
            last_update_check_epoch: 0,
        }
    }
}

impl AppSettings {
    pub fn resolved_window_size(&self, work_w: f32, work_h: f32) -> (f32, f32) {
        let max_w = (work_w - 40.0).max(MIN_WINDOW_WIDTH);
        // Reserve 72px for Windows taskbar (40-48px) + window frame so 1366x768 & 1280x720 fit cleanly.
        let max_h = (work_h - 72.0).max(MIN_WINDOW_HEIGHT);
        let w = (self.window_width as f32).clamp(MIN_WINDOW_WIDTH, max_w);
        let h = (self.window_height as f32).clamp(MIN_WINDOW_HEIGHT, max_h);
        (w, h)
    }

    pub fn enabled_roots(&self) -> Vec<PathBuf> {
        self.folders
            .iter()
            .filter(|f| f.enabled && f.path.is_dir())
            .map(|f| f.path.clone())
            .collect()
    }
}

/// Returns `%LOCALAPPDATA%\SakuFind` (honors `LOCALAPPDATA` env override for isolated QA).
pub fn data_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(local).join(DATA_DIR_NAME);
    }
    if let Some(home) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join("AppData")
            .join("Local")
            .join(DATA_DIR_NAME);
    }
    std::env::temp_dir().join(DATA_DIR_NAME)
}

pub fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

pub fn index_db_path() -> PathBuf {
    data_dir().join("index.db")
}

pub fn load_settings() -> AppSettings {
    let path = settings_path();
    let Ok(raw) = fs::read_to_string(&path) else {
        return AppSettings::default();
    };
    let clean = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
    serde_json::from_str(clean).unwrap_or_default()
}

pub fn save_settings(settings: &AppSettings) -> Result<(), String> {
    let dir = data_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("create data dir: {e}"))?;
    let json =
        serde_json::to_string_pretty(settings).map_err(|e| format!("serialize settings: {e}"))?;
    let path = settings_path();
    let tmp = dir.join("settings.json.tmp");
    fs::write(&tmp, json).map_err(|e| format!("write settings tmp: {e}"))?;
    fs::rename(&tmp, &path).or_else(|_| {
        fs::copy(&tmp, &path)
            .and_then(|_| fs::remove_file(&tmp))
            .map_err(|e| format!("save settings: {e}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::app_view::{CENTER_PANE_MIN_WIDTH, LEFT_PANE_WIDTH};
    use crate::ui::preview::RIGHT_PANE_WIDTH;

    #[test]
    fn three_panes_fit_within_min_window_width() {
        let total_min = LEFT_PANE_WIDTH + CENTER_PANE_MIN_WIDTH + RIGHT_PANE_WIDTH;
        assert!(
            total_min <= MIN_WINDOW_WIDTH,
            "3-pane min width {total_min} exceeds MIN_WINDOW_WIDTH {MIN_WINDOW_WIDTH}"
        );
    }

    #[test]
    fn default_window_fits_standard_laptop_screens_with_taskbar_margin() {
        let s = AppSettings::default();
        assert_eq!(s.resolved_window_size(1920.0, 1080.0), (1200.0, 720.0));
        // 1366x768 laptop
        let (w_768, h_768) = s.resolved_window_size(1366.0, 768.0);
        assert_eq!(w_768, 1200.0);
        assert!(h_768 <= 696.0);
        // 1280x720 / 1920x1080@150% logical px laptop
        let (w_720, h_720) = s.resolved_window_size(1280.0, 720.0);
        assert_eq!(w_720, 1200.0);
        assert!(h_720 <= 648.0);
    }
}
