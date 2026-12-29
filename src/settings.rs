use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::app_meta::DATA_DIR_NAME;
use crate::i18n::Language;
use crate::ui::theme::ThemeMode;

pub const DEFAULT_WINDOW_WIDTH: f32 = 1280.0;
pub const DEFAULT_WINDOW_HEIGHT: f32 = 800.0;
pub const MIN_WINDOW_WIDTH: f32 = 920.0;
pub const MIN_WINDOW_HEIGHT: f32 = 580.0;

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
        }
    }
}

impl AppSettings {
    pub fn resolved_window_size(&self, work_w: f32, work_h: f32) -> (f32, f32) {
        let max_w = (work_w - 40.0).max(MIN_WINDOW_WIDTH);
        let max_h = (work_h - 60.0).max(MIN_WINDOW_HEIGHT);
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
