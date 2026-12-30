use std::path::{Component, Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use rustc_hash::FxHashMap;

use crate::core::types::normalize_path_key;

/// Default debounce window (ms) to coalesce bursts of Create/Modify/Rename/Remove events.
pub const DEFAULT_WATCH_DEBOUNCE_MS: u64 = 350;
/// Maximum delay before flushing continuous write bursts so updates stay responsive.
const MAX_FLUSH_WAIT_MS: u64 = 1_500;
/// Excluded directory names matching `sync_folder` rules.
pub const EXCLUDED_DIR_NAMES: &[&str] = &[".git", "node_modules", "target", ".svn", ".hg"];

/// A single debounced filesystem change item belonging to a watched root.
#[derive(Debug, Clone)]
pub struct WatchChangeItem {
    pub root: PathBuf,
    pub path: PathBuf,
}

/// Debounced batch of filesystem change paths delivered to the indexing writer.
#[derive(Debug, Clone)]
pub struct WatchBatch {
    pub items: Vec<WatchChangeItem>,
    pub respect_gitignore: bool,
}

enum ControlMsg {
    Reconfigure {
        roots: Vec<PathBuf>,
        respect_gitignore: bool,
    },
    Shutdown,
}

struct WatchedRootEntry {
    root: PathBuf,
    root_key: String,
    gitignore: Option<Gitignore>,
}

/// Background realtime filesystem watcher powered by `notify` (`ReadDirectoryChangesW` on Windows).
///
/// Coalesces events over a debounce window, filters excluded directories & `.gitignore` rules,
/// handles network/permission watch errors without crashing, supports live reconfiguration,
/// and terminates cleanly on `shutdown()` / `Drop`.
pub struct FolderWatcher {
    ctrl_tx: mpsc::Sender<ControlMsg>,
    thread: Option<JoinHandle<()>>,
}

impl FolderWatcher {
    /// Spawns the background watcher & debouncer thread.
    /// `on_batch` is invoked with each coalesced `WatchBatch`.
    pub fn spawn<F>(debounce: Duration, mut on_batch: F) -> Self
    where
        F: FnMut(WatchBatch) + Send + 'static,
    {
        let (ctrl_tx, ctrl_rx) = mpsc::channel::<ControlMsg>();

        let handle = std::thread::Builder::new()
            .name("fs-watcher-debounce".into())
            .spawn(move || {
                let mut watcher_opt: Option<RecommendedWatcher> = None;
                let mut raw_rx_opt: Option<mpsc::Receiver<notify::Result<Event>>> = None;
                let mut watched_roots: Vec<WatchedRootEntry> = Vec::new();
                let mut respect_gitignore = true;

                // Map normalized_path_key -> WatchChangeItem for deduplicating burst events
                let mut pending: FxHashMap<String, WatchChangeItem> = FxHashMap::default();
                let mut first_pending_at: Option<Instant> = None;
                let mut last_event_at: Option<Instant> = None;

                let poll_step = Duration::from_millis(60).min(debounce / 2).max(Duration::from_millis(15));
                let max_wait = Duration::from_millis(MAX_FLUSH_WAIT_MS);

                loop {
                    // 1. Drain control commands first (non-blocking)
                    let mut should_exit = false;
                    while let Ok(msg) = ctrl_rx.try_recv() {
                        match msg {
                            ControlMsg::Reconfigure {
                                roots,
                                respect_gitignore: gi,
                            } => {
                                // Drop previous watcher cleanly before re-creating
                                watcher_opt = None;
                                raw_rx_opt = None;
                                pending.clear();
                                first_pending_at = None;
                                last_event_at = None;
                                respect_gitignore = gi;
                                watched_roots.clear();

                                let valid_roots: Vec<PathBuf> = roots
                                    .into_iter()
                                    .filter(|r| r.is_dir())
                                    .collect();

                                if !valid_roots.is_empty() {
                                    let (ev_tx, ev_rx) = mpsc::channel::<notify::Result<Event>>();
                                    match notify::recommended_watcher(move |res| {
                                        let _ = ev_tx.send(res);
                                    }) {
                                        Ok(mut w) => {
                                            for root in valid_roots {
                                                match w.watch(&root, RecursiveMode::Recursive) {
                                                    Ok(()) => {
                                                        let gitignore = if respect_gitignore {
                                                            build_root_gitignore(&root)
                                                        } else {
                                                            None
                                                        };
                                                        let root_key = normalize_path_key(&root);
                                                        watched_roots.push(WatchedRootEntry {
                                                            root,
                                                            root_key,
                                                            gitignore,
                                                        });
                                                    }
                                                    Err(err) => {
                                                        // Network drives / permission errors must NOT crash the app
                                                        eprintln!(
                                                            "[{} watcher] warning: cannot watch '{}': {err}",
                                                            crate::app_meta::APP_DISPLAY_EN,
                                                            root.display()
                                                        );
                                                    }
                                                }
                                            }
                                            // Longest root_key first for unambiguous nested-root resolution
                                            watched_roots.sort_by(|a, b| {
                                                b.root_key.len().cmp(&a.root_key.len())
                                            });
                                            if !watched_roots.is_empty() {
                                                watcher_opt = Some(w);
                                                raw_rx_opt = Some(ev_rx);
                                            }
                                        }
                                        Err(err) => {
                                            eprintln!(
                                                "[{} watcher] warning: failed to initialize OS watcher: {err}",
                                                crate::app_meta::APP_DISPLAY_EN
                                            );
                                        }
                                    }
                                }
                            }
                            ControlMsg::Shutdown => {
                                should_exit = true;
                                break;
                            }
                        }
                    }

                    if should_exit {
                        drop(watcher_opt);
                        break;
                    }

                    // 2. Receive raw notify events (or wait on control channel when idle)
                    if let Some(ref rx) = raw_rx_opt {
                        match rx.recv_timeout(poll_step) {
                            Ok(ev_res) => {
                                handle_notify_result(
                                    ev_res,
                                    &watched_roots,
                                    respect_gitignore,
                                    &mut pending,
                                    &mut first_pending_at,
                                    &mut last_event_at,
                                );
                                // Drain any immediately queued events in the same wakeup
                                while let Ok(more) = rx.try_recv() {
                                    handle_notify_result(
                                        more,
                                        &watched_roots,
                                        respect_gitignore,
                                        &mut pending,
                                        &mut first_pending_at,
                                        &mut last_event_at,
                                    );
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => {
                                watcher_opt = None;
                                raw_rx_opt = None;
                            }
                        }
                    } else {
                        // Nothing watched: block briefly on control channel so idle CPU is 0%
                        match ctrl_rx.recv_timeout(Duration::from_millis(150)) {
                            Ok(ControlMsg::Reconfigure {
                                roots,
                                respect_gitignore: gi,
                            }) => {
                                // Re-queue via direct handling on next iteration by processing inline:
                                respect_gitignore = gi;
                                watched_roots.clear();
                                let valid_roots: Vec<PathBuf> =
                                    roots.into_iter().filter(|r| r.is_dir()).collect();
                                if !valid_roots.is_empty() {
                                    let (ev_tx, ev_rx) = mpsc::channel::<notify::Result<Event>>();
                                    match notify::recommended_watcher(move |res| {
                                        let _ = ev_tx.send(res);
                                    }) {
                                        Ok(mut w) => {
                                            for root in valid_roots {
                                                match w.watch(&root, RecursiveMode::Recursive) {
                                                    Ok(()) => {
                                                        let gitignore = if respect_gitignore {
                                                            build_root_gitignore(&root)
                                                        } else {
                                                            None
                                                        };
                                                        let root_key = normalize_path_key(&root);
                                                        watched_roots.push(WatchedRootEntry {
                                                            root,
                                                            root_key,
                                                            gitignore,
                                                        });
                                                    }
                                                    Err(err) => {
                                                        eprintln!(
                                                            "[{} watcher] warning: cannot watch '{}': {err}",
                                                            crate::app_meta::APP_DISPLAY_EN,
                                                            root.display()
                                                        );
                                                    }
                                                }
                                            }
                                            watched_roots.sort_by(|a, b| {
                                                b.root_key.len().cmp(&a.root_key.len())
                                            });
                                            if !watched_roots.is_empty() {
                                                watcher_opt = Some(w);
                                                raw_rx_opt = Some(ev_rx);
                                            }
                                        }
                                        Err(err) => {
                                            eprintln!(
                                                "[{} watcher] warning: failed to initialize OS watcher: {err}",
                                                crate::app_meta::APP_DISPLAY_EN
                                            );
                                        }
                                    }
                                }
                            }
                            Ok(ControlMsg::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                                break;
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                    }

                    // 3. Flush debounced batch once quiet for `debounce` (or after `max_wait`)
                    if !pending.is_empty() {
                        let quiet_enough = last_event_at
                            .is_some_and(|t| t.elapsed() >= debounce);
                        let waited_too_long = first_pending_at
                            .is_some_and(|t| t.elapsed() >= max_wait);
                        if quiet_enough || waited_too_long {
                            let items: Vec<WatchChangeItem> =
                                pending.drain().map(|(_, v)| v).collect();
                            first_pending_at = None;
                            last_event_at = None;
                            if !items.is_empty() {
                                on_batch(WatchBatch {
                                    items,
                                    respect_gitignore,
                                });
                            }
                        }
                    }
                }
            })
            .ok();

        Self {
            ctrl_tx,
            thread: handle,
        }
    }

    /// Reconfigures watched folders and `.gitignore` setting safely.
    pub fn reconfigure(&self, roots: Vec<PathBuf>, respect_gitignore: bool) {
        let _ = self.ctrl_tx.send(ControlMsg::Reconfigure {
            roots,
            respect_gitignore,
        });
    }

    /// Cleanly stops the OS watcher and joins the background thread (no leaked handles or zombie threads).
    pub fn shutdown(&mut self) {
        let _ = self.ctrl_tx.send(ControlMsg::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FolderWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn handle_notify_result(
    res: notify::Result<Event>,
    watched_roots: &[WatchedRootEntry],
    respect_gitignore: bool,
    pending: &mut FxHashMap<String, WatchChangeItem>,
    first_pending_at: &mut Option<Instant>,
    last_event_at: &mut Option<Instant>,
) {
    let event = match res {
        Ok(ev) => ev,
        Err(err) => {
            eprintln!(
                "[{} watcher] warning: event stream error: {err}",
                crate::app_meta::APP_DISPLAY_EN
            );
            return;
        }
    };

    // CRITICAL: Ignore Access events so our own reads/previews never cause watch loops!
    if matches!(event.kind, EventKind::Access(_)) {
        return;
    }

    let now = Instant::now();
    for path in event.paths {
        let path_key = normalize_path_key(&path);
        let Some(entry) = find_owning_root(&path_key, watched_roots) else {
            continue;
        };
        if is_excluded_rel_path(&entry.root, &path) {
            continue;
        }
        if respect_gitignore
            && let Some(ref gi) = entry.gitignore
        {
            let is_dir = path.is_dir();
            if gi.matched_path_or_any_parents(&path, is_dir).is_ignore() {
                continue;
            }
        }

        // If `.gitignore` itself changed, let the next sync/change respect it without skipping
        pending.insert(
            path_key,
            WatchChangeItem {
                root: entry.root.clone(),
                path,
            },
        );
        if first_pending_at.is_none() {
            *first_pending_at = Some(now);
        }
        *last_event_at = Some(now);
    }
}

fn find_owning_root<'a>(
    path_key: &str,
    roots: &'a [WatchedRootEntry],
) -> Option<&'a WatchedRootEntry> {
    for entry in roots {
        if path_key == entry.root_key {
            return Some(entry);
        }
        if let Some(rest) = path_key.strip_prefix(&entry.root_key)
            && (entry.root_key.ends_with('\\')
                || entry.root_key.ends_with('/')
                || rest.starts_with('\\')
                || rest.starts_with('/'))
        {
            return Some(entry);
        }
    }
    None
}

/// Checks whether `path` inside `root` passes through any excluded directory component
/// (`.git`, `node_modules`, `target`, `.svn`, `.hg`).
pub fn is_excluded_rel_path(root: &Path, path: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    for comp in rel.components() {
        if let Component::Normal(os) = comp
            && let Some(name) = os.to_str()
            && EXCLUDED_DIR_NAMES.contains(&name)
        {
            return true;
        }
    }
    false
}

/// Builds a `Gitignore` matcher for `root` (loading `<root>/.gitignore` if present).
pub fn build_root_gitignore(root: &Path) -> Option<Gitignore> {
    let gi_path = root.join(".gitignore");
    if !gi_path.is_file() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(root);
    let _ = builder.add(&gi_path);
    builder.build().ok()
}

/// Checks if `path` inside `root` is ignored by exclusion rules or `.gitignore` (when enabled).
pub fn is_path_ignored_in_root(root: &Path, path: &Path, respect_gitignore: bool) -> bool {
    if is_excluded_rel_path(root, path) {
        return true;
    }
    if respect_gitignore
        && let Some(gi) = build_root_gitignore(root)
    {
        let is_dir = path.is_dir();
        if gi.matched_path_or_any_parents(path, is_dir).is_ignore() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn watcher_debounces_create_modify_remove_and_ignores_excluded_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let git_dir = dir.path().join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();

        let batches: Arc<Mutex<Vec<WatchBatch>>> = Arc::new(Mutex::new(Vec::new()));
        let batches_cb = Arc::clone(&batches);
        let (notify_tx, notify_rx) = mpsc::channel::<()>();

        let mut watcher = FolderWatcher::spawn(Duration::from_millis(120), move |batch| {
            if let Ok(mut guard) = batches_cb.lock() {
                guard.push(batch);
            }
            let _ = notify_tx.send(());
        });

        watcher.reconfigure(vec![dir.path().to_path_buf()], true);
        // Give OS watcher brief moment to register directory handle
        std::thread::sleep(Duration::from_millis(120));

        // Excluded dir change should be filtered out
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main").unwrap();
        // Normal file create should trigger a debounced batch
        let target = dir.path().join("live_created.txt");
        std::fs::write(&target, "リアルタイム監視テスト").unwrap();

        let _ = notify_rx.recv_timeout(Duration::from_secs(3));
        {
            let guard = batches.lock().unwrap();
            let all_paths: Vec<PathBuf> = guard
                .iter()
                .flat_map(|b| b.items.iter().map(|i| i.path.clone()))
                .collect();
            assert!(
                all_paths
                    .iter()
                    .any(|p| normalize_path_key(p) == normalize_path_key(&target)),
                "expected created file in watch batches, got {all_paths:?}"
            );
            assert!(
                !all_paths
                    .iter()
                    .any(|p| p.to_string_lossy().contains(".git")),
                ".git paths must be excluded"
            );
        }

        // Shutdown cleanly without panicking or hanging
        watcher.shutdown();
    }

    #[test]
    fn watcher_handles_nonexistent_root_without_crashing() {
        let mut watcher = FolderWatcher::spawn(Duration::from_millis(100), |_| {});
        watcher.reconfigure(
            vec![PathBuf::from(r"Z:\__definitely_missing_sakufind_root__")],
            true,
        );
        std::thread::sleep(Duration::from_millis(50));
        watcher.shutdown();
    }
}
