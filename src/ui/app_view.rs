use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::{
    App, ClipboardItem, Context, CursorStyle, Entity, ExternalPaths, FocusHandle, Focusable,
    KeyBinding, MouseButton, ScrollStrategy, Subscription, UniformListScrollHandle, Window,
    actions, div, prelude::*, px, uniform_list,
};

use crate::app_meta::{APP_VERSION, COMPANY_NAME, IS_OFFLINE_BUILD, display_name};
use crate::core::index_db::{DbEvent, DbService, SearchBatch};
use crate::core::pdf_render::{clear_pdf_bytes_cache, render_pdf_page_bgra};
use crate::core::search::{SearchQuery, parse_query};
use crate::core::types::{
    DateFilter, FileKind, HitSource, IndexStats, SearchHit, SearchScope, SizeFilter, format_size,
    normalize_path_key,
};
use crate::i18n::Localizer;
use crate::sample_workspace::ensure_sample_workspace;
use crate::sendto;
use crate::settings::{AppSettings, FolderEntry, index_db_path, save_settings};
use crate::ui::command_palette::{
    CommandPaletteState, PaletteItem, PaletteLabels, PaletteSelectNext, PaletteSelectPrev,
    filter_items, keycap, render_command_palette,
};
use crate::ui::preview::{
    PdfPageImage, PdfPreviewMode, PreviewContent, PreviewState, bgra_to_render_image,
    load_preview_blocking, render_preview_pane,
};
use crate::ui::text_input::{TextInput, TextInputEvent};
use crate::ui::theme::{Theme, ThemeMode};
#[cfg(not(feature = "offline"))]
use crate::updater::{self, CheckOutcome, UpdateInfo, UpdateProgress};
use crate::win32;

pub const LEFT_PANE_WIDTH: f32 = 228.0;
pub const CENTER_PANE_MIN_WIDTH: f32 = 300.0;
const MAX_RESULTS: usize = 400;
const PDF_PREVIEW_MAX_DIM: u32 = 1000;
const SEARCH_DEBOUNCE_MS: u64 = 50;
const PREVIEW_DEBOUNCE_MS: u64 = 65;
const RESULT_ROW_HEIGHT_COMPACT: f32 = 54.0;
const RESULT_ROW_HEIGHT_WITH_SNIPPET: f32 = 78.0;

actions!(
    app_actions,
    [
        ToggleCommandPalette,
        FocusSearch,
        AddFolderAction,
        SelectPrevResult,
        SelectNextResult,
        OpenSelectedFile,
        RevealInExplorerAction,
        CopySelectedPath,
        JumpNextMatch,
        JumpPrevMatch,
        PdfPrevPage,
        PdfNextPage,
        DismissOverlay,
    ]
);

pub fn register_key_bindings(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-k", ToggleCommandPalette, Some("AppRoot")),
        KeyBinding::new("ctrl-l", FocusSearch, Some("AppRoot")),
        KeyBinding::new("ctrl-f", FocusSearch, Some("AppRoot")),
        KeyBinding::new("/", FocusSearch, Some("AppRoot && !AppTextInput")),
        KeyBinding::new("ctrl-o", AddFolderAction, Some("AppRoot")),
        KeyBinding::new("up", SelectPrevResult, Some("AppRoot")),
        KeyBinding::new("down", SelectNextResult, Some("AppRoot")),
        KeyBinding::new("enter", OpenSelectedFile, Some("AppRoot")),
        KeyBinding::new("ctrl-e", RevealInExplorerAction, Some("AppRoot")),
        KeyBinding::new("ctrl-shift-c", CopySelectedPath, Some("AppRoot")),
        KeyBinding::new("ctrl-c", CopySelectedPath, Some("ResultList")),
        KeyBinding::new("f3", JumpNextMatch, Some("AppRoot")),
        KeyBinding::new("shift-f3", JumpPrevMatch, Some("AppRoot")),
        KeyBinding::new("pageup", PdfPrevPage, Some("AppRoot")),
        KeyBinding::new("pagedown", PdfNextPage, Some("AppRoot")),
        KeyBinding::new("escape", DismissOverlay, Some("AppRoot")),
    ]);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaletteAction {
    AddFolder,
    TrySample,
    Rescan,
    FocusSearch,
    ToggleRegex,
    ToggleGitignore,
    ToggleTheme,
    ToggleLang,
    ToggleSendTo,
    OpenSettings,
    ClearCache,
    #[cfg(not(feature = "offline"))]
    CheckUpdate,
}

#[cfg(not(feature = "offline"))]
#[derive(Debug, Clone)]
enum UpdateUiState {
    Idle,
    Checking,
    UpToDate,
    Available(UpdateInfo),
    Downloading { downloaded: u64, total: Option<u64> },
    Verifying,
    Error(String),
}

#[derive(Debug, Clone)]
struct Toast {
    message: String,
    is_error: bool,
    seq: u64,
}

pub struct MainView {
    focus_handle: FocusHandle,
    list_focus_handle: FocusHandle,
    settings: AppSettings,
    theme: Theme,
    db_path: PathBuf,
    db_service: DbService,

    search_input: Entity<TextInput>,
    ext_input: Entity<TextInput>,
    palette: CommandPaletteState,
    _subscriptions: Vec<Subscription>,

    scope: SearchScope,
    kind_filter: FileKind,
    date_filter: DateFilter,
    size_filter: SizeFilter,
    use_regex: bool,
    query_error: Option<String>,
    last_parsed_query: SearchQuery,
    query_rev: u64,

    results: Vec<SearchHit>,
    selected_index: usize,
    results_scroll: UniformListScrollHandle,
    preview: PreviewState,

    is_searching: bool,
    is_indexing: bool,
    index_stats: IndexStats,
    search_gen: u64,
    search_cancel: Arc<AtomicBool>,
    index_gen: u64,
    index_cancel: Arc<AtomicBool>,
    preview_gen: u64,
    preview_cancel: Arc<AtomicBool>,
    preview_loaded_key: Option<(PathBuf, u64)>,
    pdf_render_gen: u64,
    pdf_render_cancel: Arc<AtomicBool>,

    settings_open: bool,
    is_dialog_open: bool,
    sendto_registered: bool,
    toast: Option<Toast>,
    toast_seq: u64,

    #[cfg(not(feature = "offline"))]
    update_busy: bool,
    #[cfg(not(feature = "offline"))]
    update_state: UpdateUiState,
    #[cfg(not(feature = "offline"))]
    update_available: Option<UpdateInfo>,
    #[cfg(not(feature = "offline"))]
    update_banner_dismissed: bool,
}

impl Focusable for MainView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MainView {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        mut settings: AppSettings,
        cli_paths: Vec<PathBuf>,
    ) -> Self {
        let theme = settings.theme.to_theme();
        let loc = Localizer::new(settings.language);
        let db_path = index_db_path();

        // Accept folder/file CLI arguments (including Explorer SendTo launches)
        for p in cli_paths {
            let folder = if p.is_dir() {
                p
            } else if let Some(parent) = p.parent() {
                parent.to_path_buf()
            } else {
                continue;
            };
            let key = normalize_path_key(&folder);
            if !settings
                .folders
                .iter()
                .any(|f| normalize_path_key(&f.path) == key)
            {
                settings.folders.push(FolderEntry {
                    path: folder,
                    enabled: true,
                });
            }
        }

        let search_input = cx.new(|cx| {
            TextInput::new(
                "main-search-input",
                loc.t("search.placeholder"),
                "",
                34.0,
                theme,
                cx,
            )
        });
        let ext_input = cx.new(|cx| {
            TextInput::new(
                "ext-filter-input",
                loc.t("left.ext_placeholder"),
                "",
                28.0,
                theme,
                cx,
            )
        });
        let palette = CommandPaletteState::new(loc.t("palette.placeholder"), theme, cx);

        let sub_search =
            cx.subscribe_in(&search_input, window, |this, _, event, window, cx| match event {
                TextInputEvent::Changed => this.trigger_search_debounced(cx),
                TextInputEvent::Submit => this.open_selected_file(cx),
                TextInputEvent::Escape => {
                    if !this.search_input.read(cx).text().is_empty() {
                        this.search_input
                            .update(cx, |inp, cx| inp.set_text_silent("", cx));
                        this.trigger_search(cx);
                    } else {
                        window.focus(&this.list_focus_handle, cx);
                    }
                }
            });

        let sub_ext = cx.subscribe_in(&ext_input, window, |this, _, event, _, cx| match event {
            TextInputEvent::Changed => this.trigger_search_debounced(cx),
            TextInputEvent::Submit => this.trigger_search(cx),
            TextInputEvent::Escape => {}
        });

        let sub_palette = cx.subscribe_in(
            &palette.input,
            window,
            |this, _, event, window, cx| match event {
                TextInputEvent::Changed => {
                    this.palette.selected_index = 0;
                    cx.notify();
                }
                TextInputEvent::Submit => {
                    let items = this.build_palette_items();
                    let filtered = filter_items(&items, this.palette.query(cx));
                    if let Some(&idx) = filtered.get(
                        this.palette
                            .selected_index
                            .min(filtered.len().saturating_sub(1)),
                    ) && let Some(item) = items.get(idx)
                        && item.enabled
                    {
                        let action = item.action;
                        this.execute_palette_action(action, window, cx);
                    }
                }
                TextInputEvent::Escape => {
                    this.close_palette(window, cx);
                }
            },
        );

        // Spawn resident DB workers asynchronously so UI startup is never blocked on SQLite I/O.
        let db_service = DbService::spawn(db_path.clone());
        let initial_query = parse_query(
            "",
            false,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .expect("empty query always parses");

        let mut view = Self {
            focus_handle: cx.focus_handle(),
            list_focus_handle: cx.focus_handle(),
            settings,
            theme,
            db_path,
            db_service,
            search_input,
            ext_input,
            palette,
            _subscriptions: vec![sub_search, sub_ext, sub_palette],
            scope: SearchScope::All,
            kind_filter: FileKind::All,
            date_filter: DateFilter::Any,
            size_filter: SizeFilter::Any,
            use_regex: false,
            query_error: None,
            last_parsed_query: initial_query,
            query_rev: 0,
            results: Vec::new(),
            selected_index: 0,
            results_scroll: UniformListScrollHandle::new(),
            preview: PreviewState::new(),
            is_searching: false,
            is_indexing: false,
            index_stats: IndexStats::default(),
            search_gen: 0,
            search_cancel: Arc::new(AtomicBool::new(false)),
            index_gen: 0,
            index_cancel: Arc::new(AtomicBool::new(false)),
            preview_gen: 0,
            preview_cancel: Arc::new(AtomicBool::new(false)),
            preview_loaded_key: None,
            pdf_render_gen: 0,
            pdf_render_cancel: Arc::new(AtomicBool::new(false)),
            settings_open: false,
            is_dialog_open: false,
            sendto_registered: sendto::is_registered(),
            toast: None,
            toast_seq: 0,
            #[cfg(not(feature = "offline"))]
            update_busy: false,
            #[cfg(not(feature = "offline"))]
            update_state: UpdateUiState::Idle,
            #[cfg(not(feature = "offline"))]
            update_available: None,
            #[cfg(not(feature = "offline"))]
            update_banner_dismissed: false,
        };

        let search_fh = view.search_input.read(cx).focus_handle(cx);
        window.focus(&search_fh, cx);

        // Fetch initial cache stats asynchronously once DB init/migration completes
        let stats_rx = view.db_service.fetch_stats();
        cx.spawn(async move |this, cx| {
            if let Ok(stats) = stats_rx.recv().await {
                let _ = this.update(cx, |view, cx| {
                    view.index_stats = stats;
                    cx.notify();
                });
            }
        })
        .detach();

        // Subscribe to asynchronous watcher & progressive batch sync events
        let events_rx = view.db_service.events_receiver();
        cx.spawn(async move |this, cx| {
            while let Ok(event) = events_rx.recv().await {
                let keep_going = this
                    .update(cx, |view, cx| match event {
                        DbEvent::IndexUpdated {
                            stats,
                            trigger_refresh,
                        } => {
                            view.index_stats = stats;
                            if trigger_refresh {
                                view.preview.clear_pdf_cache();
                                clear_pdf_bytes_cache();
                                view.preview_loaded_key = None;
                                view.trigger_search_debounced(cx);
                            } else {
                                cx.notify();
                            }
                        }
                    })
                    .is_ok();
                if !keep_going {
                    break;
                }
            }
        })
        .detach();

        // Start realtime OS folder watcher & initial background sync
        view.sync_watcher();

        if !view.settings.enabled_roots().is_empty() {
            view.trigger_index_sync(false, cx);
            view.trigger_search(cx);
        }

        #[cfg(not(feature = "offline"))]
        if updater::should_auto_check(
            view.settings.auto_check_updates,
            view.settings.last_update_check_epoch,
            updater::current_epoch_secs(),
        ) {
            view.start_update_check(false, cx);
        }

        view
    }

    pub fn loc(&self) -> Localizer {
        Localizer::new(self.settings.language)
    }

    pub fn shutdown_and_save(&mut self, width: f64, height: f64, maximized: bool) {
        self.search_cancel.store(true, Ordering::Relaxed);
        self.index_cancel.store(true, Ordering::Relaxed);
        self.preview_cancel.store(true, Ordering::Relaxed);
        self.pdf_render_cancel.store(true, Ordering::Relaxed);
        self.db_service.shutdown();
        self.settings.window_width = width;
        self.settings.window_height = height;
        self.settings.window_maximized = maximized;
        let _ = save_settings(&self.settings);
    }

    fn persist_settings(&self) {
        let _ = save_settings(&self.settings);
    }

    fn sync_watcher(&self) {
        self.db_service.configure_watcher(
            self.settings.enabled_roots(),
            self.settings.respect_gitignore,
        );
    }

    fn show_toast(&mut self, message: impl Into<String>, is_error: bool, cx: &mut Context<Self>) {
        self.toast_seq += 1;
        let seq = self.toast_seq;
        self.toast = Some(Toast {
            message: message.into(),
            is_error,
            seq,
        });
        cx.notify();

        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(3))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.toast.as_ref().is_some_and(|t| t.seq == seq) {
                    view.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn is_modal_blocking(&self) -> bool {
        self.is_dialog_open || self.palette.open || self.settings_open
    }

    fn add_folder_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_dialog_open {
            return;
        }
        self.is_dialog_open = true;
        cx.notify();

        let title = self.loc().t("onboarding.add_folder").to_string();
        let mut dialog = rfd::AsyncFileDialog::new().set_title(title);
        if let Some(hwnd) = win32::extract_hwnd(window) {
            dialog = dialog.set_parent(&hwnd);
        }

        cx.spawn(async move |this, cx| {
            let picked = dialog.pick_folder().await.map(|h| h.path().to_path_buf());
            let _ = this.update(cx, |view, cx| {
                view.is_dialog_open = false;
                if let Some(folder) = picked {
                    view.add_folders(vec![folder], cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_folders(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let mut added = 0usize;
        for p in paths {
            let folder = if p.is_dir() {
                p
            } else if let Some(parent) = p.parent() {
                parent.to_path_buf()
            } else {
                continue;
            };
            let key = normalize_path_key(&folder);
            if let Some(existing) = self
                .settings
                .folders
                .iter_mut()
                .find(|f| normalize_path_key(&f.path) == key)
            {
                existing.enabled = true;
            } else {
                self.settings.folders.push(FolderEntry {
                    path: folder,
                    enabled: true,
                });
                added += 1;
            }
        }
        self.persist_settings();
        self.sync_watcher();
        if added > 0 {
            let msg = self.loc().t("toast.folder_added");
            self.show_toast(msg, false, cx);
        }
        self.trigger_index_sync(false, cx);
        self.trigger_search(cx);
    }

    fn toggle_folder(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Some(entry) = self.settings.folders.get_mut(idx) {
            entry.enabled = !entry.enabled;
            let now_enabled = entry.enabled;
            self.persist_settings();
            self.sync_watcher();
            if now_enabled {
                self.trigger_index_sync(false, cx);
            }
            self.trigger_search(cx);
        }
    }

    fn remove_folder(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx >= self.settings.folders.len() {
            return;
        }
        let removed = self.settings.folders.remove(idx);
        self.persist_settings();
        self.sync_watcher();
        let rx = self.db_service.remove_root(removed.path);
        cx.spawn(async move |this, cx| {
            if let Ok(stats) = rx.recv().await {
                let _ = this.update(cx, |view, cx| {
                    view.index_stats = stats;
                    cx.notify();
                });
            }
        })
        .detach();
        let msg = self.loc().t("toast.folder_removed");
        self.show_toast(msg, false, cx);
        self.trigger_search(cx);
    }

    fn load_sample_workspace(&mut self, cx: &mut Context<Self>) {
        match ensure_sample_workspace() {
            Ok(sample_dir) => {
                let key = normalize_path_key(&sample_dir);
                if let Some(existing) = self
                    .settings
                    .folders
                    .iter_mut()
                    .find(|f| normalize_path_key(&f.path) == key)
                {
                    existing.enabled = true;
                } else {
                    self.settings.folders.push(FolderEntry {
                        path: sample_dir,
                        enabled: true,
                    });
                }
                self.persist_settings();
                self.sync_watcher();
                let msg = self.loc().t("onboarding.sample_loaded");
                self.show_toast(msg, false, cx);
                self.trigger_index_sync(false, cx);
                self.trigger_search(cx);
            }
            Err(e) => {
                let prefix = self.loc().t("onboarding.sample_failed");
                self.show_toast(format!("{prefix}: {e}"), true, cx);
            }
        }
    }

    fn trigger_index_sync(&mut self, notify_start: bool, cx: &mut Context<Self>) {
        let roots = self.settings.enabled_roots();
        if roots.is_empty() {
            return;
        }
        self.index_cancel.store(true, Ordering::Relaxed);
        self.index_gen += 1;
        let generation = self.index_gen;
        let cancel = Arc::new(AtomicBool::new(false));
        self.index_cancel = Arc::clone(&cancel);
        self.is_indexing = true;
        self.preview.clear_pdf_cache();
        clear_pdf_bytes_cache();
        if notify_start {
            let msg = self.loc().t("toast.rescan_started");
            self.show_toast(msg, false, cx);
        }
        cx.notify();

        let respect_gitignore = self.settings.respect_gitignore;
        let rx = self
            .db_service
            .start_sync_folders(roots, respect_gitignore, cancel);

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update(cx, |view, cx| {
                    if view.index_gen != generation {
                        return;
                    }
                    view.is_indexing = false;
                    match res {
                        Ok((stats, scanned, extracted)) => {
                            view.index_stats = stats;
                            if notify_start || extracted > 0 {
                                let label = view.loc().t("toast.rescan_done");
                                view.show_toast(
                                    format!("{label} ({scanned} files / +{extracted})"),
                                    false,
                                    cx,
                                );
                            }
                            if extracted > 0 || notify_start {
                                view.preview_loaded_key = None;
                                view.trigger_search(cx);
                            }
                        }
                        Err(e) => {
                            view.show_toast(e, true, cx);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn clear_cache(&mut self, cx: &mut Context<Self>) {
        self.index_cancel.store(true, Ordering::Relaxed);
        self.preview.clear_pdf_cache();
        clear_pdf_bytes_cache();
        self.preview_loaded_key = None;
        let rx = self.db_service.clear_all();

        cx.spawn(async move |this, cx| {
            if let Ok(res) = rx.recv().await {
                let _ = this.update(cx, |view, cx| {
                    match res {
                        Ok(stats) => {
                            view.index_stats = stats;
                            let msg = view.loc().t("toast.cache_cleared");
                            view.show_toast(msg, false, cx);
                            view.trigger_search(cx);
                        }
                        Err(e) => view.show_toast(e, true, cx),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn trigger_search(&mut self, cx: &mut Context<Self>) {
        self.schedule_search(0, cx);
    }

    fn trigger_search_debounced(&mut self, cx: &mut Context<Self>) {
        self.schedule_search(SEARCH_DEBOUNCE_MS, cx);
    }

    fn schedule_search(&mut self, debounce_ms: u64, cx: &mut Context<Self>) {
        self.search_cancel.store(true, Ordering::Relaxed);
        self.search_gen += 1;
        let generation = self.search_gen;

        let roots = self.settings.enabled_roots();
        if roots.is_empty() {
            self.results.clear();
            self.selected_index = 0;
            self.is_searching = false;
            self.query_error = None;
            self.preview_cancel.store(true, Ordering::Relaxed);
            self.preview_loaded_key = None;
            self.preview.path = None;
            self.preview.content = PreviewContent::Empty;
            cx.notify();
            return;
        }

        if debounce_ms == 0 {
            self.execute_search(generation, cx);
            return;
        }

        self.is_searching = true;
        cx.notify();

        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(debounce_ms))
                .await;
            let _ = this.update(cx, |view, cx| {
                if view.search_gen == generation {
                    view.execute_search(generation, cx);
                }
            });
        })
        .detach();
    }

    fn execute_search(&mut self, generation: u64, cx: &mut Context<Self>) {
        let roots = self.settings.enabled_roots();
        if roots.is_empty() {
            self.is_searching = false;
            cx.notify();
            return;
        }

        let raw = self.search_input.read(cx).text().to_string();
        let extra_ext = self.ext_input.read(cx).text().to_string();
        let parsed = match parse_query(
            &raw,
            self.use_regex,
            self.scope,
            self.kind_filter,
            self.date_filter,
            self.size_filter,
            &extra_ext,
        ) {
            Ok(q) => {
                self.query_error = None;
                q
            }
            Err(e) => {
                self.query_error = Some(e);
                self.is_searching = false;
                cx.notify();
                return;
            }
        };
        self.last_parsed_query = parsed.clone();
        self.query_rev += 1;

        let cancel = Arc::new(AtomicBool::new(false));
        self.search_cancel = Arc::clone(&cancel);
        self.is_searching = true;
        cx.notify();

        let rx = self
            .db_service
            .start_hybrid_search(roots, parsed, cancel, MAX_RESULTS);

        cx.spawn(async move |this, cx| {
            while let Ok(batch) = rx.recv().await {
                let keep_going = this
                    .update(cx, |view, cx| {
                        if view.search_gen != generation {
                            return false;
                        }
                        let (hits, is_final) = match batch {
                            SearchBatch::Filename(h) => (h, false),
                            SearchBatch::Final(h) => (h, true),
                        };
                        view.apply_search_results(hits, is_final, cx);
                        !is_final
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply_search_results(
        &mut self,
        hits: Vec<SearchHit>,
        is_final: bool,
        cx: &mut Context<Self>,
    ) {
        let prev_path = self.selected_hit().map(|h| h.path.clone());
        self.results = hits;
        if is_final {
            self.is_searching = false;
        }
        if self.results.is_empty() {
            self.selected_index = 0;
            self.preview_cancel.store(true, Ordering::Relaxed);
            self.preview_loaded_key = None;
            self.preview.path = None;
            self.preview.content = PreviewContent::Empty;
        } else {
            self.selected_index = prev_path
                .and_then(|pp| self.results.iter().position(|h| h.path == pp))
                .unwrap_or(0);
            // Debounce preview on streaming Filename batch; deduplication via preview_loaded_key
            // prevents redundant preview reloads when Final batch keeps the same top selection.
            let debounce = if is_final { 0 } else { PREVIEW_DEBOUNCE_MS };
            self.trigger_preview_load(debounce, cx);
        }
        cx.notify();
    }

    fn selected_hit(&self) -> Option<&SearchHit> {
        self.results.get(self.selected_index)
    }

    fn select_index(&mut self, idx: usize, debounce_preview_ms: u64, cx: &mut Context<Self>) {
        if self.results.is_empty() {
            return;
        }
        let clamped = idx.min(self.results.len() - 1);
        self.selected_index = clamped;
        self.results_scroll
            .scroll_to_item(clamped, ScrollStrategy::Nearest);
        self.trigger_preview_load(debounce_preview_ms, cx);
        cx.notify();
    }

    fn move_result_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.results.is_empty() || self.palette.open || self.settings_open {
            return;
        }
        let cur = self.selected_index.min(self.results.len() - 1) as isize;
        let next = (cur + delta).rem_euclid(self.results.len() as isize) as usize;
        self.select_index(next, PREVIEW_DEBOUNCE_MS, cx);
    }

    fn trigger_preview_load(&mut self, debounce_ms: u64, cx: &mut Context<Self>) {
        let Some(hit) = self.selected_hit().cloned() else {
            self.preview_cancel.store(true, Ordering::Relaxed);
            self.pdf_render_cancel.store(true, Ordering::Relaxed);
            self.preview_loaded_key = None;
            self.preview.path = None;
            self.preview.content = PreviewContent::Empty;
            self.preview.pdf_page_image = None;
            self.preview.pdf_page_count = 0;
            self.preview.pdf_page_loading = false;
            self.preview.pdf_page_error = None;
            return;
        };

        let load_key = (hit.path.clone(), self.query_rev);
        if self.preview_loaded_key.as_ref() == Some(&load_key) {
            return;
        }

        self.preview_cancel.store(true, Ordering::Relaxed);
        self.preview_gen += 1;
        let generation = self.preview_gen;
        let cancel = Arc::new(AtomicBool::new(false));
        self.preview_cancel = Arc::clone(&cancel);
        self.preview_loaded_key = Some(load_key);

        let same_path = self.preview.path.as_ref() == Some(&hit.path);
        let is_pdf = hit.kind == FileKind::Pdf;
        self.preview.path = Some(hit.path.clone());
        self.preview.active_match = 0;

        if !same_path {
            self.pdf_render_cancel.store(true, Ordering::Relaxed);
            self.preview.content = PreviewContent::Loading;
            self.preview
                .scroll_handle
                .scroll_to_item_strict(0, ScrollStrategy::Top);
            self.preview.pdf_mode_user_override = false;
            self.preview.pdf_page_index = 0;
            self.preview.pdf_page_count = 0;
            self.preview.pdf_page_image = None;
            self.preview.pdf_page_loading = false;
            self.preview.pdf_page_error = None;
            if is_pdf && (!self.last_parsed_query.has_text_criteria() || hit.is_scanned_pdf) {
                self.preview.pdf_mode = PdfPreviewMode::PageImage;
                self.trigger_pdf_page_render(&hit.path, 0, cx);
            }
        }

        let db_service = self.db_service.clone();
        let query = self.last_parsed_query.clone();
        let hit_path = hit.path.clone();
        let hit_kind = hit.kind;
        let cloud_skip_msg = self.loc().t("preview.cloud_only_skip").to_string();

        cx.spawn(async move |this, cx| {
            if debounce_ms > 0 {
                cx.background_executor()
                    .timer(Duration::from_millis(debounce_ms))
                    .await;
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
            }

            let path_for_bg = hit_path.clone();
            let cancel_for_bg = Arc::clone(&cancel);
            let content_opt = cx
                .background_executor()
                .spawn(async move {
                    load_preview_blocking(
                        &path_for_bg,
                        hit_kind,
                        &db_service,
                        &query,
                        &cloud_skip_msg,
                        &cancel_for_bg,
                    )
                })
                .await;

            let Some(content) = content_opt else {
                return;
            };

            let _ = this.update(cx, |view, cx| {
                if view.preview_gen != generation {
                    return;
                }
                view.preview.content = content;
                view.preview.active_match = 0;
                if is_pdf {
                    let has_text_hits = view.preview.match_count() > 0;
                    let is_scanned = view.preview.is_scanned_pdf();
                    if !view.preview.pdf_mode_user_override {
                        if is_scanned || !has_text_hits {
                            view.preview.pdf_mode = PdfPreviewMode::PageImage;
                            if view.preview.pdf_page_image.is_none()
                                && !view.preview.pdf_page_loading
                            {
                                let page = view.preview.pdf_page_index;
                                view.trigger_pdf_page_render(&hit_path, page, cx);
                            }
                        } else {
                            view.preview.pdf_mode = PdfPreviewMode::Text;
                            view.preview.pdf_page_index = view.preview.first_match_pdf_page();
                        }
                    } else if view.preview.pdf_mode == PdfPreviewMode::PageImage
                        && view.preview.pdf_page_image.is_none()
                        && !view.preview.pdf_page_loading
                    {
                        let page = view.preview.pdf_page_index;
                        view.trigger_pdf_page_render(&hit_path, page, cx);
                    }
                }
                if view.preview.match_count() > 0 {
                    view.preview.scroll_to_active_match();
                } else {
                    view.preview
                        .scroll_handle
                        .scroll_to_item_strict(0, ScrollStrategy::Top);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_pdf_preview_mode(&mut self, mode: PdfPreviewMode, cx: &mut Context<Self>) {
        self.preview.pdf_mode_user_override = true;
        if self.preview.pdf_mode == mode {
            return;
        }
        self.preview.pdf_mode = mode;
        if mode == PdfPreviewMode::PageImage
            && let Some(path) = self.preview.path.clone()
        {
            let page = self.preview.pdf_page_index;
            if self.preview.pdf_page_image.is_none() && !self.preview.pdf_page_loading {
                self.trigger_pdf_page_render(&path, page, cx);
            }
        }
        cx.notify();
    }

    fn step_pdf_page(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(hit) = self.selected_hit() else {
            return;
        };
        if hit.kind != FileKind::Pdf || self.preview.pdf_mode != PdfPreviewMode::PageImage {
            return;
        }
        let count = self.preview.pdf_page_count;
        if count <= 1 {
            return;
        }
        let next = (self.preview.pdf_page_index as isize + delta)
            .clamp(0, (count - 1) as isize) as usize;
        if next == self.preview.pdf_page_index {
            return;
        }
        let path = hit.path.clone();
        self.preview.pdf_page_index = next;
        self.trigger_pdf_page_render(&path, next, cx);
        cx.notify();
    }

    fn trigger_pdf_page_render(
        &mut self,
        path: &Path,
        page_index: usize,
        cx: &mut Context<Self>,
    ) {
        self.pdf_render_cancel.store(true, Ordering::Relaxed);
        self.pdf_render_gen += 1;
        let generation = self.pdf_render_gen;

        if let Some(cached) = self.preview.cache_get(path, page_index) {
            self.preview.pdf_page_count = cached.page_count;
            self.preview.pdf_page_index = page_index.min(cached.page_count.saturating_sub(1));
            self.preview.pdf_page_image = Some(cached);
            self.preview.pdf_page_loading = false;
            self.preview.pdf_page_error = None;
            cx.notify();
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        self.pdf_render_cancel = Arc::clone(&cancel);
        self.preview.pdf_page_loading = true;
        self.preview.pdf_page_error = None;
        cx.notify();

        let path_owned = path.to_path_buf();
        let (tx, rx) = async_channel::bounded(1);
        let _ = std::thread::Builder::new()
            .name("pdf-render".into())
            .spawn(move || {
                let res = render_pdf_page_bgra(&path_owned, page_index, PDF_PREVIEW_MAX_DIM, &cancel);
                let _ = tx.send_blocking((path_owned, res));
            });

        cx.spawn(async move |this, cx| {
            if let Ok((rendered_path, res)) = rx.recv().await {
                let _ = this.update(cx, |view, cx| {
                    if view.pdf_render_gen != generation {
                        return;
                    }
                    view.preview.pdf_page_loading = false;
                    match res {
                        Ok(Some(page)) => {
                            let img = PdfPageImage {
                                render_image: bgra_to_render_image(
                                    page.bgra,
                                    page.width,
                                    page.height,
                                ),
                                width: page.width,
                                height: page.height,
                                page_count: page.page_count,
                            };
                            view.preview.pdf_page_count = page.page_count;
                            view.preview.pdf_page_index = page.page_index;
                            view.preview
                                .cache_put(rendered_path, page.page_index, img.clone());
                            view.preview.pdf_page_image = Some(img);
                            view.preview.pdf_page_error = None;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            view.preview.pdf_page_error = Some(e);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn open_selected_file(&mut self, cx: &mut Context<Self>) {
        let Some(hit) = self.selected_hit().cloned() else {
            return;
        };
        if let Err(e) = win32::open_with_default_app(&hit.path) {
            let prefix = self.loc().t("toast.open_failed");
            self.show_toast(format!("{prefix}: {e}"), true, cx);
        }
    }

    fn reveal_selected_in_explorer(&mut self, cx: &mut Context<Self>) {
        let Some(hit) = self.selected_hit().cloned() else {
            return;
        };
        if let Err(e) = win32::reveal_in_explorer(&hit.path) {
            self.show_toast(e, true, cx);
        }
    }

    fn copy_selected_path(&mut self, cx: &mut Context<Self>) {
        let Some(hit) = self.selected_hit().cloned() else {
            return;
        };
        let s = hit.path.to_string_lossy().to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(s));
        let msg = self.loc().t("toast.path_copied");
        self.show_toast(msg, false, cx);
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        self.settings.theme = self.settings.theme.toggle();
        self.theme = self.settings.theme.to_theme();
        let t = self.theme;
        self.search_input.update(cx, |inp, cx| inp.set_theme(t, cx));
        self.ext_input.update(cx, |inp, cx| inp.set_theme(t, cx));
        self.palette.set_theme(t, cx);
        self.persist_settings();
        cx.notify();
    }

    fn toggle_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.language = self.settings.language.toggle();
        let loc = self.loc();
        window.set_window_title(loc.t("window.title"));
        self.search_input
            .update(cx, |inp, cx| inp.set_placeholder(loc.t("search.placeholder"), cx));
        self.ext_input.update(cx, |inp, cx| {
            inp.set_placeholder(loc.t("left.ext_placeholder"), cx)
        });
        self.palette
            .set_placeholder(loc.t("palette.placeholder"), cx);
        self.persist_settings();
        cx.notify();
    }

    fn toggle_sendto(&mut self, cx: &mut Context<Self>) {
        let loc = self.loc();
        if sendto::is_registered() {
            match sendto::unregister() {
                Ok(_) => {
                    self.sendto_registered = false;
                    self.show_toast(loc.t("sendto.toast_unregistered"), false, cx);
                }
                Err(e) => {
                    self.show_toast(format!("{}: {e}", loc.t("sendto.toast_failed")), true, cx);
                }
            }
        } else {
            match sendto::register() {
                Ok(_) => {
                    self.sendto_registered = true;
                    self.show_toast(loc.t("sendto.toast_registered"), false, cx);
                }
                Err(e) => {
                    self.show_toast(format!("{}: {e}", loc.t("sendto.toast_failed")), true, cx);
                }
            }
        }
        cx.notify();
    }

    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_dialog_open {
            return;
        }
        self.settings_open = false;
        self.palette.open(window, cx);
        cx.notify();
    }

    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let fh = self.search_input.read(cx).focus_handle(cx);
        self.palette.close(&fh, window, cx);
        cx.notify();
    }

    fn build_palette_items(&self) -> Vec<PaletteItem<PaletteAction>> {
        let loc = self.loc();
        let has_roots = !self.settings.enabled_roots().is_empty();
        let sendto_sub = if self.sendto_registered {
            loc.t("sendto.status_registered")
        } else {
            loc.t("sendto.status_not_registered")
        };

        vec![
            PaletteItem {
                action: PaletteAction::AddFolder,
                title: loc.t("palette.cmd.add_folder").into(),
                subtitle: None,
                shortcut: Some("Ctrl+O"),
                keywords: "add folder open directory フォルダ 追加 開く".into(),
                enabled: true,
            },
            PaletteItem {
                action: PaletteAction::TrySample,
                title: loc.t("palette.cmd.try_sample").into(),
                subtitle: Some(loc.t("onboarding.try_sample_tooltip").into()),
                shortcut: None,
                keywords: "sample demo try pdf docx xlsx サンプル 試す 体験".into(),
                enabled: true,
            },
            PaletteItem {
                action: PaletteAction::FocusSearch,
                title: loc.t("palette.cmd.focus_search").into(),
                subtitle: None,
                shortcut: Some("Ctrl+L"),
                keywords: "search find focus 検索 フォーカス".into(),
                enabled: true,
            },
            PaletteItem {
                action: PaletteAction::Rescan,
                title: loc.t("palette.cmd.rescan").into(),
                subtitle: None,
                shortcut: None,
                keywords: "rescan index fts5 sync cache 再スキャン インデックス 更新".into(),
                enabled: has_roots && !self.is_indexing,
            },
            PaletteItem {
                action: PaletteAction::ToggleRegex,
                title: loc.t("palette.cmd.toggle_regex").into(),
                subtitle: Some(if self.use_regex { "ON" } else { "OFF" }.into()),
                shortcut: None,
                keywords: "regex pattern 正規表現".into(),
                enabled: true,
            },
            PaletteItem {
                action: PaletteAction::ToggleGitignore,
                title: loc.t("palette.cmd.toggle_gitignore").into(),
                subtitle: Some(if self.settings.respect_gitignore { "ON" } else { "OFF" }.into()),
                shortcut: None,
                keywords: "gitignore ignore filter 無視".into(),
                enabled: true,
            },
            PaletteItem {
                action: PaletteAction::ToggleTheme,
                title: loc.t("palette.cmd.toggle_theme").into(),
                subtitle: Some(
                    match self.settings.theme {
                        ThemeMode::Dark => loc.t("settings.theme_dark"),
                        ThemeMode::Light => loc.t("settings.theme_light"),
                    }
                    .into(),
                ),
                shortcut: None,
                keywords: "theme dark light appearance テーマ ダーク ライト".into(),
                enabled: true,
            },
            PaletteItem {
                action: PaletteAction::ToggleLang,
                title: loc.t("palette.cmd.toggle_lang").into(),
                subtitle: Some(self.settings.language.code().into()),
                shortcut: None,
                keywords: "language japanese english i18n 言語 日本語 英語".into(),
                enabled: true,
            },
            PaletteItem {
                action: PaletteAction::ToggleSendTo,
                title: loc.t("palette.cmd.toggle_sendto").into(),
                subtitle: Some(sendto_sub.into()),
                shortcut: None,
                keywords: "sendto explorer shell shortcut 送る 登録".into(),
                enabled: true,
            },
            PaletteItem {
                action: PaletteAction::OpenSettings,
                title: loc.t("palette.cmd.open_settings").into(),
                subtitle: None,
                shortcut: None,
                keywords: "settings preferences config 設定".into(),
                enabled: true,
            },
            PaletteItem {
                action: PaletteAction::ClearCache,
                title: loc.t("palette.cmd.clear_cache").into(),
                subtitle: None,
                shortcut: None,
                keywords: "clear cache reset sqlite キャッシュ 削除 クリア".into(),
                enabled: true,
            },
            #[cfg(not(feature = "offline"))]
            PaletteItem {
                action: PaletteAction::CheckUpdate,
                title: loc.t("palette.cmd.check_update").into(),
                subtitle: None,
                shortcut: None,
                keywords: "update check release version アップデート 更新 確認".into(),
                enabled: !self.update_busy,
            },
        ]
    }

    #[cfg(not(feature = "offline"))]
    fn start_update_check(&mut self, manual: bool, cx: &mut Context<Self>) {
        if self.update_busy {
            return;
        }
        self.update_busy = true;
        if manual {
            self.update_state = UpdateUiState::Checking;
            cx.notify();
        }

        let (tx, rx) = async_channel::bounded::<Result<CheckOutcome, String>>(1);
        let spawn_res = std::thread::Builder::new()
            .name("updater-check".into())
            .spawn(move || {
                let _ = tx.send_blocking(updater::check_latest_release());
            });
        if let Err(err) = spawn_res {
            self.update_busy = false;
            if manual {
                self.update_state = UpdateUiState::Error(format!("Failed to start check: {err}"));
                cx.notify();
            }
            return;
        }

        cx.spawn(async move |this, cx| {
            let result = rx
                .recv()
                .await
                .unwrap_or_else(|_| Err("Update check interrupted".into()));
            let _ = this.update(cx, |view, cx| {
                view.update_busy = false;
                match result {
                    Ok(CheckOutcome::UpdateAvailable(info)) => {
                        view.settings.last_update_check_epoch = updater::current_epoch_secs();
                        view.persist_settings();
                        view.update_available = Some(info.clone());
                        view.update_banner_dismissed = false;
                        view.update_state = UpdateUiState::Available(info);
                        cx.notify();
                    }
                    Ok(CheckOutcome::UpToDate) => {
                        view.settings.last_update_check_epoch = updater::current_epoch_secs();
                        view.persist_settings();
                        view.update_available = None;
                        if manual || view.settings_open {
                            view.update_state = UpdateUiState::UpToDate;
                            cx.notify();
                        }
                    }
                    Err(err) => {
                        if manual || view.settings_open {
                            view.update_state = UpdateUiState::Error(err);
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    #[cfg(not(feature = "offline"))]
    fn start_self_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.update_busy {
            return;
        }
        let Some(info) = self.update_available.clone() else {
            return;
        };
        if !info.can_self_update() {
            let _ = updater::open_fallback_url();
            return;
        }

        self.update_busy = true;
        self.update_state = UpdateUiState::Downloading {
            downloaded: 0,
            total: info.asset_size,
        };
        cx.notify();

        let (tx, rx) = async_channel::unbounded::<UpdateProgress>();
        let spawn_res = std::thread::Builder::new()
            .name("updater-dl".into())
            .spawn(move || {
                let tx_prog = tx.clone();
                match updater::download_and_verify_update(&info, |p| {
                    let _ = tx_prog.send_blocking(p);
                }) {
                    Ok(verified) => {
                        let _ = tx.send_blocking(UpdateProgress::Ready(verified));
                    }
                    Err(err) => {
                        let _ = tx.send_blocking(UpdateProgress::Failed(err));
                    }
                }
            });
        if let Err(err) = spawn_res {
            self.update_busy = false;
            self.update_state = UpdateUiState::Error(format!("Failed to start download: {err}"));
            cx.notify();
            return;
        }

        cx.spawn_in(window, async move |this, cx| {
            while let Ok(progress) = rx.recv().await {
                match progress {
                    UpdateProgress::Downloading { downloaded, total } => {
                        let _ = this.update(cx, |view, cx| {
                            view.update_state = UpdateUiState::Downloading { downloaded, total };
                            cx.notify();
                        });
                    }
                    UpdateProgress::Verifying => {
                        let _ = this.update(cx, |view, cx| {
                            view.update_state = UpdateUiState::Verifying;
                            cx.notify();
                        });
                    }
                    UpdateProgress::Failed(err) => {
                        let _ = this.update(cx, |view, cx| {
                            view.update_busy = false;
                            view.update_state = UpdateUiState::Error(err);
                            cx.notify();
                        });
                        break;
                    }
                    UpdateProgress::Ready(verified) => {
                        let _ = this.update_in(cx, |view, window, cx| {
                            view.update_busy = false;
                            if let Err(err) = updater::swap_executable(
                                &verified.exe_path,
                                &verified.part_path,
                                &verified.old_path,
                            ) {
                                view.update_state = UpdateUiState::Error(err);
                                cx.notify();
                                return;
                            }
                            if let Err(err) =
                                updater::launch_updated_executable(&verified.exe_path)
                            {
                                view.update_state = UpdateUiState::Error(err);
                                cx.notify();
                                return;
                            }
                            view.persist_settings();
                            window.remove_window();
                        });
                        break;
                    }
                }
            }
        })
        .detach();
    }

    fn execute_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_palette(window, cx);
        match action {
            PaletteAction::AddFolder => self.add_folder_dialog(window, cx),
            PaletteAction::TrySample => self.load_sample_workspace(cx),
            PaletteAction::Rescan => self.trigger_index_sync(true, cx),
            PaletteAction::FocusSearch => {
                let fh = self.search_input.read(cx).focus_handle(cx);
                self.search_input.update(cx, |inp, cx| inp.select_all_text(cx));
                window.focus(&fh, cx);
            }
            PaletteAction::ToggleRegex => {
                self.use_regex = !self.use_regex;
                self.trigger_search(cx);
            }
            PaletteAction::ToggleGitignore => {
                self.settings.respect_gitignore = !self.settings.respect_gitignore;
                self.persist_settings();
                self.sync_watcher();
                self.trigger_index_sync(false, cx);
                self.trigger_search(cx);
            }
            PaletteAction::ToggleTheme => self.toggle_theme(cx),
            PaletteAction::ToggleLang => self.toggle_language(window, cx),
            PaletteAction::ToggleSendTo => self.toggle_sendto(cx),
            PaletteAction::OpenSettings => {
                self.sendto_registered = sendto::is_registered();
                self.settings_open = true;
                cx.notify();
            }
            PaletteAction::ClearCache => self.clear_cache(cx),
            #[cfg(not(feature = "offline"))]
            PaletteAction::CheckUpdate => {
                self.settings_open = true;
                self.start_update_check(true, cx);
            }
        }
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let loc = self.loc();
        let app_label = display_name(self.settings.language);

        div()
            .w_full()
            .h(px(42.0))
            .flex_shrink_0()
            .px(px(12.0))
            .bg(t.bar_bg)
            .border_b_1()
            .border_color(t.border)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            // Brand + Status
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(t.accent)
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(t.accent_text)
                            .child(app_label),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(t.text_secondary)
                            .child(loc.t("toolbar.tagline")),
                    )
                    .when(IS_OFFLINE_BUILD, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px(px(6.0))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .bg(t.success_bg)
                                .border_1()
                                .border_color(t.success_border)
                                .text_size(px(10.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(t.success)
                                .child(loc.t("toolbar.offline_badge")),
                        )
                    })
                    .when(self.is_indexing, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px(px(6.0))
                                .py(px(1.5))
                                .rounded(px(4.0))
                                .bg(t.accent_soft)
                                .border_1()
                                .border_color(t.accent_border)
                                .text_size(px(10.5))
                                .text_color(t.accent)
                                .child(loc.t("left.indexing")),
                        )
                    }),
            )
            // Right compact utility controls
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(toolbar_btn(
                        "tb-theme",
                        if self.theme.is_dark { "Light" } else { "Dark" },
                        t,
                        cx.listener(|this, _, _, cx| this.toggle_theme(cx)),
                    ))
                    .child(toolbar_btn(
                        "tb-lang",
                        self.settings.language.toggle().code(),
                        t,
                        cx.listener(|this, _, window, cx| this.toggle_language(window, cx)),
                    ))
                    .child(toolbar_btn(
                        "tb-settings",
                        loc.t("toolbar.settings"),
                        t,
                        cx.listener(|this, _, _, cx| {
                            if !this.is_dialog_open {
                                this.sendto_registered = sendto::is_registered();
                                this.palette.open = false;
                                this.settings_open = !this.settings_open;
                                cx.notify();
                            }
                        }),
                    ))
                    .child(
                        div()
                            .id("tb-palette")
                            .flex_shrink_0()
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .cursor(CursorStyle::PointingHand)
                            .bg(t.accent_soft)
                            .border_1()
                            .border_color(t.accent_border)
                            .hover(move |s| s.bg(t.card_hover))
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(t.accent)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.palette.open {
                                    this.close_palette(window, cx);
                                } else {
                                    this.open_palette(window, cx);
                                }
                            }))
                            .child(">_")
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(t.text_secondary)
                                    .child("Ctrl+K"),
                            ),
                    ),
            )
    }

    fn render_left_pane(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let loc = self.loc();
        let folders = self.settings.folders.clone();
        let ext_input = self.ext_input.clone();

        div()
            .id("left-pane-scroll")
            .w(px(LEFT_PANE_WIDTH))
            .flex_shrink_0()
            .h_full()
            .bg(t.panel_bg)
            .border_r_1()
            .border_color(t.border)
            .overflow_y_scroll()
            .p(px(10.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            // Section 1: Target Folders
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(section_title(loc.t("left.folders_title"), t))
                            .child(
                                div()
                                    .id("btn-add-folder")
                                    .flex_shrink_0()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .cursor(CursorStyle::PointingHand)
                                    .bg(t.accent_soft)
                                    .border_1()
                                    .border_color(t.accent_border)
                                    .hover(move |s| s.bg(t.card_hover))
                                    .text_size(px(10.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(t.accent)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_folder_dialog(window, cx);
                                    }))
                                    .child(loc.t("left.add_folder")),
                            ),
                    )
                    .when(folders.is_empty(), |el| {
                        el.child(
                            div()
                                .p(px(8.0))
                                .rounded(px(6.0))
                                .bg(t.card_bg)
                                .border_1()
                                .border_color(t.border)
                                .text_size(px(11.0))
                                .text_color(t.text_muted)
                                .child(loc.t("left.no_folders")),
                        )
                    })
                    .children(folders.into_iter().enumerate().map(|(idx, f)| {
                        let name = folder_display_name(&f.path);
                        let enabled = f.enabled;
                        div()
                            .id(("folder-row", idx))
                            .w_full()
                            .px(px(7.0))
                            .py(px(5.0))
                            .rounded(px(5.0))
                            .bg(if enabled { t.card_bg } else { t.bar_bg })
                            .border_1()
                            .border_color(if enabled { t.border_subtle } else { t.border })
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .id(("folder-toggle", idx))
                                    .flex_1()
                                    .min_w_0()
                                    .cursor(CursorStyle::PointingHand)
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_folder(idx, cx);
                                    }))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .w(px(8.0))
                                            .h(px(8.0))
                                            .rounded(px(4.0))
                                            .bg(if enabled { t.success } else { t.border_subtle }),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(px(11.5))
                                            .text_color(if enabled {
                                                t.text_primary
                                            } else {
                                                t.text_muted
                                            })
                                            .truncate()
                                            .child(name),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("folder-remove", idx))
                                    .flex_shrink_0()
                                    .px(px(4.0))
                                    .rounded(px(3.0))
                                    .cursor(CursorStyle::PointingHand)
                                    .hover(move |s| s.bg(t.danger_bg).text_color(t.danger))
                                    .text_size(px(11.0))
                                    .text_color(t.text_muted)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_folder(idx, cx);
                                    }))
                                    .child("×"),
                            )
                    })),
            )
            // Section 2: File Kind Filter Chips
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(section_title(loc.t("left.kinds_title"), t))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(4.0))
                            .children(FileKind::FILTER_CHIPS.into_iter().map(|kind| {
                                let active = self.kind_filter == kind;
                                chip_btn(
                                    ("kind-chip", kind as usize),
                                    loc.kind_label(kind),
                                    active,
                                    t,
                                    cx.listener(move |this, _, _, cx| {
                                        this.kind_filter = kind;
                                        this.trigger_search(cx);
                                    }),
                                )
                            })),
                    ),
            )
            // Section 3: Advanced Filters (ext, gitignore, regex, date, size)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(section_title(loc.t("left.filters_title"), t))
                    .child(ext_input)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(4.0))
                            .child(chip_btn(
                                "toggle-regex",
                                loc.t("left.regex"),
                                self.use_regex,
                                t,
                                cx.listener(|this, _, _, cx| {
                                    this.use_regex = !this.use_regex;
                                    this.trigger_search(cx);
                                }),
                            ))
                            .child(chip_btn(
                                "toggle-gitignore",
                                loc.t("left.gitignore"),
                                self.settings.respect_gitignore,
                                t,
                                cx.listener(|this, _, _, cx| {
                                    this.settings.respect_gitignore =
                                        !this.settings.respect_gitignore;
                                    this.persist_settings();
                                    this.sync_watcher();
                                    this.trigger_index_sync(false, cx);
                                    this.trigger_search(cx);
                                }),
                            )),
                    )
                    // Date filter
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(t.text_muted)
                                    .child(loc.t("left.date_label")),
                            )
                            .child(div().flex().flex_wrap().gap(px(4.0)).children(
                                [
                                    DateFilter::Any,
                                    DateFilter::Today,
                                    DateFilter::Last7Days,
                                    DateFilter::Last30Days,
                                ]
                                .into_iter()
                                .map(|df| {
                                    chip_btn(
                                        ("date-chip", df as usize),
                                        loc.date_label(df),
                                        self.date_filter == df,
                                        t,
                                        cx.listener(move |this, _, _, cx| {
                                            this.date_filter = df;
                                            this.trigger_search(cx);
                                        }),
                                    )
                                }),
                            )),
                    )
                    // Size filter
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(t.text_muted)
                                    .child(loc.t("left.size_label")),
                            )
                            .child(div().flex().flex_wrap().gap(px(4.0)).children(
                                [
                                    SizeFilter::Any,
                                    SizeFilter::Under1Mb,
                                    SizeFilter::Mb1To10,
                                    SizeFilter::Over10Mb,
                                ]
                                .into_iter()
                                .map(|sf| {
                                    chip_btn(
                                        ("size-chip", sf as usize),
                                        loc.size_label(sf),
                                        self.size_filter == sf,
                                        t,
                                        cx.listener(move |this, _, _, cx| {
                                            this.size_filter = sf;
                                            this.trigger_search(cx);
                                        }),
                                    )
                                }),
                            )),
                    ),
            )
            // Section 4: Local SQLite FTS5 Cache Status & Rescan
            .child(
                div()
                    .mt_auto()
                    .p(px(9.0))
                    .rounded(px(7.0))
                    .bg(t.card_bg)
                    .border_1()
                    .border_color(t.border)
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(section_title(loc.t("left.cache_title"), t))
                    .child(stat_row(
                        loc.t("left.cache_files"),
                        format!("{}", self.index_stats.total_files),
                        t,
                    ))
                    .child(stat_row(
                        loc.t("left.cache_indexed"),
                        format!("{}", self.index_stats.indexed_docs),
                        t,
                    ))
                    .child(stat_row(
                        loc.t("left.cache_size"),
                        format_size(self.index_stats.db_size_bytes),
                        t,
                    ))
                    .child(
                        div()
                            .id("btn-rescan")
                            .mt(px(3.0))
                            .w_full()
                            .py(px(5.0))
                            .rounded(px(5.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor(CursorStyle::PointingHand)
                            .bg(t.accent_soft)
                            .border_1()
                            .border_color(t.accent_border)
                            .hover(move |s| s.bg(t.card_hover))
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(t.accent)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.trigger_index_sync(true, cx);
                            }))
                            .child(if self.is_indexing {
                                loc.t("left.indexing")
                            } else {
                                loc.t("left.rescan")
                            }),
                    ),
            )
    }

    fn render_center_pane(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let loc = self.loc();
        let has_folders = !self.settings.folders.is_empty();
        let search_input = self.search_input.clone();
        let query_non_empty = !self.search_input.read(cx).text().is_empty();
        let scroll = self.results_scroll.clone();
        let has_third_line = self
            .results
            .iter()
            .any(|h| h.snippet.is_some() || h.is_scanned_pdf);
        let row_height = if has_third_line {
            RESULT_ROW_HEIGHT_WITH_SNIPPET
        } else {
            RESULT_ROW_HEIGHT_COMPACT
        };

        div()
            .flex_1()
            .min_w(px(CENTER_PANE_MIN_WIDTH))
            .h_full()
            .bg(t.bg)
            .flex()
            .flex_col()
            .overflow_hidden()
            // Search Bar + Scope tabs
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(10.0))
                    .bg(t.panel_bg)
                    .border_b_1()
                    .border_color(t.border)
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().flex_1().min_w_0().child(search_input))
                            .when(query_non_empty, |el| {
                                el.child(
                                    div()
                                        .id("btn-clear-search")
                                        .flex_shrink_0()
                                        .px(px(8.0))
                                        .py(px(6.0))
                                        .rounded(px(5.0))
                                        .cursor(CursorStyle::PointingHand)
                                        .bg(t.card_bg)
                                        .border_1()
                                        .border_color(t.border_subtle)
                                        .hover(move |s| s.bg(t.card_hover))
                                        .text_size(px(11.0))
                                        .text_color(t.text_secondary)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.search_input
                                                .update(cx, |inp, cx| inp.set_text_silent("", cx));
                                            this.trigger_search(cx);
                                        }))
                                        .child(loc.t("search.clear")),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .children(
                                        [
                                            SearchScope::All,
                                            SearchScope::Filename,
                                            SearchScope::Content,
                                        ]
                                        .into_iter()
                                        .map(|scope| {
                                            chip_btn(
                                                ("scope-tab", scope as usize),
                                                loc.scope_label(scope),
                                                self.scope == scope,
                                                t,
                                                cx.listener(move |this, _, _, cx| {
                                                    this.scope = scope;
                                                    this.trigger_search(cx);
                                                }),
                                            )
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(11.0))
                                    .text_color(t.text_muted)
                                    .child(if self.is_searching {
                                        loc.t("search.searching").to_string()
                                    } else {
                                        format!(
                                            "{} {}",
                                            self.results.len(),
                                            loc.t("search.results_count")
                                        )
                                    }),
                            ),
                    )
                    .when_some(self.query_error.clone(), |el, err| {
                        el.child(
                            div()
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(4.0))
                                .bg(t.danger_bg)
                                .text_size(px(11.0))
                                .text_color(t.danger)
                                .child(err),
                        )
                    }),
            )
            // Body: Onboarding empty state OR results list
            .child(if !has_folders {
                self.render_onboarding(cx).into_any_element()
            } else if self.results.is_empty() && !self.is_searching {
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .p(px(24.0))
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(13.5))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(t.text_secondary)
                            .child(if query_non_empty {
                                loc.t("search.no_results")
                            } else {
                                loc.t("search.empty_query_hint")
                            }),
                    )
                    .when(query_non_empty, |el| {
                        el.child(
                            div()
                                .text_size(px(11.5))
                                .text_color(t.text_muted)
                                .child(loc.t("search.no_results_hint")),
                        )
                    })
                    .into_any_element()
            } else {
                div()
                    .id("results-list-scroll")
                    .key_context("ResultList")
                    .track_focus(&self.list_focus_handle)
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .p(px(8.0))
                    .child(
                        uniform_list(
                            "results-uniform-list",
                            self.results.len(),
                            cx.processor(move |this, range: Range<usize>, _window, cx| {
                                let t = this.theme;
                                let loc = this.loc();
                                let selected_index = this.selected_index;
                                range
                                    .filter_map(|idx| {
                                        let hit = this.results.get(idx)?;
                                        let is_sel = idx == selected_index;
                                        let kind_color = t.kind_color(hit.kind);
                                        let source_label = match hit.source {
                                            HitSource::Filename => loc.t("search.source_name"),
                                            HitSource::Content => loc.t("search.source_body"),
                                            HitSource::Both => loc.t("search.source_both"),
                                        };
                                        let snippet = hit.snippet.clone();
                                        let is_scanned = hit.is_scanned_pdf;

                                        Some(
                                            div()
                                                .id(("result-row-wrap", idx))
                                                .w_full()
                                                .h(px(row_height))
                                                .pb(px(4.0))
                                                .child(
                                                    div()
                                                        .id(("result-row", idx))
                                                        .w_full()
                                                        .h_full()
                                                        .overflow_hidden()
                                                        .px(px(10.0))
                                                        .py(px(6.0))
                                                        .rounded(px(6.0))
                                                        .cursor(CursorStyle::PointingHand)
                                                        .bg(if is_sel {
                                                            t.card_selected_bg
                                                        } else {
                                                            t.card_bg
                                                        })
                                                        .border_1()
                                                        .border_color(if is_sel {
                                                            t.accent_border
                                                        } else {
                                                            t.border
                                                        })
                                                        .hover(move |s| {
                                                            if is_sel {
                                                                s
                                                            } else {
                                                                s.bg(t.card_hover)
                                                            }
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this,
                                                                  ev: &gpui::ClickEvent,
                                                                  window,
                                                                  cx| {
                                                                window.focus(
                                                                    &this.list_focus_handle,
                                                                    cx,
                                                                );
                                                                this.select_index(idx, 0, cx);
                                                                if ev.click_count() >= 2 {
                                                                    this.open_selected_file(cx);
                                                                }
                                                            },
                                                        ))
                                                        .flex()
                                                        .flex_col()
                                                        .gap(px(2.5))
                                                        // Top line: Badge + Filename + Source tag + preformatted Size
                                                        .child(
                                                            div()
                                                                .w_full()
                                                                .flex()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap(px(6.0))
                                                                .child(
                                                                    div()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .flex()
                                                                        .items_center()
                                                                        .gap(px(6.0))
                                                                        .child(
                                                                            div()
                                                                                .flex_shrink_0()
                                                                                .px(px(5.0))
                                                                                .py(px(1.0))
                                                                                .rounded(px(4.0))
                                                                                .bg(t.badge_neutral_bg)
                                                                                .text_size(px(9.5))
                                                                                .font_weight(
                                                                                    gpui::FontWeight::BOLD,
                                                                                )
                                                                                .text_color(
                                                                                    kind_color,
                                                                                )
                                                                                .child(
                                                                                    hit.kind
                                                                                        .badge_label(),
                                                                                ),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .flex_1()
                                                                                .min_w_0()
                                                                                .text_size(px(12.5))
                                                                                .font_weight(
                                                                                    gpui::FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(
                                                                                    t.text_primary,
                                                                                )
                                                                                .truncate()
                                                                                .child(
                                                                                    hit.filename
                                                                                        .clone(),
                                                                                ),
                                                                        ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .flex_shrink_0()
                                                                        .flex()
                                                                        .items_center()
                                                                        .gap(px(6.0))
                                                                        .child(
                                                                            div()
                                                                                .flex_shrink_0()
                                                                                .px(px(5.0))
                                                                                .py(px(1.0))
                                                                                .rounded(px(4.0))
                                                                                .bg(
                                                                                    if hit.source
                                                                                        == HitSource::Filename
                                                                                    {
                                                                                        t.badge_neutral_bg
                                                                                    } else {
                                                                                        t.accent_soft
                                                                                    },
                                                                                )
                                                                                .text_size(px(9.5))
                                                                                .font_weight(
                                                                                    gpui::FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(
                                                                                    if hit.source
                                                                                        == HitSource::Filename
                                                                                    {
                                                                                        t.text_secondary
                                                                                    } else {
                                                                                        t.accent
                                                                                    },
                                                                                )
                                                                                .child(source_label),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .flex_shrink_0()
                                                                                .text_size(px(10.5))
                                                                                .text_color(
                                                                                    t.text_muted,
                                                                                )
                                                                                .child(
                                                                                    hit.size_display
                                                                                        .clone(),
                                                                                ),
                                                                        ),
                                                                ),
                                                        )
                                                        // Second line: Relative path + preformatted mtime
                                                        .child(
                                                            div()
                                                                .w_full()
                                                                .flex()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap(px(8.0))
                                                                .child(
                                                                    div()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .text_size(px(10.5))
                                                                        .text_color(t.text_muted)
                                                                        .truncate()
                                                                        .child(
                                                                            hit.rel_path.clone(),
                                                                        ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .flex_shrink_0()
                                                                        .text_size(px(10.0))
                                                                        .text_color(t.text_muted)
                                                                        .child(
                                                                            hit.mtime_display
                                                                                .clone(),
                                                                        ),
                                                                ),
                                                        )
                                                        // Optional third line: content snippet or scanned PDF indicator
                                                        .when_some(snippet, |el, snip| {
                                                            el.child(
                                                                div()
                                                                    .w_full()
                                                                    .px(px(6.0))
                                                                    .py(px(2.0))
                                                                    .rounded(px(4.0))
                                                                    .bg(t.bar_bg)
                                                                    .text_size(px(11.0))
                                                                    .text_color(t.text_secondary)
                                                                    .truncate()
                                                                    .child(snip),
                                                            )
                                                        })
                                                        .when(
                                                            hit.snippet.is_none() && is_scanned,
                                                            |el| {
                                                                el.child(
                                                                    div()
                                                                        .px(px(6.0))
                                                                        .py(px(1.5))
                                                                        .rounded(px(4.0))
                                                                        .bg(t.warning_bg)
                                                                        .text_size(px(10.0))
                                                                        .text_color(t.warning)
                                                                        .truncate()
                                                                        .child(loc.t(
                                                                            "preview.scanned_pdf_banner",
                                                                        )),
                                                                )
                                                            },
                                                        ),
                                                ),
                                        )
                                    })
                                    .collect()
                            }),
                        )
                        .track_scroll(&scroll)
                        .h_full()
                        .w_full(),
                    )
                    .into_any_element()
            })
    }

    fn render_onboarding(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let loc = self.loc();

        div()
            .flex_1()
            .p(px(24.0))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(500.0))
                    .p(px(22.0))
                    .rounded(px(12.0))
                    .bg(t.card_bg)
                    .border_1()
                    .border_color(t.border_subtle)
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(t.text_primary)
                            .child(loc.t("onboarding.title")),
                    )
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(t.text_secondary)
                            .child(loc.t("onboarding.subtitle")),
                    )
                    // Primary actions: Try Sample (accent) + Add Folder
                    .child(
                        div()
                            .mt(px(4.0))
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .id("btn-try-sample")
                                    .px(px(14.0))
                                    .py(px(8.0))
                                    .rounded(px(7.0))
                                    .cursor(CursorStyle::PointingHand)
                                    .bg(t.accent)
                                    .hover(move |s| s.bg(t.accent_hover))
                                    .text_size(px(12.5))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(t.accent_text)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.load_sample_workspace(cx);
                                    }))
                                    .child(loc.t("onboarding.try_sample")),
                            )
                            .child(
                                div()
                                    .id("btn-onboard-add-folder")
                                    .px(px(14.0))
                                    .py(px(8.0))
                                    .rounded(px(7.0))
                                    .cursor(CursorStyle::PointingHand)
                                    .bg(t.panel_bg)
                                    .border_1()
                                    .border_color(t.border_subtle)
                                    .hover(move |s| s.bg(t.card_hover))
                                    .text_size(px(12.5))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(t.text_primary)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.add_folder_dialog(window, cx);
                                    }))
                                    .child(loc.t("onboarding.add_folder")),
                            ),
                    )
                    // 3 Keycap shortcuts (deku-ux-kit)
                    .child(
                        div()
                            .mt(px(6.0))
                            .pt(px(10.0))
                            .w_full()
                            .border_t_1()
                            .border_color(t.border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(14.0))
                            .child(shortcut_hint("Ctrl+L", loc.t("onboarding.shortcut_search"), t))
                            .child(shortcut_hint("Ctrl+K", loc.t("onboarding.shortcut_palette"), t))
                            .child(shortcut_hint("F3", loc.t("onboarding.shortcut_next"), t)),
                    ),
            )
    }

    fn render_settings_modal(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if !self.settings_open {
            return None;
        }
        let t = self.theme;
        let loc = self.loc();
        let backdrop: gpui::Hsla = if t.is_dark {
            gpui::rgba(0x0000009e).into()
        } else {
            gpui::rgba(0x0f172a94).into()
        };
        let sendto_reg = self.sendto_registered;
        let db_display = self.db_path.to_string_lossy().to_string();

        Some(
            div()
                .id("settings-modal-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .bg(backdrop)
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.settings_open = false;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .id("settings-modal-card")
                        .w(px(460.0))
                        .rounded(px(10.0))
                        .bg(t.card_bg)
                        .border_1()
                        .border_color(t.border_subtle)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        // Header
                        .child(
                            div()
                                .px(px(14.0))
                                .py(px(10.0))
                                .bg(t.bar_bg)
                                .border_b_1()
                                .border_color(t.border)
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(13.5))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(t.text_primary)
                                        .child(format!(
                                            "{} — {} v{}",
                                            loc.t("settings.title"),
                                            display_name(self.settings.language),
                                            APP_VERSION
                                        )),
                                )
                                .child(toolbar_btn(
                                    "settings-close-btn",
                                    loc.t("settings.close"),
                                    t,
                                    cx.listener(|this, _, _, cx| {
                                        this.settings_open = false;
                                        cx.notify();
                                    }),
                                )),
                        )
                        // Body
                        .child(
                            div()
                                .p(px(14.0))
                                .flex()
                                .flex_col()
                                .gap(px(12.0))
                                // Theme & Language row
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .text_color(t.text_secondary)
                                                .child(loc.t("settings.appearance")),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .gap(px(6.0))
                                                .child(chip_btn(
                                                    "set-theme-dark",
                                                    loc.t("settings.theme_dark"),
                                                    self.settings.theme == ThemeMode::Dark,
                                                    t,
                                                    cx.listener(|this, _, _, cx| {
                                                        if this.settings.theme != ThemeMode::Dark {
                                                            this.toggle_theme(cx);
                                                        }
                                                    }),
                                                ))
                                                .child(chip_btn(
                                                    "set-theme-light",
                                                    loc.t("settings.theme_light"),
                                                    self.settings.theme == ThemeMode::Light,
                                                    t,
                                                    cx.listener(|this, _, _, cx| {
                                                        if this.settings.theme != ThemeMode::Light {
                                                            this.toggle_theme(cx);
                                                        }
                                                    }),
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(px(12.0))
                                                .text_color(t.text_secondary)
                                                .child(loc.t("settings.language")),
                                        )
                                        .child(toolbar_btn(
                                            "set-lang-toggle",
                                            match self.settings.language {
                                                crate::i18n::Language::Ja => "日本語 → English",
                                                crate::i18n::Language::En => "English → 日本語",
                                            },
                                            t,
                                            cx.listener(|this, _, window, cx| {
                                                this.toggle_language(window, cx);
                                            }),
                                        )),
                                )
                                // SendTo section
                                .child(
                                    div()
                                        .p(px(10.0))
                                        .rounded(px(7.0))
                                        .bg(t.panel_bg)
                                        .border_1()
                                        .border_color(t.border)
                                        .flex()
                                        .flex_col()
                                        .gap(px(6.0))
                                        .child(section_title(loc.t("sendto.section_title"), t))
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(if sendto_reg {
                                                    t.success
                                                } else {
                                                    t.text_muted
                                                })
                                                .child(if sendto_reg {
                                                    loc.t("sendto.status_registered")
                                                } else {
                                                    loc.t("sendto.status_not_registered")
                                                }),
                                        )
                                        .child(
                                            div()
                                                .id("btn-settings-sendto")
                                                .px(px(10.0))
                                                .py(px(5.0))
                                                .rounded(px(5.0))
                                                .cursor(CursorStyle::PointingHand)
                                                .bg(if sendto_reg {
                                                    t.danger_bg
                                                } else {
                                                    t.accent_soft
                                                })
                                                .border_1()
                                                .border_color(if sendto_reg {
                                                    t.danger
                                                } else {
                                                    t.accent_border
                                                })
                                                .text_size(px(11.5))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(if sendto_reg {
                                                    t.danger
                                                } else {
                                                    t.accent
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.toggle_sendto(cx);
                                                }))
                                                .child(if sendto_reg {
                                                    loc.t("sendto.btn_unregister")
                                                } else {
                                                    loc.t("sendto.btn_register")
                                                }),
                                        ),
                                )
                                // Cache section
                                .child(
                                    div()
                                        .p(px(10.0))
                                        .rounded(px(7.0))
                                        .bg(t.panel_bg)
                                        .border_1()
                                        .border_color(t.border)
                                        .flex()
                                        .flex_col()
                                        .gap(px(6.0))
                                        .child(section_title(loc.t("settings.cache_section"), t))
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(t.text_muted)
                                                .truncate()
                                                .child(format!(
                                                    "{}: {}",
                                                    loc.t("settings.cache_path"),
                                                    db_display
                                                )),
                                        )
                                        .child(toolbar_btn(
                                            "btn-settings-clear-cache",
                                            loc.t("settings.clear_cache"),
                                            t,
                                            cx.listener(|this, _, _, cx| {
                                                this.clear_cache(cx);
                                            }),
                                        )),
                                )
                                .children(self.render_update_settings_section(cx))
                                // Build metadata / Offline notice
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(if IS_OFFLINE_BUILD {
                                            t.success
                                        } else {
                                            t.text_muted
                                        })
                                        .child(if IS_OFFLINE_BUILD {
                                            loc.t("settings.offline_info").to_string()
                                        } else {
                                            format!(
                                                "{} v{APP_VERSION} · {COMPANY_NAME}",
                                                display_name(self.settings.language)
                                            )
                                        }),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    #[cfg(not(feature = "offline"))]
    fn render_update_settings_section(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let t = self.theme;
        let loc = self.loc();
        let auto_on = self.settings.auto_check_updates;
        let busy = self.update_busy;
        let can_install = self
            .update_available
            .as_ref()
            .is_some_and(|u| u.can_self_update())
            && !busy;

        let status_text: Option<(String, gpui::Hsla)> = match &self.update_state {
            UpdateUiState::Idle => None,
            UpdateUiState::Checking => Some((loc.t("update.checking").into(), t.accent)),
            UpdateUiState::UpToDate => Some((
                format!("{} (v{APP_VERSION})", loc.t("update.up_to_date")),
                t.success,
            )),
            UpdateUiState::Available(info) => Some((
                format!("{} : v{}", loc.t("update.available"), info.version),
                t.accent,
            )),
            UpdateUiState::Downloading { downloaded, total } => {
                let msg = match total {
                    Some(tot) if *tot > 0 => {
                        let pct = ((*downloaded as f64 / *tot as f64) * 100.0).min(100.0) as u32;
                        format!("{} {pct}%", loc.t("update.downloading"))
                    }
                    _ => format!("{} {}", loc.t("update.downloading"), format_size(*downloaded)),
                };
                Some((msg, t.accent))
            }
            UpdateUiState::Verifying => Some((loc.t("update.verifying").into(), t.accent)),
            UpdateUiState::Error(e) => Some((e.clone(), t.danger)),
        };

        Some(
            div()
                .p(px(10.0))
                .rounded(px(7.0))
                .bg(t.panel_bg)
                .border_1()
                .border_color(t.border)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(section_title(loc.t("update.section_title"), t))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(6.0))
                        .child(chip_btn(
                            "btn-update-auto-toggle",
                            loc.t("update.auto_check"),
                            auto_on,
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.settings.auto_check_updates =
                                    !this.settings.auto_check_updates;
                                this.persist_settings();
                                cx.notify();
                            }),
                        ))
                        .child(toolbar_btn(
                            "btn-update-check-now",
                            loc.t("update.check_now"),
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.start_update_check(true, cx);
                            }),
                        )),
                )
                .when_some(status_text, |el, (msg, col)| {
                    el.child(div().text_size(px(11.0)).text_color(col).child(msg))
                })
                .when(self.update_available.is_some(), |el| {
                    el.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .when(can_install, |row| {
                                row.child(
                                    div()
                                        .id("btn-update-install-now")
                                        .px(px(10.0))
                                        .py(px(5.0))
                                        .rounded(px(5.0))
                                        .cursor(CursorStyle::PointingHand)
                                        .bg(t.accent)
                                        .hover(move |s| s.bg(t.accent_hover))
                                        .text_size(px(11.0))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(t.accent_text)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.start_self_update(window, cx);
                                        }))
                                        .child(loc.t("update.install_now")),
                                )
                            })
                            .child(toolbar_btn(
                                "btn-update-open-releases",
                                loc.t("update.open_releases"),
                                t,
                                cx.listener(|_, _, _, _| {
                                    let _ = updater::open_fallback_url();
                                }),
                            )),
                    )
                })
                .into_any_element(),
        )
    }

    #[cfg(feature = "offline")]
    fn render_update_settings_section(
        &mut self,
        _cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        None
    }

    #[cfg(not(feature = "offline"))]
    fn render_update_banner(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.update_banner_dismissed {
            return None;
        }
        let info = self.update_available.as_ref()?;
        let t = self.theme;
        let loc = self.loc();
        let ver = info.version.to_string();

        Some(
            div()
                .w_full()
                .flex_shrink_0()
                .px(px(12.0))
                .py(px(5.0))
                .bg(t.accent_soft)
                .border_b_1()
                .border_color(t.accent_border)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(t.accent)
                        .child(format!("{} : v{ver}", loc.t("update.available"))),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(toolbar_btn(
                            "btn-banner-update",
                            loc.t("update.install_now"),
                            t,
                            cx.listener(|this, _, window, cx| {
                                this.settings_open = true;
                                this.start_self_update(window, cx);
                            }),
                        ))
                        .child(toolbar_btn(
                            "btn-banner-dismiss",
                            "×",
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.update_banner_dismissed = true;
                                cx.notify();
                            }),
                        )),
                )
                .into_any_element(),
        )
    }

    #[cfg(feature = "offline")]
    fn render_update_banner(&mut self, _cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        None
    }
}

impl Render for MainView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let loc = self.loc();
        let selected_hit = self.selected_hit().cloned();

        let palette_items = if self.palette.open {
            self.build_palette_items()
        } else {
            Vec::new()
        };
        let palette_overlay = render_command_palette(
            &self.palette,
            &palette_items,
            t,
            PaletteLabels {
                empty_message: loc.t("palette.empty").into(),
                hint_navigate: loc.t("palette.hint_navigate").into(),
                hint_run: loc.t("palette.hint_run").into(),
                hint_close: loc.t("palette.hint_close").into(),
            },
            |this: &mut Self, window, cx| this.close_palette(window, cx),
            |this: &mut Self, _: &PaletteSelectPrev, _, cx| {
                let items = this.build_palette_items();
                let len = filter_items(&items, this.palette.query(cx)).len();
                this.palette.move_selection(-1, len);
                cx.notify();
            },
            |this: &mut Self, _: &PaletteSelectNext, _, cx| {
                let items = this.build_palette_items();
                let len = filter_items(&items, this.palette.query(cx)).len();
                this.palette.move_selection(1, len);
                cx.notify();
            },
            |this: &mut Self, idx, cx| {
                this.palette.selected_index = idx;
                cx.notify();
            },
            |this: &mut Self, action, window, cx| {
                this.execute_palette_action(action, window, cx);
            },
            cx,
        );

        let settings_overlay = self.render_settings_modal(cx);

        let preview_pane = render_preview_pane(
            selected_hit.as_ref(),
            &self.preview,
            t,
            loc,
            |this: &mut Self, _, cx| this.open_selected_file(cx),
            |this: &mut Self, _, cx| this.reveal_selected_in_explorer(cx),
            |this: &mut Self, _, cx| this.copy_selected_path(cx),
            |this: &mut Self, _, cx| {
                this.preview.jump_match(-1);
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.preview.jump_match(1);
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.preview.expand_window_before();
                cx.notify();
            },
            |this: &mut Self, _, cx| {
                this.preview.expand_window_after();
                cx.notify();
            },
            |this: &mut Self, mode, _, cx| this.set_pdf_preview_mode(mode, cx),
            |this: &mut Self, _, cx| this.step_pdf_page(-1, cx),
            |this: &mut Self, _, cx| this.step_pdf_page(1, cx),
            cx,
        );

        let update_banner = self.render_update_banner(cx);

        div()
            .id("app-root")
            .key_context("AppRoot")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .bg(t.bg)
            .text_color(t.text_primary)
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_action(cx.listener(|this, _: &ToggleCommandPalette, window, cx| {
                if this.palette.open {
                    this.close_palette(window, cx);
                } else {
                    this.open_palette(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                if !this.is_modal_blocking() {
                    let fh = this.search_input.read(cx).focus_handle(cx);
                    this.search_input.update(cx, |inp, cx| inp.select_all_text(cx));
                    window.focus(&fh, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &AddFolderAction, window, cx| {
                if !this.is_modal_blocking() {
                    this.add_folder_dialog(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SelectPrevResult, _, cx| {
                this.move_result_selection(-1, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectNextResult, _, cx| {
                this.move_result_selection(1, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSelectedFile, _, cx| {
                if !this.is_modal_blocking() {
                    this.open_selected_file(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RevealInExplorerAction, _, cx| {
                if !this.is_modal_blocking() {
                    this.reveal_selected_in_explorer(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &CopySelectedPath, _, cx| {
                if !this.is_modal_blocking() {
                    this.copy_selected_path(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &JumpNextMatch, _, cx| {
                if !this.is_modal_blocking() {
                    this.preview.jump_match(1);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &JumpPrevMatch, _, cx| {
                if !this.is_modal_blocking() {
                    this.preview.jump_match(-1);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &PdfPrevPage, _, cx| {
                if !this.is_modal_blocking() {
                    this.step_pdf_page(-1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &PdfNextPage, _, cx| {
                if !this.is_modal_blocking() {
                    this.step_pdf_page(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &DismissOverlay, window, cx| {
                if this.palette.open {
                    this.close_palette(window, cx);
                } else if this.settings_open {
                    this.settings_open = false;
                    cx.notify();
                }
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                if !this.is_dialog_open {
                    this.add_folders(paths.paths().to_vec(), cx);
                }
            }))
            // 1. Top Toolbar
            .child(self.render_toolbar(cx))
            // 1.5 Update Banner (normal build only)
            .children(update_banner)
            // 2. Inline Toast Bar (never overlaps search input or preview)
            .when_some(self.toast.clone(), |el, toast| {
                el.child(
                    div()
                        .w_full()
                        .flex_shrink_0()
                        .px(px(12.0))
                        .py(px(5.0))
                        .bg(if toast.is_error {
                            t.danger_bg
                        } else {
                            t.success_bg
                        })
                        .border_b_1()
                        .border_color(if toast.is_error {
                            t.danger
                        } else {
                            t.success_border
                        })
                        .text_size(px(11.5))
                        .text_color(if toast.is_error { t.danger } else { t.success })
                        .child(toast.message),
                )
            })
            // 3. Main 3-Pane Body
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .overflow_hidden()
                    .child(self.render_left_pane(cx))
                    .child(self.render_center_pane(cx))
                    .child(preview_pane),
            )
            // 4. Overlays (all .occlude())
            .children(palette_overlay)
            .children(settings_overlay)
            .when(self.is_dialog_open, |el| {
                el.child(
                    div()
                        .id("native-dialog-shield")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .bg(gpui::rgba(0x00000044))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()),
                )
            })
    }
}

fn folder_display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

fn section_title(label: &'static str, t: Theme) -> impl IntoElement {
    div()
        .text_size(px(10.5))
        .font_weight(gpui::FontWeight::BOLD)
        .text_color(t.text_muted)
        .child(label)
}

fn stat_row(label: &'static str, value: String, t: Theme) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .text_size(px(11.0))
        .child(div().text_color(t.text_muted).child(label))
        .child(
            div()
                .flex_shrink_0()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(t.text_primary)
                .child(value),
        )
}

fn toolbar_btn(
    id: &'static str,
    label: &'static str,
    t: Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(5.0))
        .cursor(CursorStyle::PointingHand)
        .bg(t.card_bg)
        .border_1()
        .border_color(t.border_subtle)
        .hover(move |s| s.bg(t.card_hover))
        .text_size(px(11.0))
        .text_color(t.text_primary)
        .on_click(on_click)
        .child(label)
}

fn chip_btn(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    active: bool,
    t: Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .px(px(7.0))
        .py(px(3.0))
        .rounded(px(5.0))
        .cursor(CursorStyle::PointingHand)
        .bg(if active { t.accent_soft } else { t.card_bg })
        .border_1()
        .border_color(if active { t.accent_border } else { t.border })
        .hover(move |s| s.bg(t.card_hover))
        .text_size(px(11.0))
        .font_weight(if active {
            gpui::FontWeight::SEMIBOLD
        } else {
            gpui::FontWeight::NORMAL
        })
        .text_color(if active { t.accent } else { t.text_secondary })
        .on_click(on_click)
        .child(label)
}

fn shortcut_hint(keys: &str, desc: &'static str, t: Theme) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(5.0))
        .child(keycap(keys, t))
        .child(div().text_size(px(11.0)).text_color(t.text_muted).child(desc))
}
