use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::app_meta::DATA_DIR_NAME;
use crate::core::types::SortOrder;
use crate::i18n::Language;
use crate::ui::theme::ThemeMode;

pub const DEFAULT_WINDOW_WIDTH: f32 = 1200.0;
pub const DEFAULT_WINDOW_HEIGHT: f32 = 720.0;
pub const MIN_WINDOW_WIDTH: f32 = 920.0;
pub const MIN_WINDOW_HEIGHT: f32 = 560.0;

pub const DEFAULT_LEFT_PANE_WIDTH: f32 = 228.0;
pub const MIN_LEFT_PANE_WIDTH: f32 = 180.0;
pub const MAX_LEFT_PANE_WIDTH: f32 = 420.0;

pub const DEFAULT_RIGHT_PANE_WIDTH: f32 = 372.0;
pub const MIN_RIGHT_PANE_WIDTH: f32 = 260.0;
pub const MAX_RIGHT_PANE_WIDTH: f32 = 720.0;

pub const MAX_SEARCH_HISTORY: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FolderEntry {
    pub path: PathBuf,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FolderPreset {
    pub name: String,
    pub folders: Vec<FolderEntry>,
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

fn default_left_w() -> f32 {
    DEFAULT_LEFT_PANE_WIDTH
}

fn default_right_w() -> f32 {
    DEFAULT_RIGHT_PANE_WIDTH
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
    #[serde(default = "default_left_w")]
    pub left_pane_width: f32,
    #[serde(default = "default_right_w")]
    pub right_pane_width: f32,
    #[serde(default)]
    pub right_pane_collapsed: bool,
    #[serde(default)]
    pub sort_order: SortOrder,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default)]
    pub search_history: Vec<String>,
    #[serde(default)]
    pub folder_presets: Vec<FolderPreset>,
    #[serde(default)]
    pub active_preset: Option<String>,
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
            left_pane_width: default_left_w(),
            right_pane_width: default_right_w(),
            right_pane_collapsed: false,
            sort_order: SortOrder::Relevance,
            case_sensitive: false,
            search_history: Vec::new(),
            folder_presets: Vec::new(),
            active_preset: None,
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

    /// Clamps left & right pane widths within safe bounds and guarantees room for the center pane.
    pub fn clamp_pane_widths(&mut self, viewport_width: f32, center_min_width: f32) {
        self.left_pane_width = self
            .left_pane_width
            .clamp(MIN_LEFT_PANE_WIDTH, MAX_LEFT_PANE_WIDTH);
        self.right_pane_width = self
            .right_pane_width
            .clamp(MIN_RIGHT_PANE_WIDTH, MAX_RIGHT_PANE_WIDTH);

        if viewport_width <= 0.0 {
            return;
        }
        let splitter_budget = if self.right_pane_collapsed { 5.0 } else { 10.0 };
        let avail = (viewport_width - center_min_width - splitter_budget).max(MIN_LEFT_PANE_WIDTH);
        if self.right_pane_collapsed {
            self.left_pane_width = self
                .left_pane_width
                .min(avail)
                .clamp(MIN_LEFT_PANE_WIDTH, MAX_LEFT_PANE_WIDTH);
        } else if self.left_pane_width + self.right_pane_width > avail {
            let max_right = (avail - self.left_pane_width).max(MIN_RIGHT_PANE_WIDTH);
            self.right_pane_width = self
                .right_pane_width
                .min(max_right)
                .clamp(MIN_RIGHT_PANE_WIDTH, MAX_RIGHT_PANE_WIDTH);
            if self.left_pane_width + self.right_pane_width > avail {
                let max_left = (avail - self.right_pane_width).max(MIN_LEFT_PANE_WIDTH);
                self.left_pane_width = self
                    .left_pane_width
                    .min(max_left)
                    .clamp(MIN_LEFT_PANE_WIDTH, MAX_LEFT_PANE_WIDTH);
            }
        }
    }

    pub fn push_search_history(&mut self, query: &str) {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return;
        }
        self.search_history.retain(|q| q != trimmed);
        self.search_history.insert(0, trimmed.to_string());
        if self.search_history.len() > MAX_SEARCH_HISTORY {
            self.search_history.truncate(MAX_SEARCH_HISTORY);
        }
    }

    pub fn clear_search_history(&mut self) {
        self.search_history.clear();
    }

    pub fn save_folder_preset(&mut self, name: &str) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(existing) = self
            .folder_presets
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(trimmed))
        {
            existing.name = trimmed.to_string();
            existing.folders = self.folders.clone();
        } else {
            self.folder_presets.push(FolderPreset {
                name: trimmed.to_string(),
                folders: self.folders.clone(),
            });
        }
        self.active_preset = Some(trimmed.to_string());
        true
    }

    pub fn apply_folder_preset(&mut self, name: &str) -> bool {
        let Some(preset) = self
            .folder_presets
            .iter()
            .find(|p| p.name == name)
            .cloned()
        else {
            return false;
        };
        self.folders = preset.folders;
        self.active_preset = Some(preset.name);
        true
    }

    pub fn delete_folder_preset(&mut self, name: &str) -> bool {
        let before = self.folder_presets.len();
        self.folder_presets.retain(|p| p.name != name);
        if self.active_preset.as_deref() == Some(name) {
            self.active_preset = None;
        }
        self.folder_presets.len() != before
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
    let mut settings: AppSettings = serde_json::from_str(clean).unwrap_or_default();
    settings.clamp_pane_widths(
        settings.window_width as f32,
        crate::ui::app_view::CENTER_PANE_MIN_WIDTH,
    );
    settings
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

    #[test]
    fn pane_width_clamping_and_settings_roundtrip() {
        let mut s = AppSettings {
            left_pane_width: 999.0,
            right_pane_width: 50.0,
            right_pane_collapsed: false,
            ..Default::default()
        };
        s.clamp_pane_widths(1200.0, CENTER_PANE_MIN_WIDTH);
        assert_eq!(s.left_pane_width, MAX_LEFT_PANE_WIDTH);
        assert_eq!(s.right_pane_width, MIN_RIGHT_PANE_WIDTH);

        // Tight viewport ensures center pane retains at least CENTER_PANE_MIN_WIDTH
        s.left_pane_width = 400.0;
        s.right_pane_width = 600.0;
        s.clamp_pane_widths(920.0, CENTER_PANE_MIN_WIDTH);
        assert!(s.left_pane_width + s.right_pane_width + CENTER_PANE_MIN_WIDTH <= 920.0);

        // Backward-compat JSON without Phase 3 fields parses with safe defaults
        let legacy_json = r#"{"folders":[],"respect_gitignore":true,"theme":"dark","language":"ja"}"#;
        let parsed: AppSettings = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.left_pane_width, DEFAULT_LEFT_PANE_WIDTH);
        assert_eq!(parsed.right_pane_width, DEFAULT_RIGHT_PANE_WIDTH);
        assert!(!parsed.right_pane_collapsed);
        assert_eq!(parsed.sort_order, SortOrder::Relevance);
        assert!(!parsed.case_sensitive);
    }

    #[test]
    fn search_history_deduplicates_and_caps_at_max() {
        let mut s = AppSettings::default();
        s.push_search_history("  ");
        assert!(s.search_history.is_empty());

        for i in 0..25 {
            s.push_search_history(&format!("query_{i}"));
        }
        assert_eq!(s.search_history.len(), MAX_SEARCH_HISTORY);
        assert_eq!(s.search_history[0], "query_24");

        // Re-pushing an older query moves it to the top without duplicates
        s.push_search_history("query_10");
        assert_eq!(s.search_history.len(), MAX_SEARCH_HISTORY);
        assert_eq!(s.search_history[0], "query_10");
        assert_eq!(
            s.search_history.iter().filter(|q| *q == "query_10").count(),
            1
        );

        s.clear_search_history();
        assert!(s.search_history.is_empty());
    }

    #[test]
    fn folder_presets_save_apply_update_and_delete() {
        let mut s = AppSettings::default();
        let dir_a = PathBuf::from(r"C:\Work\Alpha");
        let dir_b = PathBuf::from(r"C:\Work\Beta");
        s.folders = vec![FolderEntry {
            path: dir_a.clone(),
            enabled: true,
        }];
        assert!(!s.save_folder_preset("   "));
        assert!(s.save_folder_preset("Alpha Project"));
        assert_eq!(s.active_preset.as_deref(), Some("Alpha Project"));

        s.folders = vec![FolderEntry {
            path: dir_b.clone(),
            enabled: true,
        }];
        assert!(s.save_folder_preset("Beta Project"));
        assert_eq!(s.folder_presets.len(), 2);

        // Switch back to Alpha Project
        assert!(s.apply_folder_preset("Alpha Project"));
        assert_eq!(s.folders.len(), 1);
        assert_eq!(s.folders[0].path, dir_a);
        assert_eq!(s.active_preset.as_deref(), Some("Alpha Project"));

        // Serialize + deserialize roundtrip preserves presets & history
        let json = serde_json::to_string(&s).unwrap();
        let restored: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.folder_presets.len(), 2);
        assert_eq!(restored.active_preset.as_deref(), Some("Alpha Project"));

        // Delete active preset
        assert!(s.delete_folder_preset("Alpha Project"));
        assert_eq!(s.folder_presets.len(), 1);
        assert_eq!(s.active_preset, None);
    }
}
