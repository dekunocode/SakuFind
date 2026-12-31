//! Complete, zero-leftover application data cleanup and uninstall preparation.
//!
//! Strictly uses `app_meta` identifiers so `--features offline` never leaks normal-build names.
//! Never modifies or deletes any user-indexed source files; only removes application-owned
//! directories/files (`%LOCALAPPDATA%\<DATA_DIR_NAME>`, `%TEMP%\<DATA_DIR_NAME>`,
//! SendTo shortcut, and `<exe>.old` / `<exe>.part` updater temp files).

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::thread;
use std::time::Duration;

use crate::app_meta::DATA_DIR_NAME;
use crate::sendto;
use crate::settings;

const RETRY_ATTEMPTS: usize = 12;
const RETRY_DELAY_MS: u64 = 25;

/// Resolved locations owned by the application.
/// Injectable for isolated unit tests and QA without touching production user data.
#[derive(Debug, Clone)]
pub struct CleanupTargets {
    pub data_dir: PathBuf,
    pub temp_dir: PathBuf,
    pub sendto_dir: Option<PathBuf>,
    pub exe_path: Option<PathBuf>,
}

impl CleanupTargets {
    /// Detects the active application's owned directories and files from the current environment.
    pub fn detect_default() -> Self {
        Self {
            data_dir: settings::data_dir(),
            temp_dir: std::env::temp_dir().join(DATA_DIR_NAME),
            sendto_dir: sendto::default_sendto_dir().ok(),
            exe_path: std::env::current_exe().ok(),
        }
    }

    /// Returns updater temporary sibling paths (`<exe>.old`, `<exe>.part`) that currently exist.
    pub fn existing_updater_temps(&self) -> Vec<PathBuf> {
        let Some(ref exe) = self.exe_path else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for suffix in [".old", ".part"] {
            let p = append_file_suffix(exe, suffix);
            if p.is_file() {
                out.push(p);
            }
        }
        out
    }

    /// Returns the SendTo shortcut path if `sendto_dir` is known.
    pub fn sendto_shortcut_path(&self) -> Option<PathBuf> {
        self.sendto_dir.as_deref().map(sendto::shortcut_path_in)
    }

    fn temp_dir_is_same_as_data_dir(&self) -> bool {
        paths_equivalent(&self.data_dir, &self.temp_dir)
    }
}

/// Snapshot of existing application-owned files and their total disk footprint.
#[derive(Debug, Clone, Default)]
pub struct CleanupSummary {
    pub data_dir_exists: bool,
    pub data_dir_bytes: u64,
    pub temp_dir_exists: bool,
    pub temp_dir_bytes: u64,
    pub sendto_exists: bool,
    pub sendto_bytes: u64,
    pub updater_temp_files: Vec<PathBuf>,
    pub updater_temp_bytes: u64,
    pub total_bytes: u64,
}

/// Item that could not be removed during cleanup (e.g., `pdfium.dll` locked while loaded).
#[derive(Debug, Clone)]
pub struct RemainingItem {
    pub path: PathBuf,
    pub reason: String,
}

/// Result of executing full application data cleanup.
#[derive(Debug, Clone, Default)]
pub struct CleanupReport {
    pub removed_paths: Vec<PathBuf>,
    pub freed_bytes: u64,
    pub remaining: Vec<RemainingItem>,
}

impl CleanupReport {
    pub fn is_completely_clean(&self) -> bool {
        self.remaining.is_empty()
    }
}

/// Validates that `dir` is strictly an application-owned leaf directory ending in `DATA_DIR_NAME`.
/// Prevents accidental deletion of root, parent, or unrelated user directories.
pub fn validate_owned_dir(dir: &Path) -> Result<(), String> {
    if dir.as_os_str().is_empty() {
        return Err("Refusing to delete empty path".into());
    }
    for comp in dir.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(format!(
                "Refusing to delete path containing '..': {}",
                dir.display()
            ));
        }
    }
    let Some(parent) = dir.parent() else {
        return Err(format!("Refusing to delete root path: {}", dir.display()));
    };
    if parent.as_os_str().is_empty() {
        return Err(format!(
            "Refusing to delete relative/unparented path: {}",
            dir.display()
        ));
    }
    let Some(leaf) = dir.file_name().and_then(OsStr::to_str) else {
        return Err(format!(
            "Refusing to delete path without valid directory name: {}",
            dir.display()
        ));
    };
    if !leaf.eq_ignore_ascii_case(DATA_DIR_NAME) {
        return Err(format!(
            "Safety guard: directory '{}' does not end with '{}'",
            dir.display(),
            DATA_DIR_NAME
        ));
    }
    Ok(())
}

/// Scans all application-owned targets and computes their combined disk usage.
pub fn inspect_targets(targets: &CleanupTargets) -> CleanupSummary {
    let mut summary = CleanupSummary::default();

    if targets.data_dir.exists() {
        summary.data_dir_exists = true;
        summary.data_dir_bytes = dir_size_bytes(&targets.data_dir);
    }

    if !targets.temp_dir_is_same_as_data_dir() && targets.temp_dir.exists() {
        summary.temp_dir_exists = true;
        summary.temp_dir_bytes = dir_size_bytes(&targets.temp_dir);
    }

    if let Some(lnk) = targets.sendto_shortcut_path()
        && lnk.is_file()
    {
        summary.sendto_exists = true;
        summary.sendto_bytes = fs::symlink_metadata(&lnk).map_or(0, |m| m.len());
    }

    for tmp in targets.existing_updater_temps() {
        let size = fs::symlink_metadata(&tmp).map_or(0, |m| m.len());
        summary.updater_temp_bytes = summary.updater_temp_bytes.saturating_add(size);
        summary.updater_temp_files.push(tmp);
    }

    summary.total_bytes = summary
        .data_dir_bytes
        .saturating_add(summary.temp_dir_bytes)
        .saturating_add(summary.sendto_bytes)
        .saturating_add(summary.updater_temp_bytes);

    summary
}

/// Removes all application-owned directories, SendTo shortcut, and updater temporary files.
///
/// Uses short retries for Windows handle release delays (e.g., SQLite WAL/SHM files).
/// If a file inside a target directory is still locked (for example, `pdfium.dll` loaded
/// in the current process), all other removable entries are still deleted and the locked
/// path is reported in `CleanupReport::remaining`.
pub fn execute_cleanup(targets: &CleanupTargets) -> CleanupReport {
    let mut report = CleanupReport::default();

    // 1. %LOCALAPPDATA%\<DATA_DIR_NAME>
    remove_owned_dir(&targets.data_dir, &mut report);

    // 2. %TEMP%\<DATA_DIR_NAME> (skip if identical to data_dir)
    if !targets.temp_dir_is_same_as_data_dir() {
        remove_owned_dir(&targets.temp_dir, &mut report);
    }

    // 3. %APPDATA%\Microsoft\Windows\SendTo\<SENDTO_NAME>.lnk
    if let Some(ref sendto_dir) = targets.sendto_dir {
        let lnk = sendto::shortcut_path_in(sendto_dir);
        if lnk.exists() {
            let size = fs::symlink_metadata(&lnk).map_or(0, |m| m.len());
            match remove_with_retry(|| sendto::unregister_in(sendto_dir)) {
                Ok(true) => {
                    report.removed_paths.push(lnk);
                    report.freed_bytes = report.freed_bytes.saturating_add(size);
                }
                Ok(false) => {}
                Err(reason) => {
                    report.remaining.push(RemainingItem { path: lnk, reason });
                }
            }
        }
    }

    // 4. <exe>.old and <exe>.part next to current executable
    for tmp in targets.existing_updater_temps() {
        let size = fs::symlink_metadata(&tmp).map_or(0, |m| m.len());
        match remove_with_retry(|| fs::remove_file(&tmp).map_err(|e| e.to_string())) {
            Ok(()) => {
                report.removed_paths.push(tmp);
                report.freed_bytes = report.freed_bytes.saturating_add(size);
            }
            Err(reason) => {
                report.remaining.push(RemainingItem { path: tmp, reason });
            }
        }
    }

    report
}

fn remove_owned_dir(dir: &Path, report: &mut CleanupReport) {
    if !dir.exists() {
        return;
    }
    if let Err(reason) = validate_owned_dir(dir) {
        report.remaining.push(RemainingItem {
            path: dir.to_path_buf(),
            reason,
        });
        return;
    }

    let size_before = dir_size_bytes(dir);
    match remove_with_retry(|| fs::remove_dir_all(dir).map_err(|e| e.to_string())) {
        Ok(()) => {
            report.removed_paths.push(dir.to_path_buf());
            report.freed_bytes = report.freed_bytes.saturating_add(size_before);
        }
        Err(_) => {
            // Partial fallback: remove every entry we can (e.g., everything except a loaded DLL)
            remove_dir_contents_best_effort(dir, report);
            // Try removing the now-possibly-empty root dir once more
            if dir.exists() && fs::remove_dir(dir).is_ok() {
                report.removed_paths.push(dir.to_path_buf());
            }
        }
    }
}

fn remove_dir_contents_best_effort(dir: &Path, report: &mut CleanupReport) {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            report.remaining.push(RemainingItem {
                path: dir.to_path_buf(),
                reason: e.to_string(),
            });
            return;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() && !meta.file_type().is_symlink() {
            remove_dir_contents_best_effort(&path, report);
            if fs::remove_dir(&path).is_ok() {
                report.removed_paths.push(path);
            }
        } else {
            let size = meta.len();
            match remove_with_retry(|| fs::remove_file(&path).map_err(|e| e.to_string())) {
                Ok(()) => {
                    report.removed_paths.push(path);
                    report.freed_bytes = report.freed_bytes.saturating_add(size);
                }
                Err(reason) => {
                    report.remaining.push(RemainingItem { path, reason });
                }
            }
        }
    }
}

fn remove_with_retry<T, F>(mut op: F) -> Result<T, String>
where
    F: FnMut() -> Result<T, String>,
{
    let mut last_err = String::new();
    for attempt in 0..RETRY_ATTEMPTS {
        match op() {
            Ok(val) => return Ok(val),
            Err(e) => {
                last_err = e;
                if attempt + 1 < RETRY_ATTEMPTS {
                    thread::sleep(Duration::from_millis(RETRY_DELAY_MS));
                }
            }
        }
    }
    Err(last_err)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return meta.len();
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        total = total.saturating_add(dir_size_bytes(&entry.path()));
    }
    total
}

fn append_file_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut raw: OsString = path.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

fn paths_equivalent(a: &Path, b: &Path) -> bool {
    let a_str = a.to_string_lossy();
    let b_str = b.to_string_lossy();
    let a_clean = a_str
        .strip_prefix(r"\\?\")
        .unwrap_or(&a_str)
        .trim_end_matches(['\\', '/']);
    let b_clean = b_str
        .strip_prefix(r"\\?\")
        .unwrap_or(&b_str)
        .trim_end_matches(['\\', '/']);
    a_clean.eq_ignore_ascii_case(b_clean)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::index_db::DbService;

    #[test]
    fn safety_guard_rejects_unsafe_paths_and_accepts_owned_dir() {
        assert!(validate_owned_dir(Path::new("")).is_err());
        assert!(validate_owned_dir(Path::new(r"C:\")).is_err());
        assert!(validate_owned_dir(Path::new(DATA_DIR_NAME)).is_err());
        assert!(validate_owned_dir(Path::new(r"C:\Users\alice\AppData\Local")).is_err());
        assert!(
            validate_owned_dir(Path::new(&format!(
                r"C:\Users\alice\..\{DATA_DIR_NAME}"
            )))
            .is_err()
        );

        let valid = PathBuf::from(r"C:\Users\alice\AppData\Local").join(DATA_DIR_NAME);
        assert!(validate_owned_dir(&valid).is_ok());
    }

    #[test]
    fn inspect_and_execute_cleanup_removes_all_targets_cleanly() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("local").join(DATA_DIR_NAME);
        let temp_dir = root.path().join("temp").join(DATA_DIR_NAME);
        let sendto_dir = root.path().join("sendto");
        let exe_dir = root.path().join("bin");

        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(temp_dir.join("deadbeef")).unwrap();
        fs::create_dir_all(temp_dir.join("sample-workspace")).unwrap();
        fs::create_dir_all(&sendto_dir).unwrap();
        fs::create_dir_all(&exe_dir).unwrap();

        fs::write(data_dir.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
        fs::write(data_dir.join("settings.json.tmp"), b"tmp").unwrap();
        fs::write(data_dir.join("index.db"), vec![1u8; 4096]).unwrap();
        fs::write(data_dir.join("index.db-wal"), vec![2u8; 1024]).unwrap();
        fs::write(data_dir.join("index.db-shm"), vec![3u8; 512]).unwrap();
        fs::write(temp_dir.join("deadbeef").join("pdfium.dll"), vec![4u8; 2048]).unwrap();
        fs::write(temp_dir.join("deadbeef").join("pdfium.ready"), b"ok").unwrap();
        fs::write(temp_dir.join("sample-workspace").join("demo.txt"), b"hello").unwrap();

        let exe_path = exe_dir.join("app.exe");
        fs::write(&exe_path, b"exe").unwrap();
        let old_path = exe_dir.join("app.exe.old");
        let part_path = exe_dir.join("app.exe.part");
        fs::write(&old_path, b"old-bin").unwrap();
        fs::write(&part_path, b"part-bin").unwrap();

        let lnk = sendto::register_in(&sendto_dir).unwrap();
        assert!(lnk.is_file());

        let targets = CleanupTargets {
            data_dir: data_dir.clone(),
            temp_dir: temp_dir.clone(),
            sendto_dir: Some(sendto_dir.clone()),
            exe_path: Some(exe_path.clone()),
        };

        let summary = inspect_targets(&targets);
        assert!(summary.data_dir_exists);
        assert!(summary.temp_dir_exists);
        assert!(summary.sendto_exists);
        assert_eq!(summary.updater_temp_files.len(), 2);
        assert!(summary.total_bytes >= 4096 + 1024 + 512 + 2048);

        let report = execute_cleanup(&targets);
        assert!(
            report.is_completely_clean(),
            "expected zero remaining items, got: {:?}",
            report.remaining
        );
        assert!(!data_dir.exists());
        assert!(!temp_dir.exists());
        assert!(!lnk.exists());
        assert!(!old_path.exists());
        assert!(!part_path.exists());
        // The exe itself and the SendTo directory itself must NEVER be deleted
        assert!(exe_path.is_file());
        assert!(sendto_dir.is_dir());

        let after = inspect_targets(&targets);
        assert!(!after.data_dir_exists);
        assert!(!after.temp_dir_exists);
        assert!(!after.sendto_exists);
        assert!(after.updater_temp_files.is_empty());
        assert_eq!(after.total_bytes, 0);
    }

    #[test]
    fn db_service_shutdown_and_wait_releases_sqlite_wal_handles_for_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("local").join(DATA_DIR_NAME);
        let temp_dir = root.path().join("temp").join(DATA_DIR_NAME);
        fs::create_dir_all(&data_dir).unwrap();

        let db_path = data_dir.join("index.db");
        let svc = DbService::spawn(db_path.clone());
        // Trigger stats read so both writer & preview reader open SQLite connections
        let _ = svc.fetch_stats().recv_blocking();

        // Wait for all resident DB threads to terminate and drop their connections
        svc.shutdown_and_wait();

        let targets = CleanupTargets {
            data_dir: data_dir.clone(),
            temp_dir,
            sendto_dir: None,
            exe_path: None,
        };
        let report = execute_cleanup(&targets);
        assert!(
            report.is_completely_clean(),
            "DB files remained locked after shutdown_and_wait: {:?}",
            report.remaining
        );
        assert!(!data_dir.exists());
    }
}
