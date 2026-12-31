use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::{
    App, ClipboardItem, Context, CursorStyle, Entity, ExternalPaths, FocusHandle, Focusable,
    KeyBinding, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, ScrollStrategy,
    Subscription, UniformListScrollHandle, Window, actions, div, prelude::*, px, uniform_list,
};

use crate::app_meta::{APP_VERSION, COMPANY_NAME, IS_OFFLINE_BUILD, display_name};
use crate::cleanup::{self, CleanupReport, CleanupSummary, CleanupTargets};
use crate::core::index_db::{DbEvent, DbService, SearchBatch};
use crate::core::pdf_render::{clear_pdf_bytes_cache, render_pdf_page_bgra};
use crate::core::search::{SearchQuery, parse_query_with_options, sort_search_hits};
use crate::core::types::{
    DateFilter, FileKind, HitSource, IndexProgress, IndexStats, SearchHit, SearchScope, SizeFilter,
    SortOrder, format_size, normalize_path_key,
};
use crate::i18n::Localizer;
use crate::sample_workspace::ensure_sample_workspace;
use crate::sendto;
use crate::settings::{
    AppSettings, DEFAULT_LEFT_PANE_WIDTH, FolderEntry, MAX_LEFT_PANE_WIDTH, MAX_RIGHT_PANE_WIDTH,
    MIN_LEFT_PANE_WIDTH, MIN_RIGHT_PANE_WIDTH, index_db_path, save_settings,
};
use crate::ui::command_palette::{
    CommandPaletteState, PaletteItem, PaletteLabels, PaletteSelectNext, PaletteSelectPrev,
    filter_items, keycap, render_command_palette,
};
use crate::ui::preview::{
    PdfPageImage, PdfPreviewMode, PdfZoom, PreviewContent, PreviewState, bgra_to_render_image,
    build_query_highlighted_text, load_preview_blocking, render_preview_pane,
};
use crate::ui::text_input::{TextInput, TextInputEvent};
use crate::ui::theme::{Theme, ThemeMode};
#[cfg(not(feature = "offline"))]
use crate::updater::{self, CheckOutcome, UpdateInfo, UpdateProgress};
use crate::win32;

#[cfg_attr(not(test), allow(dead_code))]
pub const LEFT_PANE_WIDTH: f32 = DEFAULT_LEFT_PANE_WIDTH;
pub const CENTER_PANE_MIN_WIDTH: f32 = 300.0;
const MAX_RESULTS: usize = 400;
const PDF_PREVIEW_MAX_DIM: u32 = 1400;
const SEARCH_DEBOUNCE_MS: u64 = 50;
const PREVIEW_DEBOUNCE_MS: u64 = 65;
const HISTORY_CAPTURE_DELAY_MS: u64 = 1200;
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
        PdfZoomIn,
        PdfZoomOut,
        PdfZoomReset,
        TogglePreviewPane,
        FocusLeftPane,
        FocusResultsPane,
        FocusPreviewPane,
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
        KeyBinding::new("ctrl-b", TogglePreviewPane, Some("AppRoot")),
        KeyBinding::new("ctrl-1", FocusLeftPane, Some("AppRoot")),
        KeyBinding::new("ctrl-2", FocusResultsPane, Some("AppRoot")),
        KeyBinding::new("ctrl-3", FocusPreviewPane, Some("AppRoot")),
        KeyBinding::new("up", SelectPrevResult, Some("AppRoot")),
        KeyBinding::new("down", SelectNextResult, Some("AppRoot")),
        KeyBinding::new("enter", OpenSelectedFile, Some("AppRoot")),
        KeyBinding::new("alt-enter", RevealInExplorerAction, Some("AppRoot")),
        KeyBinding::new("ctrl-e", RevealInExplorerAction, Some("AppRoot")),
        KeyBinding::new("ctrl-shift-c", CopySelectedPath, Some("AppRoot")),
        KeyBinding::new("ctrl-c", CopySelectedPath, Some("ResultList")),
        KeyBinding::new("f3", JumpNextMatch, Some("AppRoot")),
        KeyBinding::new("shift-f3", JumpPrevMatch, Some("AppRoot")),
        KeyBinding::new("pageup", PdfPrevPage, Some("AppRoot")),
        KeyBinding::new("pagedown", PdfNextPage, Some("AppRoot")),
        KeyBinding::new("ctrl-=", PdfZoomIn, Some("AppRoot && !AppTextInput")),
        KeyBinding::new("ctrl-+", PdfZoomIn, Some("AppRoot && !AppTextInput")),
        KeyBinding::new("ctrl--", PdfZoomOut, Some("AppRoot && !AppTextInput")),
        KeyBinding::new("ctrl-0", PdfZoomReset, Some("AppRoot && !AppTextInput")),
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
    ToggleCaseSensitive,
    TogglePreviewPane,
    ToggleGitignore,
    ToggleTheme,
    ToggleLang,
    ToggleSendTo,
    OpenSettings,
    ClearCache,
    Uninstall,
    #[cfg(not(feature = "offline"))]
    CheckUpdate,
}

#[derive(Debug, Clone)]
enum UninstallModalState {
    Closed,
    Confirm(CleanupSummary),
    Running,
    Done(CleanupReport),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ResizeDrag {
    LeftPane { start_x: f32, start_width: f32 },
    RightPane { start_x: f32, start_width: f32 },
}

#[derive(Debug, Clone, Copy)]
struct ContextMenuState {
    hit_index: usize,
    position: Point<Pixels>,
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
    left_focus_handle: FocusHandle,
    list_focus_handle: FocusHandle,
    preview_focus_handle: FocusHandle,
    settings: AppSettings,
    theme: Theme,
    db_path: PathBuf,
    db_service: DbService,

    search_input: Entity<TextInput>,
    ext_input: Entity<TextInput>,
    preset_input: Entity<TextInput>,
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
    index_progress: Option<IndexProgress>,
    search_gen: u64,
    search_cancel: Arc<AtomicBool>,
    index_gen: u64,
    index_cancel: Arc<AtomicBool>,
    preview_gen: u64,
    preview_cancel: Arc<AtomicBool>,
    preview_loaded_key: Option<(PathBuf, u64)>,
    pdf_render_gen: u64,
    pdf_render_cancel: Arc<AtomicBool>,

    active_resize: Option<ResizeDrag>,
    context_menu: Option<ContextMenuState>,
    history_open: bool,
    syntax_help_open: bool,
    preset_input_open: bool,

    settings_open: bool,
    is_dialog_open: bool,
    skip_save_on_exit: bool,
    uninstall_summary: Option<CleanupSummary>,
    uninstall_modal: UninstallModalState,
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
        let preset_input = cx.new(|cx| {
            TextInput::new(
                "preset-name-input",
                loc.t("left.preset_placeholder"),
                "",
                26.0,
                theme,
                cx,
            )
        });
        let palette = CommandPaletteState::new(loc.t("palette.placeholder"), theme, cx);

        let sub_search =
            cx.subscribe_in(&search_input, window, |this, _, event, window, cx| match event {
                TextInputEvent::Changed => this.trigger_search_debounced(cx),
                TextInputEvent::Submit => {
                    this.record_current_query_history(cx);
                    this.open_selected_file(cx);
                }
                TextInputEvent::Escape => {
                    if this.dismiss_top_overlay(window, cx) {
                        return;
                    }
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

        let sub_preset =
            cx.subscribe_in(&preset_input, window, |this, _, event, _, cx| match event {
                TextInputEvent::Submit => this.commit_preset_from_input(cx),
                TextInputEvent::Escape => {
                    this.preset_input_open = false;
                    cx.notify();
                }
                TextInputEvent::Changed => {}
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
        let initial_query = parse_query_with_options(
            "",
            false,
            settings.case_sensitive,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .expect("empty query always parses");

        let mut view = Self {
            focus_handle: cx.focus_handle(),
            left_focus_handle: cx.focus_handle(),
            list_focus_handle: cx.focus_handle(),
            preview_focus_handle: cx.focus_handle(),
            settings,
            theme,
            db_path,
            db_service,
            search_input,
            ext_input,
            preset_input,
            palette,
            _subscriptions: vec![sub_search, sub_ext, sub_preset, sub_palette],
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
            index_progress: None,
            search_gen: 0,
            search_cancel: Arc::new(AtomicBool::new(false)),
            index_gen: 0,
            index_cancel: Arc::new(AtomicBool::new(false)),
            preview_gen: 0,
            preview_cancel: Arc::new(AtomicBool::new(false)),
            preview_loaded_key: None,
            pdf_render_gen: 0,
            pdf_render_cancel: Arc::new(AtomicBool::new(false)),
            active_resize: None,
            context_menu: None,
            history_open: false,
            syntax_help_open: false,
            preset_input_open: false,
            settings_open: false,
            is_dialog_open: false,
            skip_save_on_exit: false,
            uninstall_summary: None,
            uninstall_modal: UninstallModalState::Closed,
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
                        DbEvent::IndexProgress(progress) => {
                            view.index_stats = progress.stats.clone();
                            if view.is_indexing {
                                view.index_progress = Some(progress);
                            }
                            cx.notify();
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
        if self.skip_save_on_exit {
            return;
        }
        self.settings.window_width = width;
        self.settings.window_height = height;
        self.settings.window_maximized = maximized;
        let _ = save_settings(&self.settings);
    }

    fn persist_settings(&self) {
        if self.skip_save_on_exit {
            return;
        }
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
        self.is_dialog_open
            || self.palette.open
            || self.settings_open
            || !matches!(self.uninstall_modal, UninstallModalState::Closed)
            || self.context_menu.is_some()
            || self.history_open
            || self.syntax_help_open
    }

    fn refresh_uninstall_summary(&mut self, cx: &mut Context<Self>) {
        let (tx, rx) = async_channel::bounded(1);
        let _ = std::thread::Builder::new()
            .name("cleanup-inspect".into())
            .spawn(move || {
                let targets = CleanupTargets::detect_default();
                let summary = cleanup::inspect_targets(&targets);
                let _ = tx.send_blocking(summary);
            });
        cx.spawn(async move |this, cx| {
            if let Ok(summary) = rx.recv().await {
                let _ = this.update(cx, |view, cx| {
                    view.uninstall_summary = Some(summary);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn open_uninstall_confirm(&mut self, cx: &mut Context<Self>) {
        if self.is_dialog_open || matches!(self.uninstall_modal, UninstallModalState::Running) {
            return;
        }
        self.settings_open = false;
        self.palette.open = false;
        self.close_transient_popovers();
        let targets = CleanupTargets::detect_default();
        let summary = cleanup::inspect_targets(&targets);
        self.uninstall_summary = Some(summary.clone());
        self.uninstall_modal = UninstallModalState::Confirm(summary);
        cx.notify();
    }

    fn execute_uninstall_cleanup(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.uninstall_modal, UninstallModalState::Confirm(_)) {
            return;
        }
        self.skip_save_on_exit = true;
        self.uninstall_modal = UninstallModalState::Running;
        self.search_cancel.store(true, Ordering::Relaxed);
        self.index_cancel.store(true, Ordering::Relaxed);
        self.preview_cancel.store(true, Ordering::Relaxed);
        self.pdf_render_cancel.store(true, Ordering::Relaxed);
        clear_pdf_bytes_cache();
        cx.notify();

        let db_service = self.db_service.clone();
        let (tx, rx) = async_channel::bounded(1);
        let _ = std::thread::Builder::new()
            .name("app-uninstall-cleanup".into())
            .spawn(move || {
                db_service.shutdown_and_wait();
                let targets = CleanupTargets::detect_default();
                let report = cleanup::execute_cleanup(&targets);
                let _ = tx.send_blocking(report);
            });

        cx.spawn(async move |this, cx| {
            let report = rx.recv().await.unwrap_or_default();
            let _ = this.update(cx, |view, cx| {
                view.sendto_registered = false;
                view.uninstall_summary = Some(CleanupSummary::default());
                view.uninstall_modal = UninstallModalState::Done(report);
                cx.notify();
            });
        })
        .detach();
    }

    fn finish_uninstall_exit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.skip_save_on_exit = true;
        if let Ok(exe) = std::env::current_exe() {
            let _ = win32::reveal_in_explorer(&exe);
        }
        window.remove_window();
        cx.quit();
    }

    fn close_transient_popovers(&mut self) {
        self.context_menu = None;
        self.history_open = false;
        self.syntax_help_open = false;
    }

    fn dismiss_top_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if matches!(self.uninstall_modal, UninstallModalState::Running) {
            return true;
        }
        if matches!(self.uninstall_modal, UninstallModalState::Done(_)) {
            self.finish_uninstall_exit(window, cx);
            return true;
        }
        if matches!(self.uninstall_modal, UninstallModalState::Confirm(_)) {
            self.uninstall_modal = UninstallModalState::Closed;
            cx.notify();
            return true;
        }
        if self.context_menu.take().is_some() {
            cx.notify();
            return true;
        }
        if self.history_open {
            self.history_open = false;
            cx.notify();
            return true;
        }
        if self.syntax_help_open {
            self.syntax_help_open = false;
            cx.notify();
            return true;
        }
        if self.preset_input_open {
            self.preset_input_open = false;
            cx.notify();
            return true;
        }
        if self.palette.open {
            self.close_palette(window, cx);
            return true;
        }
        if self.settings_open {
            self.settings_open = false;
            cx.notify();
            return true;
        }
        false
    }

    fn cancel_index_sync(&mut self, cx: &mut Context<Self>) {
        if !self.is_indexing {
            return;
        }
        self.index_cancel.store(true, Ordering::Relaxed);
        self.index_gen += 1;
        self.is_indexing = false;
        self.index_progress = None;
        let msg = self.loc().t("toast.indexing_cancelled");
        self.show_toast(msg, false, cx);
        cx.notify();
    }

    fn set_sort_order(&mut self, order: SortOrder, cx: &mut Context<Self>) {
        if self.settings.sort_order == order {
            return;
        }
        self.settings.sort_order = order;
        self.persist_settings();
        let prev_path = self.selected_hit().map(|h| h.path.clone());
        sort_search_hits(&mut self.results, order);
        if let Some(pp) = prev_path
            && let Some(new_idx) = self.results.iter().position(|h| h.path == pp)
        {
            self.selected_index = new_idx;
        }
        cx.notify();
    }

    fn toggle_case_sensitive(&mut self, cx: &mut Context<Self>) {
        self.settings.case_sensitive = !self.settings.case_sensitive;
        self.persist_settings();
        self.trigger_search(cx);
    }

    fn toggle_preview_pane(&mut self, cx: &mut Context<Self>) {
        self.settings.right_pane_collapsed = !self.settings.right_pane_collapsed;
        self.persist_settings();
        cx.notify();
    }

    fn insert_syntax_chip(&mut self, chip: &str, window: &mut Window, cx: &mut Context<Self>) {
        let cur = self.search_input.read(cx).text().to_string();
        let next = if cur.trim().is_empty() {
            chip.to_string()
        } else if cur.ends_with(' ') {
            format!("{cur}{chip}")
        } else {
            format!("{cur} {chip}")
        };
        self.search_input
            .update(cx, |inp, cx| inp.set_text_silent(next, cx));
        let fh = self.search_input.read(cx).focus_handle(cx);
        window.focus(&fh, cx);
        self.trigger_search(cx);
    }

    fn record_current_query_history(&mut self, cx: &mut Context<Self>) {
        let raw = self.search_input.read(cx).text().trim().to_string();
        if raw.is_empty() {
            return;
        }
        let prev_top = self.settings.search_history.first().cloned();
        if prev_top.as_deref() == Some(raw.as_str()) {
            return;
        }
        self.settings.push_search_history(&raw);
        self.persist_settings();
    }

    fn apply_history_query(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        self.history_open = false;
        self.search_input
            .update(cx, |inp, cx| inp.set_text_silent(query, cx));
        let fh = self.search_input.read(cx).focus_handle(cx);
        window.focus(&fh, cx);
        self.trigger_search(cx);
    }

    fn clear_search_history(&mut self, cx: &mut Context<Self>) {
        self.settings.clear_search_history();
        self.persist_settings();
        self.history_open = false;
        cx.notify();
    }

    fn commit_preset_from_input(&mut self, cx: &mut Context<Self>) {
        let name = self.preset_input.read(cx).text().trim().to_string();
        if name.is_empty() {
            return;
        }
        if self.settings.save_folder_preset(&name) {
            self.persist_settings();
            self.preset_input
                .update(cx, |inp, cx| inp.set_text_silent("", cx));
            self.preset_input_open = false;
            let msg = format!("{}: {name}", self.loc().t("toast.preset_saved"));
            self.show_toast(msg, false, cx);
        }
        cx.notify();
    }

    fn switch_folder_preset(&mut self, name: &str, cx: &mut Context<Self>) {
        if !self.settings.apply_folder_preset(name) {
            return;
        }
        self.persist_settings();
        self.sync_watcher();
        self.preview.clear_pdf_cache();
        clear_pdf_bytes_cache();
        self.preview_loaded_key = None;
        let msg = format!("{}: {name}", self.loc().t("toast.preset_switched"));
        self.show_toast(msg, false, cx);
        self.trigger_index_sync(false, cx);
        self.trigger_search(cx);
    }

    fn delete_folder_preset(&mut self, name: &str, cx: &mut Context<Self>) {
        if self.settings.delete_folder_preset(name) {
            self.persist_settings();
            let msg = format!("{}: {name}", self.loc().t("toast.preset_deleted"));
            self.show_toast(msg, false, cx);
            cx.notify();
        }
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
                    view.index_progress = None;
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
        let parsed = match parse_query_with_options(
            &raw,
            self.use_regex,
            self.settings.case_sensitive,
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

        // Capture settled non-empty query into search history after brief idle delay
        let trimmed_for_hist = raw.trim().to_string();
        if !trimmed_for_hist.is_empty() {
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(HISTORY_CAPTURE_DELAY_MS))
                    .await;
                let _ = this.update(cx, |view, _| {
                    if view.search_gen == generation {
                        let prev_top = view.settings.search_history.first().cloned();
                        if prev_top.as_deref() != Some(trimmed_for_hist.as_str()) {
                            view.settings.push_search_history(&trimmed_for_hist);
                            view.persist_settings();
                        }
                    }
                });
            })
            .detach();
        }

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
        if self.settings.sort_order != SortOrder::Relevance {
            sort_search_hits(&mut self.results, self.settings.sort_order);
        }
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
        if self.results.is_empty() || self.is_modal_blocking() {
            return;
        }
        let cur = self.selected_index.min(self.results.len() - 1) as isize;
        let next = (cur + delta).rem_euclid(self.results.len() as isize) as usize;
        self.select_index(next, PREVIEW_DEBOUNCE_MS, cx);
    }

    fn jump_match_or_pdf_hit(&mut self, delta: isize, cx: &mut Context<Self>) {
        let is_pdf_img = self
            .selected_hit()
            .is_some_and(|h| h.kind == FileKind::Pdf)
            && self.preview.pdf_mode == PdfPreviewMode::PageImage;
        if is_pdf_img {
            if let Some(target_page) = self.preview.jump_pdf_hit_page(delta)
                && let Some(path) = self.preview.path.clone()
            {
                self.trigger_pdf_page_render(&path, target_page, cx);
            }
            cx.notify();
            return;
        }
        self.preview.jump_match(delta);
        cx.notify();
    }

    fn jump_pdf_to_page(&mut self, page_index: usize, cx: &mut Context<Self>) {
        let Some(hit) = self.selected_hit().cloned() else {
            return;
        };
        if hit.kind != FileKind::Pdf {
            return;
        }
        self.preview.pdf_page_index = page_index;
        self.trigger_pdf_page_render(&hit.path, page_index, cx);
        cx.notify();
    }

    fn is_pdf_image_preview_active(&self) -> bool {
        !self.settings.right_pane_collapsed
            && self.selected_hit().is_some_and(|h| h.kind == FileKind::Pdf)
            && self.preview.pdf_mode == PdfPreviewMode::PageImage
    }

    fn set_pdf_zoom(&mut self, zoom: PdfZoom, cx: &mut Context<Self>) {
        self.preview.set_pdf_zoom(zoom);
        cx.notify();
    }

    fn zoom_pdf_step(&mut self, delta: i32, cx: &mut Context<Self>) {
        if !self.is_pdf_image_preview_active() {
            return;
        }
        let next = self.preview.pdf_zoom.apply_step(delta);
        self.set_pdf_zoom(next, cx);
    }

    fn reset_pdf_zoom(&mut self, cx: &mut Context<Self>) {
        if !self.is_pdf_image_preview_active() {
            return;
        }
        self.set_pdf_zoom(PdfZoom::Fit, cx);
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
            self.preview.set_pdf_zoom(PdfZoom::Fit);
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
        self.open_path_async(hit.path, cx);
    }

    /// Launches `ShellExecuteW` off the GPUI UI thread so nested COM/Win32 message loops inside
    /// `ShellExecuteW` never re-enter `WndProc` while GPUI holds an `AppCell` borrow (`0xc0000409`).
    fn open_path_async(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let (tx, rx) = async_channel::bounded::<Result<(), String>>(1);
        let spawn_res = std::thread::Builder::new()
            .name("shell-open".into())
            .spawn(move || {
                let _ = tx.send_blocking(win32::open_with_default_app(&path));
            });
        if let Err(e) = spawn_res {
            let prefix = self.loc().t("toast.open_failed");
            self.show_toast(format!("{prefix}: {e}"), true, cx);
            return;
        }
        cx.spawn(async move |this, cx| {
            if let Ok(Err(e)) = rx.recv().await {
                let _ = this.update(cx, |view, cx| {
                    let prefix = view.loc().t("toast.open_failed");
                    view.show_toast(format!("{prefix}: {e}"), true, cx);
                });
            }
        })
        .detach();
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
        self.copy_hit_full_path(&hit, cx);
    }

    fn copy_hit_full_path(&mut self, hit: &SearchHit, cx: &mut Context<Self>) {
        let s = hit.path.to_string_lossy().to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(s));
        let msg = self.loc().t("toast.path_copied");
        self.show_toast(msg, false, cx);
    }

    fn copy_hit_filename(&mut self, hit: &SearchHit, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(hit.filename.clone()));
        let msg = self.loc().t("toast.filename_copied");
        self.show_toast(msg, false, cx);
    }

    fn copy_hit_rel_path(&mut self, hit: &SearchHit, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(hit.rel_path.clone()));
        let msg = self.loc().t("toast.rel_path_copied");
        self.show_toast(msg, false, cx);
    }

    fn copy_hit_snippet(&mut self, hit: &SearchHit, cx: &mut Context<Self>) {
        let Some(snip) = &hit.snippet else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(snip.clone()));
        let msg = self.loc().t("toast.snippet_copied");
        self.show_toast(msg, false, cx);
    }

    fn open_hit_terminal(&mut self, hit: &SearchHit, cx: &mut Context<Self>) {
        if let Err(e) = win32::open_folder_in_terminal(&hit.path) {
            let prefix = self.loc().t("toast.terminal_failed");
            self.show_toast(format!("{prefix}: {e}"), true, cx);
        }
    }

    fn open_hit_in_editor(&mut self, hit: &SearchHit, cx: &mut Context<Self>) {
        let line = if self.preview.path.as_ref() == Some(&hit.path) {
            self.preview.active_match_line_no()
        } else {
            None
        };
        if let Err(e) = win32::open_in_external_editor(&hit.path, line) {
            let prefix = self.loc().t("toast.editor_failed");
            self.show_toast(format!("{prefix}: {e}"), true, cx);
        }
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        self.settings.theme = self.settings.theme.toggle();
        self.theme = self.settings.theme.to_theme();
        let t = self.theme;
        self.search_input.update(cx, |inp, cx| inp.set_theme(t, cx));
        self.ext_input.update(cx, |inp, cx| inp.set_theme(t, cx));
        self.preset_input.update(cx, |inp, cx| inp.set_theme(t, cx));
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
        self.preset_input.update(cx, |inp, cx| {
            inp.set_placeholder(loc.t("left.preset_placeholder"), cx)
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
        self.close_transient_popovers();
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
                action: PaletteAction::ToggleCaseSensitive,
                title: loc.t("palette.cmd.toggle_case").into(),
                subtitle: Some(if self.settings.case_sensitive { "ON" } else { "OFF" }.into()),
                shortcut: None,
                keywords: "case sensitive aa match 大文字 小文字 区別".into(),
                enabled: true,
            },
            PaletteItem {
                action: PaletteAction::TogglePreviewPane,
                title: loc.t("palette.cmd.toggle_preview").into(),
                subtitle: Some(
                    if self.settings.right_pane_collapsed {
                        "OFF"
                    } else {
                        "ON"
                    }
                    .into(),
                ),
                shortcut: Some("Ctrl+B"),
                keywords: "preview pane collapse hide sidebar プレビュー 折りたたみ".into(),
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
            PaletteItem {
                action: PaletteAction::Uninstall,
                title: loc.t("palette.cmd.uninstall").into(),
                subtitle: None,
                shortcut: None,
                keywords: "uninstall cleanup delete remove reset アンインストール 削除 初期化 掃除".into(),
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
            PaletteAction::ToggleCaseSensitive => {
                self.toggle_case_sensitive(cx);
            }
            PaletteAction::TogglePreviewPane => {
                self.toggle_preview_pane(cx);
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
                self.refresh_uninstall_summary(cx);
                cx.notify();
            }
            PaletteAction::ClearCache => self.clear_cache(cx),
            PaletteAction::Uninstall => self.open_uninstall_confirm(cx),
            #[cfg(not(feature = "offline"))]
            PaletteAction::CheckUpdate => {
                self.settings_open = true;
                self.refresh_uninstall_summary(cx);
                self.start_update_check(true, cx);
            }
        }
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let loc = self.loc();
        let app_label = display_name(self.settings.language);
        let has_roots = !self.settings.enabled_roots().is_empty();
        let progress_opt = self.index_progress.clone();
        let preview_open = !self.settings.right_pane_collapsed;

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
            // Brand + Live Indexing Progress / Calm Watching Status
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex_shrink_0()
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
                            .flex_shrink_0()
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
                        let (processed, total, cur_file) = match &progress_opt {
                            Some(p) => (p.processed, p.total, p.current_file.as_str()),
                            None => (0, 0, ""),
                        };
                        let pct = if total > 0 {
                            ((processed as f32 / total as f32) * 100.0).clamp(4.0, 100.0)
                        } else {
                            25.0
                        };
                        let count_label = if total > 0 {
                            format!("{processed}/{total}")
                        } else {
                            loc.t("left.indexing").to_string()
                        };
                        let file_snip = truncate_chars(cur_file, 20);
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px(px(7.0))
                                .py(px(2.5))
                                .rounded(px(5.0))
                                .bg(t.accent_soft)
                                .border_1()
                                .border_color(t.accent_border)
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .w(px(56.0))
                                        .h(px(5.0))
                                        .rounded(px(3.0))
                                        .bg(t.bg)
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .h_full()
                                                .w(px(56.0 * (pct / 100.0)))
                                                .rounded(px(3.0))
                                                .bg(t.accent),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.5))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(t.accent)
                                        .child(count_label),
                                )
                                .when(!file_snip.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(t.text_secondary)
                                            .child(file_snip),
                                    )
                                })
                                .child(
                                    div()
                                        .id("tb-cancel-index")
                                        .flex_shrink_0()
                                        .px(px(5.0))
                                        .py(px(0.5))
                                        .rounded(px(3.0))
                                        .cursor(CursorStyle::PointingHand)
                                        .bg(t.danger_bg)
                                        .hover(move |s| s.opacity(0.85))
                                        .text_size(px(10.0))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(t.danger)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.cancel_index_sync(cx);
                                        }))
                                        .child(loc.t("toolbar.cancel_index")),
                                ),
                        )
                    })
                    .when(!self.is_indexing && has_roots, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(t.panel_bg)
                                .border_1()
                                .border_color(t.border)
                                .flex()
                                .items_center()
                                .gap(px(5.0))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .w(px(6.0))
                                        .h(px(6.0))
                                        .rounded(px(3.0))
                                        .bg(t.success),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(10.0))
                                        .text_color(t.text_muted)
                                        .child(format!(
                                            "{} · {}",
                                            loc.t("toolbar.watching"),
                                            self.index_stats.total_files
                                        )),
                                ),
                        )
                    }),
            )
            // Right compact utility controls
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(chip_btn(
                        "tb-toggle-preview",
                        loc.t("toolbar.preview_toggle"),
                        preview_open,
                        t,
                        cx.listener(|this, _, _, cx| this.toggle_preview_pane(cx)),
                    ))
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
                                this.close_transient_popovers();
                                this.settings_open = !this.settings_open;
                                if this.settings_open {
                                    this.refresh_uninstall_summary(cx);
                                }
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
        let presets = self.settings.folder_presets.clone();
        let active_preset = self.settings.active_preset.clone();
        let ext_input = self.ext_input.clone();
        let preset_input = self.preset_input.clone();
        let left_width = self.settings.left_pane_width;
        let has_roots = !self.settings.enabled_roots().is_empty();
        let progress_opt = self.index_progress.clone();

        div()
            .id("left-pane-scroll")
            .track_focus(&self.left_focus_handle)
            .w(px(left_width))
            .flex_shrink_0()
            .h_full()
            .bg(t.panel_bg)
            .overflow_y_scroll()
            .p(px(10.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            // Section 0: Workspace / Folder Presets
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(section_title(loc.t("left.presets_title"), t))
                            .child(
                                div()
                                    .id("btn-save-preset-toggle")
                                    .flex_shrink_0()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .cursor(CursorStyle::PointingHand)
                                    .bg(t.card_bg)
                                    .border_1()
                                    .border_color(t.border_subtle)
                                    .hover(move |s| s.bg(t.card_hover))
                                    .text_size(px(10.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(t.text_secondary)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.preset_input_open = !this.preset_input_open;
                                        if this.preset_input_open {
                                            let fh = this.preset_input.read(cx).focus_handle(cx);
                                            window.focus(&fh, cx);
                                        }
                                        cx.notify();
                                    }))
                                    .child(loc.t("left.preset_save")),
                            ),
                    )
                    .when(self.preset_input_open, |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .child(div().flex_1().min_w_0().child(preset_input))
                                .child(
                                    div()
                                        .id("btn-preset-confirm")
                                        .flex_shrink_0()
                                        .px(px(6.0))
                                        .py(px(4.0))
                                        .rounded(px(4.0))
                                        .cursor(CursorStyle::PointingHand)
                                        .bg(t.accent)
                                        .hover(move |s| s.bg(t.accent_hover))
                                        .text_size(px(10.5))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(t.accent_text)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.commit_preset_from_input(cx);
                                        }))
                                        .child(loc.t("left.preset_save_ok")),
                                ),
                        )
                    })
                    .when(presets.is_empty() && !self.preset_input_open, |el| {
                        el.child(
                            div()
                                .text_size(px(10.0))
                                .text_color(t.text_muted)
                                .child(loc.t("left.preset_empty")),
                        )
                    })
                    .when(!presets.is_empty(), |el| {
                        el.child(div().flex().flex_wrap().gap(px(4.0)).children(
                            presets.into_iter().enumerate().map(|(idx, preset)| {
                                let name_for_apply = preset.name.clone();
                                let name_for_del = preset.name.clone();
                                let is_active =
                                    active_preset.as_deref() == Some(preset.name.as_str());
                                let label = truncate_chars(&preset.name, 14);
                                div()
                                    .id(("preset-pill", idx))
                                    .flex()
                                    .items_center()
                                    .gap(px(3.0))
                                    .px(px(6.0))
                                    .py(px(2.5))
                                    .rounded(px(5.0))
                                    .bg(if is_active { t.accent_soft } else { t.card_bg })
                                    .border_1()
                                    .border_color(if is_active {
                                        t.accent_border
                                    } else {
                                        t.border
                                    })
                                    .child(
                                        div()
                                            .id(("preset-apply", idx))
                                            .cursor(CursorStyle::PointingHand)
                                            .text_size(px(10.5))
                                            .font_weight(if is_active {
                                                gpui::FontWeight::SEMIBOLD
                                            } else {
                                                gpui::FontWeight::NORMAL
                                            })
                                            .text_color(if is_active {
                                                t.accent
                                            } else {
                                                t.text_primary
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.switch_folder_preset(&name_for_apply, cx);
                                            }))
                                            .child(label),
                                    )
                                    .child(
                                        div()
                                            .id(("preset-del", idx))
                                            .flex_shrink_0()
                                            .px(px(2.5))
                                            .rounded(px(3.0))
                                            .cursor(CursorStyle::PointingHand)
                                            .hover(move |s| {
                                                s.bg(t.danger_bg).text_color(t.danger)
                                            })
                                            .text_size(px(10.0))
                                            .text_color(t.text_muted)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.delete_folder_preset(&name_for_del, cx);
                                            }))
                                            .child("×"),
                                    )
                            }),
                        ))
                    }),
            )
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
            // Section 4: Local SQLite FTS5 Cache Status, Live Progress & Cancel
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
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(section_title(loc.t("left.cache_title"), t))
                            .when(!self.is_indexing && has_roots, |el| {
                                el.child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .gap(px(4.0))
                                        .child(
                                            div()
                                                .w(px(6.0))
                                                .h(px(6.0))
                                                .rounded(px(3.0))
                                                .bg(t.success),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(9.5))
                                                .text_color(t.success)
                                                .child(loc.t("left.watching_live")),
                                        ),
                                )
                            }),
                    )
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
                    .when(self.is_indexing, |el| {
                        let (processed, total, cur_file) = match &progress_opt {
                            Some(p) => (p.processed, p.total, p.current_file.as_str()),
                            None => (0, 0, ""),
                        };
                        let ratio = if total > 0 {
                            (processed as f32 / total as f32).clamp(0.05, 1.0)
                        } else {
                            0.25
                        };
                        let progress_label = if total > 0 {
                            format!("{processed} / {total}")
                        } else {
                            loc.t("left.indexing").to_string()
                        };
                        let file_display = truncate_chars(cur_file, 26);
                        el.child(
                            div()
                                .mt(px(2.0))
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(5.0))
                                        .rounded(px(3.0))
                                        .bg(t.bg)
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .h_full()
                                                .w(gpui::relative(ratio))
                                                .rounded(px(3.0))
                                                .bg(t.accent),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .text_size(px(10.0))
                                        .text_color(t.accent)
                                        .child(progress_label)
                                        .when(!file_display.is_empty(), |r| {
                                            r.child(
                                                div()
                                                    .text_color(t.text_muted)
                                                    .child(file_display),
                                            )
                                        }),
                                ),
                        )
                    })
                    .child(if self.is_indexing {
                        div()
                            .id("btn-cancel-rescan")
                            .mt(px(3.0))
                            .w_full()
                            .py(px(5.0))
                            .rounded(px(5.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor(CursorStyle::PointingHand)
                            .bg(t.danger_bg)
                            .border_1()
                            .border_color(t.danger)
                            .hover(move |s| s.opacity(0.85))
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(t.danger)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.cancel_index_sync(cx);
                            }))
                            .child(loc.t("left.cancel_index"))
                    } else {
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
                            .child(loc.t("left.rescan"))
                    }),
            )
    }

    fn render_center_pane(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let loc = self.loc();
        let has_folders = !self.settings.folders.is_empty();
        let search_input = self.search_input.clone();
        let query_non_empty = !self.search_input.read(cx).text().is_empty();
        let case_sensitive = self.settings.case_sensitive;
        let history_count = self.settings.search_history.len();
        let current_sort = self.settings.sort_order;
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

        const SYNTAX_CHIPS: [(&str, &str); 6] = [
            ("ext:pdf", "ext:pdf"),
            ("path:", "path:"),
            ("size:>1mb", "size:>1mb"),
            ("modified:7d", "modified:7d"),
            ("OR", "OR "),
            ("-", "-"),
        ];

        div()
            .flex_1()
            .min_w(px(CENTER_PANE_MIN_WIDTH))
            .h_full()
            .bg(t.bg)
            .flex()
            .flex_col()
            .overflow_hidden()
            // Search Bar + Syntax Helper Chips + Scope & Sort Header
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(9.0))
                    .bg(t.panel_bg)
                    .border_b_1()
                    .border_color(t.border)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    // Row 1: Search input + Aa + History + Clear
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .child(div().flex_1().min_w_0().child(search_input))
                            .child(
                                div()
                                    .id("btn-toggle-case")
                                    .flex_shrink_0()
                                    .px(px(8.0))
                                    .py(px(6.0))
                                    .rounded(px(5.0))
                                    .cursor(CursorStyle::PointingHand)
                                    .bg(if case_sensitive {
                                        t.accent_soft
                                    } else {
                                        t.card_bg
                                    })
                                    .border_1()
                                    .border_color(if case_sensitive {
                                        t.accent_border
                                    } else {
                                        t.border_subtle
                                    })
                                    .hover(move |s| s.bg(t.card_hover))
                                    .text_size(px(11.5))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(if case_sensitive {
                                        t.accent
                                    } else {
                                        t.text_secondary
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toggle_case_sensitive(cx);
                                    }))
                                    .child("Aa"),
                            )
                            .child(
                                div()
                                    .id("btn-search-history")
                                    .flex_shrink_0()
                                    .px(px(8.0))
                                    .py(px(6.0))
                                    .rounded(px(5.0))
                                    .cursor(CursorStyle::PointingHand)
                                    .bg(if self.history_open {
                                        t.accent_soft
                                    } else {
                                        t.card_bg
                                    })
                                    .border_1()
                                    .border_color(if self.history_open {
                                        t.accent_border
                                    } else {
                                        t.border_subtle
                                    })
                                    .hover(move |s| s.bg(t.card_hover))
                                    .text_size(px(11.0))
                                    .text_color(if self.history_open {
                                        t.accent
                                    } else {
                                        t.text_secondary
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.syntax_help_open = false;
                                        this.context_menu = None;
                                        this.history_open = !this.history_open;
                                        cx.notify();
                                    }))
                                    .child(if history_count > 0 {
                                        format!("{} ({history_count})", loc.t("search.history"))
                                    } else {
                                        loc.t("search.history").to_string()
                                    }),
                            )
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
                    // Row 2: Subtle click-to-insert syntax chips + Syntax Help popover trigger
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .flex_wrap()
                                    .gap(px(4.0))
                                    .children(SYNTAX_CHIPS.into_iter().enumerate().map(
                                        |(idx, (label, insert_str))| {
                                            div()
                                                .id(("syntax-chip", idx))
                                                .flex_shrink_0()
                                                .px(px(6.0))
                                                .py(px(1.5))
                                                .rounded(px(4.0))
                                                .cursor(CursorStyle::PointingHand)
                                                .bg(t.bar_bg)
                                                .border_1()
                                                .border_color(t.border)
                                                .hover(move |s| {
                                                    s.bg(t.card_hover).border_color(t.accent_border)
                                                })
                                                .text_size(px(10.0))
                                                .text_color(t.text_muted)
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.insert_syntax_chip(
                                                            insert_str, window, cx,
                                                        );
                                                    },
                                                ))
                                                .child(label)
                                        },
                                    )),
                            )
                            .child(
                                div()
                                    .id("btn-syntax-help")
                                    .flex_shrink_0()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .cursor(CursorStyle::PointingHand)
                                    .bg(if self.syntax_help_open {
                                        t.accent_soft
                                    } else {
                                        t.bar_bg
                                    })
                                    .border_1()
                                    .border_color(if self.syntax_help_open {
                                        t.accent_border
                                    } else {
                                        t.border
                                    })
                                    .hover(move |s| s.bg(t.card_hover))
                                    .text_size(px(10.0))
                                    .text_color(if self.syntax_help_open {
                                        t.accent
                                    } else {
                                        t.text_muted
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.history_open = false;
                                        this.context_menu = None;
                                        this.syntax_help_open = !this.syntax_help_open;
                                        cx.notify();
                                    }))
                                    .child(loc.t("search.syntax_help_btn")),
                            ),
                    )
                    // Row 3: Scope tabs + Sort order pills + Hit count
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .flex_wrap()
                            .gap(px(6.0))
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
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(3.0))
                                            .children(SortOrder::ALL.into_iter().map(|order| {
                                                let active = current_sort == order;
                                                div()
                                                    .id(("sort-chip", order as usize))
                                                    .flex_shrink_0()
                                                    .px(px(6.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .cursor(CursorStyle::PointingHand)
                                                    .bg(if active {
                                                        t.accent_soft
                                                    } else {
                                                        t.card_bg
                                                    })
                                                    .border_1()
                                                    .border_color(if active {
                                                        t.accent_border
                                                    } else {
                                                        t.border
                                                    })
                                                    .hover(move |s| s.bg(t.card_hover))
                                                    .text_size(px(10.0))
                                                    .font_weight(if active {
                                                        gpui::FontWeight::SEMIBOLD
                                                    } else {
                                                        gpui::FontWeight::NORMAL
                                                    })
                                                    .text_color(if active {
                                                        t.accent
                                                    } else {
                                                        t.text_muted
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.set_sort_order(order, cx);
                                                        },
                                                    ))
                                                    .child(loc.sort_label(order))
                                            })),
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
                                let hl_re = this
                                    .last_parsed_query
                                    .highlight_regex
                                    .as_ref()
                                    .or(this.last_parsed_query.regex.as_ref());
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
                                        let styled_filename =
                                            build_query_highlighted_text(&hit.filename, hl_re, t);
                                        let styled_snippet = hit
                                            .snippet
                                            .as_deref()
                                            .map(|s| build_query_highlighted_text(s, hl_re, t));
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
                                                                this.close_transient_popovers();
                                                                window.focus(
                                                                    &this.list_focus_handle,
                                                                    cx,
                                                                );
                                                                this.select_index(idx, 0, cx);
                                                                this.record_current_query_history(cx);
                                                                if ev.click_count() >= 2 {
                                                                    this.open_selected_file(cx);
                                                                }
                                                            },
                                                        ))
                                                        .on_mouse_down(
                                                            MouseButton::Right,
                                                            cx.listener(
                                                                move |this,
                                                                      ev: &MouseDownEvent,
                                                                      window,
                                                                      cx| {
                                                                    cx.stop_propagation();
                                                                    this.history_open = false;
                                                                    this.syntax_help_open = false;
                                                                    window.focus(
                                                                        &this.list_focus_handle,
                                                                        cx,
                                                                    );
                                                                    this.select_index(idx, 0, cx);
                                                                    this.context_menu =
                                                                        Some(ContextMenuState {
                                                                            hit_index: idx,
                                                                            position: ev.position,
                                                                        });
                                                                    cx.notify();
                                                                },
                                                            ),
                                                        )
                                                        .flex()
                                                        .flex_col()
                                                        .gap(px(2.5))
                                                        // Top line: Badge + Highlighted Filename + Source tag + Size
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
                                                                                .overflow_hidden()
                                                                                .whitespace_nowrap()
                                                                                .text_size(px(12.5))
                                                                                .font_weight(
                                                                                    gpui::FontWeight::SEMIBOLD,
                                                                                )
                                                                                .text_color(
                                                                                    t.text_primary,
                                                                                )
                                                                                .child(
                                                                                    styled_filename,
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
                                                        // Optional third line: highlighted content snippet or scanned PDF indicator
                                                        .when_some(styled_snippet, |el, snip| {
                                                            el.child(
                                                                div()
                                                                    .w_full()
                                                                    .overflow_hidden()
                                                                    .whitespace_nowrap()
                                                                    .px(px(6.0))
                                                                    .py(px(2.0))
                                                                    .rounded(px(4.0))
                                                                    .bg(t.bar_bg)
                                                                    .text_size(px(11.0))
                                                                    .text_color(t.text_secondary)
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
                                .id("settings-modal-body")
                                .max_h(px(580.0))
                                .overflow_y_scroll()
                                .p(px(12.0))
                                .flex()
                                .flex_col()
                                .gap(px(9.0))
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
                                        .p(px(8.0))
                                        .rounded(px(7.0))
                                        .bg(t.panel_bg)
                                        .border_1()
                                        .border_color(t.border)
                                        .flex()
                                        .flex_col()
                                        .gap(px(5.0))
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
                                        .p(px(8.0))
                                        .rounded(px(7.0))
                                        .bg(t.panel_bg)
                                        .border_1()
                                        .border_color(t.border)
                                        .flex()
                                        .flex_col()
                                        .gap(px(5.0))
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
                                // Uninstall preparation / full app data cleanup section
                                .child({
                                    let size_text = self
                                        .uninstall_summary
                                        .as_ref()
                                        .map(|s| format_size(s.total_bytes))
                                        .unwrap_or_else(|| "…".to_string());
                                    div()
                                        .p(px(8.0))
                                        .rounded(px(7.0))
                                        .bg(t.panel_bg)
                                        .border_1()
                                        .border_color(t.border)
                                        .flex()
                                        .flex_col()
                                        .gap(px(5.0))
                                        .child(section_title(loc.t("uninstall.section_title"), t))
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(t.text_muted)
                                                .child(loc.t("uninstall.section_desc")),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(t.text_secondary)
                                                .child(format!(
                                                    "{}: {}",
                                                    loc.t("uninstall.current_size"),
                                                    size_text
                                                )),
                                        )
                                        .child(
                                            div()
                                                .id("btn-settings-uninstall")
                                                .px(px(10.0))
                                                .py(px(5.0))
                                                .rounded(px(5.0))
                                                .cursor(CursorStyle::PointingHand)
                                                .bg(t.danger_bg)
                                                .border_1()
                                                .border_color(t.danger)
                                                .text_size(px(11.5))
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(t.danger)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.open_uninstall_confirm(cx);
                                                }))
                                                .child(loc.t("uninstall.btn_open")),
                                        )
                                })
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

    fn render_uninstall_modal(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let state = match &self.uninstall_modal {
            UninstallModalState::Closed => return None,
            other => other.clone(),
        };
        let t = self.theme;
        let loc = self.loc();
        let backdrop: gpui::Hsla = if t.is_dark {
            gpui::rgba(0x000000b0).into()
        } else {
            gpui::rgba(0x0f172aa8).into()
        };

        let header_title = match &state {
            UninstallModalState::Done(_) => loc.t("uninstall.done_title"),
            _ => loc.t("uninstall.modal_title"),
        };

        let body: gpui::AnyElement = match state {
            UninstallModalState::Closed => unreachable!(),
            UninstallModalState::Confirm(summary) => {
                let mut target_rows: Vec<(String, String)> = Vec::new();
                if summary.data_dir_exists {
                    target_rows.push((
                        loc.t("uninstall.target_data_dir").to_string(),
                        format_size(summary.data_dir_bytes),
                    ));
                }
                if summary.temp_dir_exists {
                    target_rows.push((
                        loc.t("uninstall.target_temp_dir").to_string(),
                        format_size(summary.temp_dir_bytes),
                    ));
                }
                if summary.sendto_exists {
                    target_rows.push((
                        loc.t("uninstall.target_sendto").to_string(),
                        format_size(summary.sendto_bytes),
                    ));
                }
                if !summary.updater_temp_files.is_empty() {
                    target_rows.push((
                        loc.t("uninstall.target_updater").to_string(),
                        format_size(summary.updater_temp_bytes),
                    ));
                }

                div()
                    .p(px(14.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(t.text_primary)
                            .child(loc.t("uninstall.confirm_body")),
                    )
                    .child(
                        div()
                            .p(px(10.0))
                            .rounded(px(6.0))
                            .bg(t.panel_bg)
                            .border_1()
                            .border_color(t.border)
                            .flex()
                            .flex_col()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(section_title(loc.t("uninstall.targets_heading"), t))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(t.text_primary)
                                            .child(format!(
                                                "{}: {}",
                                                loc.t("uninstall.current_size"),
                                                format_size(summary.total_bytes)
                                            )),
                                    ),
                            )
                            .children(target_rows.into_iter().map(|(label, sz)| {
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .text_size(px(11.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_color(t.text_secondary)
                                            .truncate()
                                            .child(format!("• {label}")),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_color(t.text_muted)
                                            .child(sz),
                                    )
                            })),
                    )
                    .child(
                        div()
                            .pt(px(4.0))
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .child(toolbar_btn(
                                "btn-uninstall-cancel",
                                loc.t("uninstall.btn_cancel"),
                                t,
                                cx.listener(|this, _, _, cx| {
                                    this.uninstall_modal = UninstallModalState::Closed;
                                    cx.notify();
                                }),
                            ))
                            .child(
                                div()
                                    .id("btn-uninstall-confirm")
                                    .px(px(12.0))
                                    .py(px(6.0))
                                    .rounded(px(5.0))
                                    .cursor(CursorStyle::PointingHand)
                                    .bg(t.danger)
                                    .text_size(px(11.5))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(t.accent_text)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.execute_uninstall_cleanup(cx);
                                    }))
                                    .child(loc.t("uninstall.btn_confirm")),
                            ),
                    )
                    .into_any_element()
            }
            UninstallModalState::Running => div()
                .p(px(18.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .text_color(t.text_secondary)
                .child(loc.t("uninstall.running"))
                .into_any_element(),
            UninstallModalState::Done(report) => {
                let is_clean = report.is_completely_clean();
                let freed = format_size(report.freed_bytes);
                let remaining = report.remaining;

                div()
                    .p(px(14.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(if is_clean { t.success } else { t.danger })
                            .child(if is_clean {
                                loc.t("uninstall.done_clean")
                            } else {
                                loc.t("uninstall.done_partial")
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(t.text_secondary)
                            .child(format!("{}: {freed}", loc.t("uninstall.freed_label"))),
                    )
                    .when(!remaining.is_empty(), |el| {
                        el.child(
                            div()
                                .p(px(8.0))
                                .rounded(px(6.0))
                                .bg(t.danger_bg)
                                .border_1()
                                .border_color(t.danger)
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .children(remaining.into_iter().map(|item| {
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(t.danger)
                                        .truncate()
                                        .child(format!("• {} ({})", item.path.display(), item.reason))
                                })),
                        )
                    })
                    .child(
                        div()
                            .pt(px(4.0))
                            .flex()
                            .items_center()
                            .justify_end()
                            .child(
                                div()
                                    .id("btn-uninstall-finish-exit")
                                    .px(px(12.0))
                                    .py(px(6.0))
                                    .rounded(px(5.0))
                                    .cursor(CursorStyle::PointingHand)
                                    .bg(t.accent)
                                    .text_size(px(11.5))
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(t.accent_text)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.finish_uninstall_exit(window, cx);
                                    }))
                                    .child(loc.t("uninstall.btn_finish_exit")),
                            ),
                    )
                    .into_any_element()
            }
        };

        Some(
            div()
                .id("uninstall-modal-backdrop")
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
                        if matches!(this.uninstall_modal, UninstallModalState::Confirm(_)) {
                            this.uninstall_modal = UninstallModalState::Closed;
                            cx.notify();
                        }
                    }),
                )
                .child(
                    div()
                        .id("uninstall-modal-card")
                        .w(px(470.0))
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
                                        .text_size(px(13.0))
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(t.text_primary)
                                        .child(format!(
                                            "{} — {}",
                                            display_name(self.settings.language),
                                            header_title
                                        )),
                                ),
                        )
                        .child(body),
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

    fn render_context_menu(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let menu = self.context_menu?;
        let hit = self.results.get(menu.hit_index)?.clone();
        let t = self.theme;
        let loc = self.loc();

        let vp = window.viewport_size();
        let vp_w = f32::from(vp.width).max(600.0);
        let vp_h = f32::from(vp.height).max(400.0);
        let menu_w = 252.0f32;
        let menu_h = 264.0f32;
        let x = f32::from(menu.position.x)
            .min((vp_w - menu_w - 8.0).max(8.0))
            .max(8.0);
        let y = f32::from(menu.position.y)
            .min((vp_h - menu_h - 8.0).max(8.0))
            .max(8.0);

        let has_snippet = hit.snippet.is_some();
        let hit_open = hit.clone();
        let hit_exp = hit.clone();
        let hit_full = hit.clone();
        let hit_name = hit.clone();
        let hit_rel = hit.clone();
        let hit_snip = hit.clone();
        let hit_term = hit.clone();
        let hit_edit = hit;

        Some(
            div()
                .id("context-menu-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.context_menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.context_menu = None;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .id("context-menu-card")
                        .absolute()
                        .left(px(x))
                        .top(px(y))
                        .w(px(menu_w))
                        .py(px(5.0))
                        .rounded(px(8.0))
                        .bg(t.card_bg)
                        .border_1()
                        .border_color(t.border_subtle)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .child(context_menu_item(
                            "ctx-open",
                            loc.t("ctx.open"),
                            true,
                            t,
                            cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.open_path_async(hit_open.path.clone(), cx);
                                cx.notify();
                            }),
                        ))
                        .child(context_menu_item(
                            "ctx-explorer",
                            loc.t("ctx.explorer"),
                            true,
                            t,
                            cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                if let Err(e) = win32::reveal_in_explorer(&hit_exp.path) {
                                    this.show_toast(e, true, cx);
                                }
                                cx.notify();
                            }),
                        ))
                        .child(menu_divider(t))
                        .child(context_menu_item(
                            "ctx-copy-full",
                            loc.t("ctx.copy_full_path"),
                            true,
                            t,
                            cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.copy_hit_full_path(&hit_full, cx);
                            }),
                        ))
                        .child(context_menu_item(
                            "ctx-copy-name",
                            loc.t("ctx.copy_filename"),
                            true,
                            t,
                            cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.copy_hit_filename(&hit_name, cx);
                            }),
                        ))
                        .child(context_menu_item(
                            "ctx-copy-rel",
                            loc.t("ctx.copy_rel_path"),
                            true,
                            t,
                            cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.copy_hit_rel_path(&hit_rel, cx);
                            }),
                        ))
                        .child(context_menu_item(
                            "ctx-copy-snip",
                            loc.t("ctx.copy_snippet"),
                            has_snippet,
                            t,
                            cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.copy_hit_snippet(&hit_snip, cx);
                            }),
                        ))
                        .child(menu_divider(t))
                        .child(context_menu_item(
                            "ctx-terminal",
                            loc.t("ctx.open_terminal"),
                            true,
                            t,
                            cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.open_hit_terminal(&hit_term, cx);
                            }),
                        ))
                        .child(context_menu_item(
                            "ctx-editor",
                            loc.t("ctx.open_editor"),
                            true,
                            t,
                            cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.open_hit_in_editor(&hit_edit, cx);
                            }),
                        )),
                )
                .into_any_element(),
        )
    }

    fn render_history_popover(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.history_open {
            return None;
        }
        let t = self.theme;
        let loc = self.loc();
        let history = self.settings.search_history.clone();
        let vp_w = f32::from(window.viewport_size().width).max(600.0);
        let card_w = 340.0f32;
        let left_x = (self.settings.left_pane_width + 24.0).min((vp_w - card_w - 12.0).max(12.0));

        Some(
            div()
                .id("history-popover-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.history_open = false;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .id("history-popover-card")
                        .absolute()
                        .left(px(left_x))
                        .top(px(90.0))
                        .w(px(card_w))
                        .max_h(px(340.0))
                        .rounded(px(8.0))
                        .bg(t.card_bg)
                        .border_1()
                        .border_color(t.border_subtle)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .px(px(10.0))
                                .py(px(7.0))
                                .bg(t.bar_bg)
                                .border_b_1()
                                .border_color(t.border)
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(section_title(loc.t("search.history"), t))
                                .when(!history.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .id("btn-history-clear")
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .rounded(px(4.0))
                                            .cursor(CursorStyle::PointingHand)
                                            .bg(t.danger_bg)
                                            .text_size(px(10.0))
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(t.danger)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.clear_search_history(cx);
                                            }))
                                            .child(loc.t("search.history_clear")),
                                    )
                                }),
                        )
                        .child(if history.is_empty() {
                            div()
                                .p(px(12.0))
                                .text_size(px(11.5))
                                .text_color(t.text_muted)
                                .child(loc.t("search.history_empty"))
                                .into_any_element()
                        } else {
                            div()
                                .id("history-popover-list")
                                .max_h(px(290.0))
                                .overflow_y_scroll()
                                .p(px(4.0))
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .children(history.into_iter().enumerate().map(|(idx, q)| {
                                    let q_apply = q.clone();
                                    div()
                                        .id(("hist-item", idx))
                                        .w_full()
                                        .px(px(8.0))
                                        .py(px(5.0))
                                        .rounded(px(5.0))
                                        .cursor(CursorStyle::PointingHand)
                                        .hover(move |s| s.bg(t.card_hover))
                                        .text_size(px(11.5))
                                        .text_color(t.text_primary)
                                        .truncate()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.apply_history_query(q_apply.clone(), window, cx);
                                        }))
                                        .child(q)
                                }))
                                .into_any_element()
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_syntax_help_popover(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.syntax_help_open {
            return None;
        }
        let t = self.theme;
        let loc = self.loc();
        let is_ja = self.settings.language == crate::i18n::Language::Ja;
        let vp_w = f32::from(window.viewport_size().width).max(600.0);
        let card_w = 380.0f32;
        let left_x = (self.settings.left_pane_width + 24.0).min((vp_w - card_w - 12.0).max(12.0));

        let rows: [(&str, &str); 8] = if is_ja {
            [
                ("a b", "AND 検索（両方を含む）"),
                ("a | b / a OR b", "OR 検索（いずれかを含む）"),
                ("-draft", "除外検索（語を含まない）"),
                ("\"exact phrase\"", "フレーズ完全一致"),
                ("ext:pdf,docx", "拡張子フィルタ"),
                ("path:src / dir:rev4", "パス部分一致フィルタ"),
                ("size:>10mb / <500kb", "サイズ条件 (b/kb/mb/gb)"),
                ("modified:7d / 24h / today / >2026-01-01", "更新日時フィルタ"),
            ]
        } else {
            [
                ("a b", "AND search (contains both)"),
                ("a | b / a OR b", "OR search (either clause)"),
                ("-draft", "Exclude term"),
                ("\"exact phrase\"", "Exact phrase match"),
                ("ext:pdf,docx", "Extension filter"),
                ("path:src / dir:rev4", "Path substring filter"),
                ("size:>10mb / <500kb", "File size filter (b/kb/mb/gb)"),
                ("modified:7d / 24h / today / >2026-01-01", "Modified date filter"),
            ]
        };

        Some(
            div()
                .id("syntax-help-backdrop")
                .absolute()
                .inset_0()
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.syntax_help_open = false;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .id("syntax-help-card")
                        .absolute()
                        .left(px(left_x))
                        .top(px(116.0))
                        .w(px(card_w))
                        .rounded(px(8.0))
                        .bg(t.card_bg)
                        .border_1()
                        .border_color(t.border_subtle)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .px(px(10.0))
                                .py(px(7.0))
                                .bg(t.bar_bg)
                                .border_b_1()
                                .border_color(t.border)
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(section_title(loc.t("search.syntax_help_title"), t))
                                .child(toolbar_btn(
                                    "syntax-help-close",
                                    "×",
                                    t,
                                    cx.listener(|this, _, _, cx| {
                                        this.syntax_help_open = false;
                                        cx.notify();
                                    }),
                                )),
                        )
                        .child(
                            div()
                                .p(px(10.0))
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .children(rows.into_iter().map(|(syntax, desc)| {
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.0))
                                        .text_size(px(11.0))
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .px(px(5.0))
                                                .py(px(1.5))
                                                .rounded(px(4.0))
                                                .bg(t.bar_bg)
                                                .border_1()
                                                .border_color(t.border)
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(t.accent)
                                                .child(syntax),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_color(t.text_secondary)
                                                .child(desc),
                                        )
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_splitter(&self, is_left: bool, cx: &mut Context<Self>) -> gpui::AnyElement {
        let t = self.theme;
        let is_dragging = matches!(
            (is_left, self.active_resize),
            (true, Some(ResizeDrag::LeftPane { .. })) | (false, Some(ResizeDrag::RightPane { .. }))
        );
        let id = if is_left {
            "splitter-left"
        } else {
            "splitter-right"
        };

        div()
            .id(id)
            .w(px(5.0))
            .flex_shrink_0()
            .h_full()
            .cursor(CursorStyle::ResizeLeftRight)
            .bg(if is_dragging { t.accent_soft } else { t.bg })
            .hover(move |s| s.bg(t.accent_soft))
            .flex()
            .items_center()
            .justify_center()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    let start_x = f32::from(ev.position.x);
                    this.active_resize = Some(if is_left {
                        ResizeDrag::LeftPane {
                            start_x,
                            start_width: this.settings.left_pane_width,
                        }
                    } else {
                        ResizeDrag::RightPane {
                            start_x,
                            start_width: this.settings.right_pane_width,
                        }
                    });
                    cx.notify();
                }),
            )
            .child(
                div()
                    .w(px(1.0))
                    .h_full()
                    .bg(if is_dragging { t.accent } else { t.border }),
            )
            .into_any_element()
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let loc = self.loc();
        let selected_hit = self.selected_hit().cloned();
        let vp_w = f32::from(window.viewport_size().width);
        self.settings
            .clamp_pane_widths(vp_w, CENTER_PANE_MIN_WIDTH);
        let right_collapsed = self.settings.right_pane_collapsed;
        let right_width = self.settings.right_pane_width;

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
        let uninstall_overlay = self.render_uninstall_modal(cx);
        let context_menu_overlay = self.render_context_menu(window, cx);
        let history_overlay = self.render_history_popover(window, cx);
        let syntax_help_overlay = self.render_syntax_help_popover(window, cx);

        let preview_pane = if right_collapsed {
            None
        } else {
            Some(render_preview_pane(
                selected_hit.as_ref(),
                &self.preview,
                right_width,
                &self.preview_focus_handle,
                t,
                loc,
                |this: &mut Self, _, cx| this.open_selected_file(cx),
                |this: &mut Self, _, cx| this.reveal_selected_in_explorer(cx),
                |this: &mut Self, _, cx| this.copy_selected_path(cx),
                |this: &mut Self, _, cx| this.jump_match_or_pdf_hit(-1, cx),
                |this: &mut Self, _, cx| this.jump_match_or_pdf_hit(1, cx),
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
                |this: &mut Self, page_idx, _, cx| this.jump_pdf_to_page(page_idx, cx),
                |this: &mut Self, zoom, _, cx| this.set_pdf_zoom(zoom, cx),
                |this: &mut Self, ev, _, cx| {
                    if this.preview.apply_pdf_scroll_zoom(
                        ev.delta,
                        ev.modifiers.control,
                        ev.touch_phase,
                    ) {
                        cx.notify();
                    }
                },
                |this: &mut Self, ev, _, cx| {
                    if this.preview.apply_pdf_pinch(ev.delta, ev.phase) {
                        cx.notify();
                    }
                },
                cx,
            ))
        };

        let update_banner = self.render_update_banner(cx);
        let left_splitter = self.render_splitter(true, cx);
        let right_splitter = if right_collapsed {
            None
        } else {
            Some(self.render_splitter(false, cx))
        };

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
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                let Some(drag) = this.active_resize else {
                    return;
                };
                let cur_x = f32::from(ev.position.x);
                let win_w = f32::from(window.viewport_size().width).max(920.0);
                match drag {
                    ResizeDrag::LeftPane {
                        start_x,
                        start_width,
                    } => {
                        let right_used = if this.settings.right_pane_collapsed {
                            5.0
                        } else {
                            this.settings.right_pane_width + 10.0
                        };
                        let max_allowed = (win_w - CENTER_PANE_MIN_WIDTH - right_used)
                            .clamp(MIN_LEFT_PANE_WIDTH, MAX_LEFT_PANE_WIDTH);
                        this.settings.left_pane_width = (start_width + (cur_x - start_x))
                            .clamp(MIN_LEFT_PANE_WIDTH, max_allowed);
                    }
                    ResizeDrag::RightPane {
                        start_x,
                        start_width,
                    } => {
                        let max_allowed =
                            (win_w - CENTER_PANE_MIN_WIDTH - this.settings.left_pane_width - 10.0)
                                .clamp(MIN_RIGHT_PANE_WIDTH, MAX_RIGHT_PANE_WIDTH);
                        this.settings.right_pane_width = (start_width - (cur_x - start_x))
                            .clamp(MIN_RIGHT_PANE_WIDTH, max_allowed);
                    }
                }
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.active_resize.take().is_some() {
                        this.persist_settings();
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.active_resize.take().is_some() {
                        this.persist_settings();
                        cx.notify();
                    }
                }),
            )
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
            .on_action(cx.listener(|this, _: &TogglePreviewPane, _, cx| {
                if !this.is_modal_blocking() {
                    this.toggle_preview_pane(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusLeftPane, window, cx| {
                if !this.is_modal_blocking() {
                    window.focus(&this.left_focus_handle, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &FocusResultsPane, window, cx| {
                if !this.is_modal_blocking() {
                    window.focus(&this.list_focus_handle, cx);
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &FocusPreviewPane, window, cx| {
                if !this.is_modal_blocking() {
                    if this.settings.right_pane_collapsed {
                        this.settings.right_pane_collapsed = false;
                        this.persist_settings();
                    }
                    window.focus(&this.preview_focus_handle, cx);
                    cx.notify();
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
                    this.jump_match_or_pdf_hit(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &JumpPrevMatch, _, cx| {
                if !this.is_modal_blocking() {
                    this.jump_match_or_pdf_hit(-1, cx);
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
            .on_action(cx.listener(|this, _: &PdfZoomIn, _, cx| {
                if !this.is_modal_blocking() {
                    this.zoom_pdf_step(1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &PdfZoomOut, _, cx| {
                if !this.is_modal_blocking() {
                    this.zoom_pdf_step(-1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &PdfZoomReset, _, cx| {
                if !this.is_modal_blocking() {
                    this.reset_pdf_zoom(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &DismissOverlay, window, cx| {
                this.dismiss_top_overlay(window, cx);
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
            // 3. Main 3-Pane Body with drag-resize splitters
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .overflow_hidden()
                    .child(self.render_left_pane(cx))
                    .child(left_splitter)
                    .child(self.render_center_pane(cx))
                    .children(right_splitter)
                    .children(preview_pane),
            )
            // 4. Overlays (all .occlude())
            .children(history_overlay)
            .children(syntax_help_overlay)
            .children(context_menu_overlay)
            .children(palette_overlay)
            .children(settings_overlay)
            .children(uninstall_overlay)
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

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

fn menu_divider(t: Theme) -> impl IntoElement {
    div()
        .my(px(4.0))
        .mx(px(8.0))
        .h(px(1.0))
        .bg(t.border)
}

fn context_menu_item(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    t: Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .w_full()
        .px(px(10.0))
        .py(px(5.5))
        .text_size(px(11.5))
        .text_color(if enabled { t.text_primary } else { t.text_muted })
        .when(enabled, |el| {
            el.cursor(CursorStyle::PointingHand)
                .hover(move |s| s.bg(t.card_hover))
                .on_click(on_click)
        })
        .when(!enabled, |el| el.opacity(0.45))
        .child(label)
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
