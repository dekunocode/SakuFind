use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    AnyElement, CursorStyle, ObjectFit, RenderImage, ScrollStrategy, StyledText,
    UniformListScrollHandle, div, img, prelude::*, px, uniform_list,
};
use image::{RgbaImage, imageops::FilterType};
use smallvec::smallvec;

use crate::core::extract::extract_document;
use crate::core::index_db::DbService;
use crate::core::search::{SearchQuery, find_match_ranges};
use crate::core::types::{FileKind, SearchHit, is_cloud_only_path};
use crate::i18n::Localizer;
use crate::ui::theme::Theme;

/// Right-pane fixed width (228 left + 300 center min + 372 right = 900px <= MIN_WINDOW_WIDTH 920px).
pub const RIGHT_PANE_WIDTH: f32 = 372.0;

/// Number of source lines kept before and after the active match in the preview window (±250 lines).
const WINDOW_RADIUS_LINES: usize = 250;
/// Number of source lines added when expanding earlier/later lines in a large file.
const EXPAND_STEP_LINES: usize = 250;
/// Fixed uniform row height (in px) for GPUI `uniform_list` text preview rows.
const PREVIEW_LINE_HEIGHT: f32 = 21.0;
/// Display-column soft-wrap width for the 372px preview pane (ASCII=1, wide/CJK=2).
const PREVIEW_WRAP_COLS: usize = 44;

const MAX_THUMB_W: u32 = 720;
const MAX_THUMB_H: u32 = 460;
const MAX_PDF_CACHE_ENTRIES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PdfPreviewMode {
    #[default]
    PageImage,
    Text,
}

#[derive(Clone)]
pub struct PdfPageImage {
    pub render_image: Arc<RenderImage>,
    pub width: u32,
    pub height: u32,
    pub page_count: usize,
}

#[derive(Clone, Debug)]
pub struct GlobalMatchLoc {
    /// 0-based source line index in the entire document.
    pub source_line_idx: usize,
    /// 1-based source line number.
    #[allow(dead_code)]
    pub line_no: usize,
    /// 0-based PDF page index inferred from nearest preceding `[P.N]` marker.
    pub pdf_page: usize,
}

#[derive(Clone)]
pub struct PreviewLine {
    /// 1-based source line number (same for wrapped continuation lines).
    #[allow(dead_code)]
    pub line_no: usize,
    /// Preformatted gutter label (`" 12"` on first visual row, `""` on wrapped continuation rows).
    pub line_no_label: String,
    pub text: String,
    /// `(byte_range_in_visual_line, global_match_index)`
    pub highlights: Vec<(Range<usize>, usize)>,
}

#[derive(Clone)]
pub struct PreviewWindow {
    /// 0-based inclusive start source line index.
    pub start_line: usize,
    /// 0-based exclusive end source line index.
    pub end_line: usize,
    /// Soft-wrapped uniform-height visual lines inside `[start_line, end_line)`.
    pub lines: Vec<PreviewLine>,
    /// Global match index -> visual line index inside `lines` (for matches within this window).
    pub match_visual_line: HashMap<usize, usize>,
}

#[derive(Clone)]
pub struct TextPreviewData {
    /// Full document text retained in `Arc` so window recentering/expansion is O(window) without I/O.
    pub full_text: Arc<str>,
    /// Starting byte offset of each 0-based source line in `full_text`.
    pub line_starts: Arc<Vec<usize>>,
    /// All match byte ranges across the entire document (including lines beyond 500).
    pub global_ranges: Arc<Vec<Range<usize>>>,
    /// Line index and PDF page metadata for every global match.
    pub matches: Arc<Vec<GlobalMatchLoc>>,
    /// Currently materialized window of visual lines around the active match.
    pub window: Arc<PreviewWindow>,
    pub is_scanned_pdf: bool,
}

impl TextPreviewData {
    pub fn total_source_lines(&self) -> usize {
        self.line_starts.len()
    }

    /// Re-centers the materialized window around `target_line` (±`WINDOW_RADIUS_LINES`) if
    /// `target_line` is outside the current window. Returns `true` if the window changed.
    pub fn ensure_line_in_window(&mut self, target_line: usize) -> bool {
        let total = self.total_source_lines();
        if total == 0 {
            return false;
        }
        if target_line >= self.window.start_line && target_line < self.window.end_line {
            return false;
        }
        let start = target_line.saturating_sub(WINDOW_RADIUS_LINES);
        let end = (target_line + WINDOW_RADIUS_LINES + 1).min(total);
        self.window = Arc::new(materialize_window(
            &self.full_text,
            &self.line_starts,
            &self.global_ranges,
            start,
            end,
        ));
        true
    }

    pub fn expand_before(&mut self) -> usize {
        if self.window.start_line == 0 {
            return 0;
        }
        let old_len = self.window.lines.len();
        let new_start = self.window.start_line.saturating_sub(EXPAND_STEP_LINES);
        let end = self.window.end_line;
        self.window = Arc::new(materialize_window(
            &self.full_text,
            &self.line_starts,
            &self.global_ranges,
            new_start,
            end,
        ));
        self.window.lines.len().saturating_sub(old_len)
    }

    pub fn expand_after(&mut self) -> bool {
        let total = self.total_source_lines();
        if self.window.end_line >= total {
            return false;
        }
        let start = self.window.start_line;
        let new_end = (self.window.end_line + EXPAND_STEP_LINES).min(total);
        self.window = Arc::new(materialize_window(
            &self.full_text,
            &self.line_starts,
            &self.global_ranges,
            start,
            new_end,
        ));
        true
    }
}

#[derive(Clone)]
pub struct ImagePreviewData {
    pub render_image: Arc<RenderImage>,
    pub width: u32,
    pub height: u32,
    pub format_label: String,
}

#[derive(Clone)]
pub enum PreviewContent {
    Empty,
    Loading,
    Text(TextPreviewData),
    Image(ImagePreviewData),
    Unsupported(String),
}

pub struct PreviewState {
    pub path: Option<PathBuf>,
    pub content: PreviewContent,
    pub active_match: usize,
    pub scroll_handle: UniformListScrollHandle,
    pub pdf_mode: PdfPreviewMode,
    pub pdf_mode_user_override: bool,
    pub pdf_page_index: usize,
    pub pdf_page_count: usize,
    pub pdf_page_image: Option<PdfPageImage>,
    pub pdf_page_loading: bool,
    pub pdf_page_error: Option<String>,
    pdf_cache: Vec<((PathBuf, usize), PdfPageImage)>,
}

impl PreviewState {
    pub fn new() -> Self {
        Self {
            path: None,
            content: PreviewContent::Empty,
            active_match: 0,
            scroll_handle: UniformListScrollHandle::new(),
            pdf_mode: PdfPreviewMode::PageImage,
            pdf_mode_user_override: false,
            pdf_page_index: 0,
            pdf_page_count: 0,
            pdf_page_image: None,
            pdf_page_loading: false,
            pdf_page_error: None,
            pdf_cache: Vec::new(),
        }
    }

    pub fn match_count(&self) -> usize {
        match &self.content {
            PreviewContent::Text(data) => data.matches.len(),
            _ => 0,
        }
    }

    pub fn is_scanned_pdf(&self) -> bool {
        matches!(&self.content, PreviewContent::Text(d) if d.is_scanned_pdf)
    }

    pub fn jump_match(&mut self, delta: isize) {
        let count = self.match_count();
        if count == 0 {
            self.active_match = 0;
            return;
        }
        let next = (self.active_match as isize + delta).rem_euclid(count as isize) as usize;
        self.active_match = next;

        if let PreviewContent::Text(data) = &mut self.content
            && let Some(loc) = data.matches.get(next).cloned()
        {
            data.ensure_line_in_window(loc.source_line_idx);
        }
        self.scroll_to_active_match();
    }

    pub fn scroll_to_active_match(&self) {
        if let PreviewContent::Text(data) = &self.content
            && let Some(&visual_idx) = data.window.match_visual_line.get(&self.active_match)
        {
            self.scroll_handle
                .scroll_to_item_strict(visual_idx, ScrollStrategy::Center);
        }
    }

    pub fn expand_window_before(&mut self) {
        if let PreviewContent::Text(data) = &mut self.content {
            let added = data.expand_before();
            if added > 0 {
                self.scroll_handle
                    .scroll_to_item_strict(added.saturating_sub(1), ScrollStrategy::Top);
            }
        }
    }

    pub fn expand_window_after(&mut self) {
        if let PreviewContent::Text(data) = &mut self.content {
            let _ = data.expand_after();
        }
    }

    pub fn cache_get(&mut self, path: &Path, page_index: usize) -> Option<PdfPageImage> {
        let pos = self
            .pdf_cache
            .iter()
            .position(|((p, idx), _)| p == path && *idx == page_index)?;
        let entry = self.pdf_cache.remove(pos);
        let cloned = entry.1.clone();
        self.pdf_cache.push(entry);
        Some(cloned)
    }

    pub fn cache_put(&mut self, path: PathBuf, page_index: usize, image: PdfPageImage) {
        self.pdf_cache
            .retain(|((p, idx), _)| !(p == &path && *idx == page_index));
        if self.pdf_cache.len() >= MAX_PDF_CACHE_ENTRIES {
            self.pdf_cache.remove(0);
        }
        self.pdf_cache.push(((path, page_index), image));
    }

    pub fn clear_pdf_cache(&mut self) {
        self.pdf_cache.clear();
    }

    /// Detects the 0-based PDF page index of the first highlighted match (`[P.N]` marker), if any.
    pub fn first_match_pdf_page(&self) -> usize {
        let PreviewContent::Text(data) = &self.content else {
            return 0;
        };
        data.matches.first().map_or(0, |m| m.pdf_page)
    }
}

/// Converts an `RgbaImage` into a GPUI `RenderImage` with BGRA channel ordering.
pub fn rgba_to_render_image(src: &RgbaImage) -> Arc<RenderImage> {
    let (w, h) = src.dimensions();
    let mut bgra = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px_rgba in src.pixels() {
        bgra.push(px_rgba[2]);
        bgra.push(px_rgba[1]);
        bgra.push(px_rgba[0]);
        bgra.push(px_rgba[3]);
    }
    bgra_to_render_image(bgra, w, h)
}

/// Wraps already-BGRA pixels (such as PDFium `PdfBitmapFormat::BGRA` with `set_reverse_byte_order(false)`)
/// directly into a GPUI `RenderImage`.
pub fn bgra_to_render_image(bgra: Vec<u8>, width: u32, height: u32) -> Arc<RenderImage> {
    let frame_img =
        RgbaImage::from_raw(width, height, bgra).expect("BGRA buffer size matches dimensions");
    Arc::new(RenderImage::new(smallvec![image::Frame::new(frame_img)]))
}

/// Loads preview data off the UI thread via the resident read-only `DbService`, respecting `cancel`
/// at each phase and avoiding OneDrive cloud-only file hydration.
pub fn load_preview_blocking(
    path: &Path,
    kind: FileKind,
    db_service: &DbService,
    query: &SearchQuery,
    cloud_skip_msg: &str,
    cancel: &Arc<AtomicBool>,
) -> Option<PreviewContent> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if kind == FileKind::Image && matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "bmp") {
        if is_cloud_only_path(path) {
            return Some(PreviewContent::Unsupported(cloud_skip_msg.to_string()));
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        return Some(match image::open(path) {
            Ok(dyn_img) => {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let (orig_w, orig_h) = (dyn_img.width(), dyn_img.height());
                let resized = if orig_w > MAX_THUMB_W || orig_h > MAX_THUMB_H {
                    dyn_img.resize(MAX_THUMB_W, MAX_THUMB_H, FilterType::Triangle)
                } else {
                    dyn_img
                };
                let rgba = resized.to_rgba8();
                PreviewContent::Image(ImagePreviewData {
                    render_image: rgba_to_render_image(&rgba),
                    width: orig_w,
                    height: orig_h,
                    format_label: ext.to_ascii_uppercase(),
                })
            }
            Err(e) => PreviewContent::Unsupported(format!("Image decode error: {e}")),
        });
    }

    let cached = db_service.get_cached_content_blocking(path.to_path_buf(), Arc::clone(cancel));
    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    let (text, is_scanned_pdf) = if let Some((cached_text, scanned)) = cached
        && (!cached_text.is_empty() || scanned)
    {
        (cached_text, scanned)
    } else if kind.is_content_indexable() || matches!(ext.as_str(), "svg" | "dxf") {
        if is_cloud_only_path(path) {
            return Some(PreviewContent::Unsupported(cloud_skip_msg.to_string()));
        }
        match extract_document(path) {
            Ok(doc) => (doc.text, doc.is_scanned_pdf),
            Err(e) => return Some(PreviewContent::Unsupported(e)),
        }
    } else {
        return Some(PreviewContent::Unsupported(String::new()));
    };

    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    Some(PreviewContent::Text(build_text_preview(
        &text,
        is_scanned_pdf,
        query,
    )))
}

/// Builds a match-indexed `TextPreviewData` over the ENTIRE document (no 500-line truncation)
/// and materializes an initial ±250-line window centered on the first match (or file start).
pub fn build_text_preview(
    text: &str,
    is_scanned_pdf: bool,
    query: &SearchQuery,
) -> TextPreviewData {
    if is_scanned_pdf {
        return TextPreviewData {
            full_text: Arc::from(""),
            line_starts: Arc::new(Vec::new()),
            global_ranges: Arc::new(Vec::new()),
            matches: Arc::new(Vec::new()),
            window: Arc::new(PreviewWindow {
                start_line: 0,
                end_line: 0,
                lines: Vec::new(),
                match_visual_line: HashMap::new(),
            }),
            is_scanned_pdf: true,
        };
    }

    let line_starts = compute_line_starts(text);
    let total_lines = line_starts.len();
    let global_ranges = find_match_ranges(text, query);

    // Precompute PDF `[P.N]` page markers (source_line_idx, 0-based page) across entire doc
    let page_markers = collect_pdf_page_markers(text, &line_starts);

    let matches: Vec<GlobalMatchLoc> = global_ranges
        .iter()
        .map(|r| {
            let src_line = line_starts
                .partition_point(|&s| s <= r.start)
                .saturating_sub(1);
            let pdf_page = page_markers
                .partition_point(|&(marker_line, _)| marker_line <= src_line)
                .checked_sub(1)
                .map_or(0, |idx| page_markers[idx].1);
            GlobalMatchLoc {
                source_line_idx: src_line,
                line_no: src_line + 1,
                pdf_page,
            }
        })
        .collect();

    let (win_start, win_end) = if let Some(first_match) = matches.first() {
        let start = first_match.source_line_idx.saturating_sub(WINDOW_RADIUS_LINES);
        let end = (first_match.source_line_idx + WINDOW_RADIUS_LINES + 1).min(total_lines);
        (start, end)
    } else {
        (0, (WINDOW_RADIUS_LINES * 2).min(total_lines))
    };

    let window = materialize_window(text, &line_starts, &global_ranges, win_start, win_end);

    TextPreviewData {
        full_text: Arc::from(text),
        line_starts: Arc::new(line_starts),
        global_ranges: Arc::new(global_ranges),
        matches: Arc::new(matches),
        window: Arc::new(window),
        is_scanned_pdf: false,
    }
}

fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(idx + 1);
        }
    }
    starts
}

fn source_line_slice<'a>(text: &'a str, line_starts: &[usize], line_idx: usize) -> (usize, &'a str) {
    let start = line_starts[line_idx];
    let raw_end = line_starts
        .get(line_idx + 1)
        .map_or(text.len(), |&next| next.saturating_sub(1));
    let end = raw_end.max(start).min(text.len());
    (start, &text[start..end])
}

fn collect_pdf_page_markers(text: &str, line_starts: &[usize]) -> Vec<(usize, usize)> {
    let mut markers = Vec::new();
    for line_idx in 0..line_starts.len() {
        let (_, line) = source_line_slice(text, line_starts, line_idx);
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("[P.").and_then(|s| s.strip_suffix(']'))
            && let Ok(p) = rest.parse::<usize>()
            && p >= 1
        {
            markers.push((line_idx, p - 1));
        }
    }
    markers
}

/// Materializes uniform-height visual lines for `start_line..end_line`, soft-wrapping overly long
/// lines so GPUI `uniform_list` never clips or overlaps wrapped lines while preserving exact
/// highlight byte offsets and active match indices.
fn materialize_window(
    text: &str,
    line_starts: &[usize],
    global_ranges: &[Range<usize>],
    start_line: usize,
    end_line: usize,
) -> PreviewWindow {
    let total_lines = line_starts.len();
    let clamped_start = start_line.min(total_lines);
    let clamped_end = end_line.min(total_lines).max(clamped_start);

    let mut lines = Vec::with_capacity(clamped_end.saturating_sub(clamped_start));
    let mut match_visual_line: HashMap<usize, usize> = HashMap::new();

    if clamped_start >= clamped_end {
        return PreviewWindow {
            start_line: clamped_start,
            end_line: clamped_end,
            lines,
            match_visual_line,
        };
    }

    let first_byte = line_starts[clamped_start];
    let mut range_cursor = global_ranges.partition_point(|r| r.end <= first_byte);

    for line_idx in clamped_start..clamped_end {
        let line_no = line_idx + 1;
        let (line_start, raw_line) = source_line_slice(text, line_starts, line_idx);
        let line_len = raw_line.len();
        let line_end = line_start + line_len;

        while range_cursor < global_ranges.len() && global_ranges[range_cursor].end <= line_start {
            range_cursor += 1;
        }

        let mut line_highlights: Vec<(Range<usize>, usize)> = Vec::new();
        let mut scan = range_cursor;
        while scan < global_ranges.len() && global_ranges[scan].start < line_end {
            let r = &global_ranges[scan];
            let local_start = r.start.saturating_sub(line_start).min(line_len);
            let local_end = r.end.saturating_sub(line_start).min(line_len);
            if local_start < local_end
                && raw_line.is_char_boundary(local_start)
                && raw_line.is_char_boundary(local_end)
            {
                line_highlights.push((local_start..local_end, scan));
            }
            if r.end <= line_end {
                scan += 1;
            } else {
                break;
            }
        }

        // Soft-wrap into visual chunks fitting within PREVIEW_WRAP_COLS display columns
        let chunks = split_visual_chunks(raw_line, PREVIEW_WRAP_COLS);
        for (chunk_idx, chunk_range) in chunks.into_iter().enumerate() {
            let visual_idx = lines.len();
            let chunk_str = &raw_line[chunk_range.clone()];
            let mut chunk_hl = Vec::new();

            for (hl_range, match_idx) in &line_highlights {
                if hl_range.end <= chunk_range.start || hl_range.start >= chunk_range.end {
                    continue;
                }
                let s = hl_range.start.max(chunk_range.start) - chunk_range.start;
                let e = hl_range.end.min(chunk_range.end) - chunk_range.start;
                if s < e && chunk_str.is_char_boundary(s) && chunk_str.is_char_boundary(e) {
                    chunk_hl.push((s..e, *match_idx));
                    match_visual_line.entry(*match_idx).or_insert(visual_idx);
                }
            }

            let line_no_label = if chunk_idx == 0 {
                format!("{line_no:>4}")
            } else {
                String::new()
            };

            lines.push(PreviewLine {
                line_no,
                line_no_label,
                text: chunk_str.to_string(),
                highlights: chunk_hl,
            });
        }
    }

    PreviewWindow {
        start_line: clamped_start,
        end_line: clamped_end,
        lines,
        match_visual_line,
    }
}

/// Splits `line` into UTF-8 byte ranges whose approximate display column width does not exceed `max_cols`.
fn split_visual_chunks(line: &str, max_cols: usize) -> Vec<Range<usize>> {
    if line.is_empty() {
        return std::iter::once(0..0).collect();
    }
    let mut chunks = Vec::new();
    let mut chunk_start = 0usize;
    let mut cols = 0usize;

    for (byte_idx, ch) in line.char_indices() {
        let w = if ch.is_ascii() { 1 } else { 2 };
        if cols > 0 && cols + w > max_cols {
            chunks.push(chunk_start..byte_idx);
            chunk_start = byte_idx;
            cols = w;
        } else {
            cols += w;
        }
    }
    chunks.push(chunk_start..line.len());
    chunks
}

#[allow(clippy::too_many_arguments)]
pub fn render_preview_pane<V: 'static>(
    selected: Option<&SearchHit>,
    preview: &PreviewState,
    t: Theme,
    loc: Localizer,
    on_open: impl Fn(&mut V, &mut gpui::Window, &mut gpui::Context<V>) + 'static,
    on_explorer: impl Fn(&mut V, &mut gpui::Window, &mut gpui::Context<V>) + 'static,
    on_copy_path: impl Fn(&mut V, &mut gpui::Window, &mut gpui::Context<V>) + 'static,
    on_prev_hit: impl Fn(&mut V, &mut gpui::Window, &mut gpui::Context<V>) + 'static,
    on_next_hit: impl Fn(&mut V, &mut gpui::Window, &mut gpui::Context<V>) + 'static,
    on_expand_before: impl Fn(&mut V, &mut gpui::Window, &mut gpui::Context<V>) + 'static,
    on_expand_after: impl Fn(&mut V, &mut gpui::Window, &mut gpui::Context<V>) + 'static,
    on_pdf_mode: impl Fn(&mut V, PdfPreviewMode, &mut gpui::Window, &mut gpui::Context<V>)
    + Copy
    + 'static,
    on_pdf_prev_page: impl Fn(&mut V, &mut gpui::Window, &mut gpui::Context<V>) + 'static,
    on_pdf_next_page: impl Fn(&mut V, &mut gpui::Window, &mut gpui::Context<V>) + 'static,
    cx: &mut gpui::Context<V>,
) -> AnyElement {
    let Some(hit) = selected else {
        return div()
            .w(px(RIGHT_PANE_WIDTH))
            .flex_shrink_0()
            .h_full()
            .bg(t.panel_bg)
            .border_l_1()
            .border_color(t.border)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(14.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(t.text_secondary)
                    .child(loc.t("preview.empty_title")),
            )
            .child(
                div()
                    .max_w(px(280.0))
                    .text_size(px(11.5))
                    .text_color(t.text_muted)
                    .child(loc.t("preview.empty_hint")),
            )
            .into_any_element();
    };

    let is_pdf = hit.kind == FileKind::Pdf;
    let kind_color = t.kind_color(hit.kind);
    let match_count = preview.match_count();
    let active_match = preview.active_match;
    let show_pdf_image = is_pdf && preview.pdf_mode == PdfPreviewMode::PageImage;
    let is_scanned = preview.is_scanned_pdf() || hit.is_scanned_pdf;

    // Window metadata for large-file partial window banner
    let window_banner_info: Option<(usize, usize, usize)> = if !show_pdf_image
        && let PreviewContent::Text(data) = &preview.content
        && !data.is_scanned_pdf
        && (data.window.start_line > 0 || data.window.end_line < data.total_source_lines())
    {
        Some((
            data.window.start_line + 1,
            data.window.end_line,
            data.total_source_lines(),
        ))
    } else {
        None
    };

    let body: AnyElement = if show_pdf_image {
        render_pdf_page_body(preview, is_scanned, t, loc)
    } else {
        match &preview.content {
            PreviewContent::Empty | PreviewContent::Loading => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .text_color(t.text_muted)
                .child(loc.t("preview.loading"))
                .into_any_element(),

            PreviewContent::Unsupported(msg) => div()
                .flex_1()
                .p(px(16.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(t.text_secondary)
                        .child(loc.t("preview.no_text_body")),
                )
                .when(!msg.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(px(11.0))
                            .text_color(t.text_muted)
                            .child(msg.clone()),
                    )
                })
                .into_any_element(),

            PreviewContent::Image(img_data) => div()
                .flex_1()
                .min_h_0()
                .p(px(12.0))
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(
                    div()
                        .flex_1()
                        .min_h(px(180.0))
                        .w_full()
                        .rounded(px(8.0))
                        .bg(t.bg)
                        .border_1()
                        .border_color(t.border)
                        .p(px(8.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .overflow_hidden()
                        .child(
                            img(img_data.render_image.clone())
                                .w_full()
                                .h_full()
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .child(
                    div()
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded(px(6.0))
                        .bg(t.card_bg)
                        .border_1()
                        .border_color(t.border)
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(11.0))
                        .text_color(t.text_secondary)
                        .child(loc.t("preview.image_meta"))
                        .child(format!(
                            "{} × {} px · {} · {}",
                            img_data.width,
                            img_data.height,
                            img_data.format_label,
                            hit.size_display
                        )),
                )
                .into_any_element(),

            PreviewContent::Text(data) if data.is_scanned_pdf => div()
                .flex_1()
                .p(px(16.0))
                .child(
                    div()
                        .p(px(14.0))
                        .rounded(px(8.0))
                        .bg(t.warning_bg)
                        .border_1()
                        .border_color(t.warning_border)
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(t.warning)
                                .child(loc.t("preview.scanned_pdf_banner")),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .text_color(t.text_secondary)
                                .child(loc.t("preview.scanned_pdf_hint")),
                        ),
                )
                .into_any_element(),

            PreviewContent::Text(data) => {
                let scroll = preview.scroll_handle.clone();
                let window_arc = Arc::clone(&data.window);
                let line_count = window_arc.lines.len();
                let active_visual_line = window_arc.match_visual_line.get(&active_match).copied();

                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .px(px(8.0))
                    .py(px(6.0))
                    .child(
                        uniform_list(
                            "preview-text-uniform-list",
                            line_count,
                            move |range: Range<usize>, _window, _cx| {
                                range
                                    .filter_map(|idx| {
                                        let line = window_arc.lines.get(idx)?;
                                        let is_active_line = active_visual_line == Some(idx);
                                        let styled = build_highlighted_styled_text(
                                            &line.text,
                                            &line.highlights,
                                            active_match,
                                            t,
                                        );
                                        Some(
                                            div()
                                                .id(("pv-line", idx))
                                                .w_full()
                                                .h(px(PREVIEW_LINE_HEIGHT))
                                                .px(px(6.0))
                                                .rounded(px(3.0))
                                                .when(is_active_line, |el| el.bg(t.accent_soft))
                                                .flex()
                                                .items_center()
                                                .gap(px(8.0))
                                                .overflow_hidden()
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .w(px(38.0))
                                                        .text_size(px(10.5))
                                                        .text_color(t.text_muted)
                                                        .child(line.line_no_label.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .text_size(px(12.0))
                                                        .line_height(px(18.0))
                                                        .text_color(t.text_primary)
                                                        .child(styled),
                                                ),
                                        )
                                    })
                                    .collect()
                            },
                        )
                        .track_scroll(&scroll)
                        .h_full()
                        .w_full(),
                    )
                    .into_any_element()
            }
        }
    };

    let page_count = preview.pdf_page_count;
    let cur_page = if page_count > 0 {
        (preview.pdf_page_index + 1).min(page_count)
    } else {
        0
    };
    let can_prev = preview.pdf_page_index > 0;
    let can_next = page_count > 0 && preview.pdf_page_index + 1 < page_count;

    div()
        .w(px(RIGHT_PANE_WIDTH))
        .flex_shrink_0()
        .h_full()
        .bg(t.panel_bg)
        .border_l_1()
        .border_color(t.border)
        .flex()
        .flex_col()
        .overflow_hidden()
        // Header: File info + preformatted metadata
        .child(
            div()
                .w_full()
                .px(px(12.0))
                .py(px(9.0))
                .bg(t.bar_bg)
                .border_b_1()
                .border_color(t.border)
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(
                    div()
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
                                .text_size(px(10.0))
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(kind_color)
                                .child(hit.kind.badge_label()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(13.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(t.text_primary)
                                .truncate()
                                .child(hit.filename.clone()),
                        ),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(t.text_muted)
                        .truncate()
                        .child(hit.path.to_string_lossy().to_string()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .text_size(px(10.5))
                        .text_color(t.text_secondary)
                        .child(hit.size_display.clone())
                        .child(hit.mtime_display.clone()),
                ),
        )
        // Quick action bar
        .child(
            div()
                .w_full()
                .px(px(10.0))
                .py(px(6.0))
                .bg(t.panel_bg)
                .border_b_1()
                .border_color(t.border)
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(action_btn(
                    "pv-open",
                    loc.t("preview.open"),
                    true,
                    true,
                    t,
                    cx.listener(move |this, _, window, cx| on_open(this, window, cx)),
                ))
                .child(action_btn(
                    "pv-explorer",
                    loc.t("preview.explorer"),
                    false,
                    true,
                    t,
                    cx.listener(move |this, _, window, cx| on_explorer(this, window, cx)),
                ))
                .child(action_btn(
                    "pv-copy",
                    loc.t("preview.copy_path"),
                    false,
                    true,
                    t,
                    cx.listener(move |this, _, window, cx| on_copy_path(this, window, cx)),
                )),
        )
        // PDF Preview Mode Tabs (Page Image / Text) + Page Navigation (P.x / N)
        .when(is_pdf, |el| {
            el.child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(5.0))
                    .bg(t.bar_bg)
                    .border_b_1()
                    .border_color(t.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(tab_btn(
                                "pv-pdf-tab-image",
                                loc.t("preview.tab_page_image"),
                                preview.pdf_mode == PdfPreviewMode::PageImage,
                                t,
                                cx.listener(move |this, _, window, cx| {
                                    on_pdf_mode(this, PdfPreviewMode::PageImage, window, cx);
                                }),
                            ))
                            .child(tab_btn(
                                "pv-pdf-tab-text",
                                loc.t("preview.tab_text"),
                                preview.pdf_mode == PdfPreviewMode::Text,
                                t,
                                cx.listener(move |this, _, window, cx| {
                                    on_pdf_mode(this, PdfPreviewMode::Text, window, cx);
                                }),
                            )),
                    )
                    .when(show_pdf_image, |bar| {
                        bar.child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .child(action_btn(
                                    "pv-pdf-prev",
                                    loc.t("preview.pdf_prev_page"),
                                    false,
                                    can_prev,
                                    t,
                                    cx.listener(move |this, _, window, cx| {
                                        if can_prev {
                                            on_pdf_prev_page(this, window, cx);
                                        }
                                    }),
                                ))
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px(px(5.0))
                                        .text_size(px(11.0))
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(t.text_primary)
                                        .child(if page_count > 0 {
                                            format!("P.{cur_page} / {page_count}")
                                        } else {
                                            "P.- / -".to_string()
                                        }),
                                )
                                .child(action_btn(
                                    "pv-pdf-next",
                                    loc.t("preview.pdf_next_page"),
                                    false,
                                    can_next,
                                    t,
                                    cx.listener(move |this, _, window, cx| {
                                        if can_next {
                                            on_pdf_next_page(this, window, cx);
                                        }
                                    }),
                                )),
                        )
                    }),
            )
        })
        // Match navigation bar (when viewing Text and hits exist)
        .when(!show_pdf_image && match_count > 0, |el| {
            let current_display = (active_match + 1).min(match_count);
            el.child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(5.0))
                    .bg(t.card_bg)
                    .border_b_1()
                    .border_color(t.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(t.accent)
                            .child(format!(
                                "{current_display} / {match_count} {}",
                                loc.t("preview.match_hits")
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(action_btn(
                                "pv-prev-hit",
                                loc.t("preview.prev_hit"),
                                false,
                                true,
                                t,
                                cx.listener(move |this, _, window, cx| on_prev_hit(this, window, cx)),
                            ))
                            .child(action_btn(
                                "pv-next-hit",
                                loc.t("preview.next_hit"),
                                false,
                                true,
                                t,
                                cx.listener(move |this, _, window, cx| on_next_hit(this, window, cx)),
                            )),
                    ),
            )
        })
        // Large-file window indicator & expand controls (when showing a slice of a >500-line file)
        .when_some(window_banner_info, |el, (start_ln, end_ln, total_ln)| {
            let can_before = start_ln > 1;
            let can_after = end_ln < total_ln;
            el.child(
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(4.0))
                    .bg(t.bar_bg)
                    .border_b_1()
                    .border_color(t.border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(t.text_muted)
                            .child(format!("L.{start_ln}–{end_ln} / {total_ln}")),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(action_btn(
                                "pv-expand-before",
                                loc.t("preview.expand_prev"),
                                false,
                                can_before,
                                t,
                                cx.listener(move |this, _, window, cx| {
                                    if can_before {
                                        on_expand_before(this, window, cx);
                                    }
                                }),
                            ))
                            .child(action_btn(
                                "pv-expand-after",
                                loc.t("preview.expand_next"),
                                false,
                                can_after,
                                t,
                                cx.listener(move |this, _, window, cx| {
                                    if can_after {
                                        on_expand_after(this, window, cx);
                                    }
                                }),
                            )),
                    ),
            )
        })
        // Body
        .child(body)
        .into_any_element()
}

fn render_pdf_page_body(
    preview: &PreviewState,
    is_scanned: bool,
    t: Theme,
    loc: Localizer,
) -> AnyElement {
    div()
        .flex_1()
        .min_h_0()
        .p(px(10.0))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .when(is_scanned, |el| {
            el.child(
                div()
                    .flex_shrink_0()
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(5.0))
                    .bg(t.warning_bg)
                    .border_1()
                    .border_color(t.warning_border)
                    .text_size(px(10.5))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(t.warning)
                    .child(loc.t("preview.scanned_pdf_badge")),
            )
        })
        .child(if let Some(err) = &preview.pdf_page_error {
            div()
                .flex_1()
                .p(px(12.0))
                .rounded(px(7.0))
                .bg(t.danger_bg)
                .text_size(px(11.5))
                .text_color(t.danger)
                .child(err.clone())
                .into_any_element()
        } else if let Some(page_img) = &preview.pdf_page_image {
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_h(px(160.0))
                        .w_full()
                        .rounded(px(7.0))
                        .bg(t.bg)
                        .border_1()
                        .border_color(t.border)
                        .p(px(6.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .overflow_hidden()
                        .child(
                            img(page_img.render_image.clone())
                                .w_full()
                                .h_full()
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(5.0))
                        .bg(t.card_bg)
                        .border_1()
                        .border_color(t.border)
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(10.5))
                        .text_color(t.text_secondary)
                        .child(format!(
                            "P.{} / {}",
                            (preview.pdf_page_index + 1).min(page_img.page_count),
                            page_img.page_count
                        ))
                        .child(if preview.pdf_page_loading {
                            loc.t("preview.pdf_rendering").to_string()
                        } else {
                            format!("{} × {} px · PDFium", page_img.width, page_img.height)
                        }),
                )
                .into_any_element()
        } else {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .text_color(t.text_muted)
                .child(loc.t("preview.pdf_rendering"))
                .into_any_element()
        })
        .into_any_element()
}

fn tab_btn(
    id: &'static str,
    label: &'static str,
    active: bool,
    t: Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .px(px(8.0))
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

fn action_btn(
    id: &'static str,
    label: &'static str,
    primary: bool,
    enabled: bool,
    t: Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .px(px(7.0))
        .py(px(3.5))
        .rounded(px(5.0))
        .bg(if primary { t.accent } else { t.card_bg })
        .border_1()
        .border_color(if primary { t.accent } else { t.border_subtle })
        .when(enabled, |el| {
            el.cursor(CursorStyle::PointingHand)
                .hover(move |s| {
                    s.bg(if primary {
                        t.accent_hover
                    } else {
                        t.card_hover
                    })
                })
                .on_click(on_click)
        })
        .when(!enabled, |el| el.opacity(0.4))
        .text_size(px(10.5))
        .font_weight(if primary {
            gpui::FontWeight::SEMIBOLD
        } else {
            gpui::FontWeight::MEDIUM
        })
        .text_color(if primary {
            t.accent_text
        } else {
            t.text_primary
        })
        .child(label)
}

fn build_highlighted_styled_text(
    line: &str,
    highlights: &[(Range<usize>, usize)],
    active_match: usize,
    t: Theme,
) -> StyledText {
    if line.is_empty() {
        return StyledText::new(" ");
    }
    if highlights.is_empty() {
        return StyledText::new(line.to_string());
    }

    let mut runs: Vec<(Range<usize>, gpui::HighlightStyle)> = Vec::new();
    for (range, match_idx) in highlights {
        let is_active = *match_idx == active_match;
        let style = gpui::HighlightStyle {
            color: Some(if is_active {
                t.highlight_active_text
            } else {
                t.highlight_text
            }),
            background_color: Some(if is_active {
                t.highlight_active_bg
            } else {
                t.highlight_bg
            }),
            font_weight: Some(gpui::FontWeight::BOLD),
            ..Default::default()
        };
        runs.push((range.clone(), style));
    }
    StyledText::new(line.to_string()).with_highlights(runs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::search::parse_query;
    use crate::core::types::{DateFilter, SearchScope, SizeFilter};

    #[test]
    fn builds_line_highlights_and_wraps_f3_navigation() {
        let q = parse_query(
            "電源",
            false,
            SearchScope::All,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();
        let data = build_text_preview(
            "[P.1]\n1行目 テスト\n[P.2]\n2行目 電源回路\n3行目 電源とノイズ対策",
            false,
            &q,
        );
        assert_eq!(data.window.lines.len(), 5);
        assert_eq!(data.matches.len(), 2);
        assert_eq!(data.matches[0].source_line_idx, 3);
        assert_eq!(data.matches[1].source_line_idx, 4);

        let mut st = PreviewState::new();
        st.content = PreviewContent::Text(data);
        assert_eq!(st.match_count(), 2);
        assert_eq!(st.first_match_pdf_page(), 1); // [P.2] -> 0-based index 1
        st.jump_match(1);
        assert_eq!(st.active_match, 1);
        st.jump_match(1);
        assert_eq!(st.active_match, 0);
        st.jump_match(-1);
        assert_eq!(st.active_match, 1);
    }

    #[test]
    fn large_file_over_500_lines_windows_around_late_matches_and_recenters_on_f3() {
        let mut lines = Vec::with_capacity(1200);
        for i in 1..=1200 {
            if i == 15 {
                lines.push(format!("line {i}: early TARGET_HIT marker"));
            } else if i == 950 {
                lines.push(format!("line {i}: deep TARGET_HIT after 500 lines"));
            } else {
                lines.push(format!("line {i}: normal filler text"));
            }
        }
        let doc = lines.join("\n");
        let q = parse_query(
            "TARGET_HIT",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();

        let data = build_text_preview(&doc, false, &q);
        assert_eq!(data.total_source_lines(), 1200);
        assert_eq!(data.matches.len(), 2);
        assert_eq!(data.matches[0].line_no, 15);
        assert_eq!(data.matches[1].line_no, 950);
        // Initial window centers around first match (line 15)
        assert_eq!(data.window.start_line, 0);
        assert!(data.window.match_visual_line.contains_key(&0));
        assert!(!data.window.match_visual_line.contains_key(&1));

        // Pressing F3 jumps to match #2 (line 950) and automatically re-centers window around line 950
        let mut st = PreviewState::new();
        st.content = PreviewContent::Text(data);
        st.jump_match(1);
        assert_eq!(st.active_match, 1);
        if let PreviewContent::Text(d) = &st.content {
            assert!(d.window.start_line <= 949 && 949 < d.window.end_line);
            assert!(d.window.match_visual_line.contains_key(&1));
            let vis_idx = d.window.match_visual_line[&1];
            assert_eq!(d.window.lines[vis_idx].line_no, 950);
            assert!(d.window.lines[vis_idx].text.contains("deep TARGET_HIT"));
        } else {
            panic!("expected Text preview");
        }

        // Expanding window before & after works cleanly
        st.expand_window_before();
        st.expand_window_after();
        if let PreviewContent::Text(d) = &st.content {
            assert!(d.window.start_line < 949 - WINDOW_RADIUS_LINES);
            assert_eq!(d.window.end_line, 1200);
        }
    }

    #[test]
    fn large_file_with_only_late_match_opens_directly_at_line_750() {
        let mut lines = Vec::with_capacity(1000);
        for i in 1..=1000 {
            if i == 750 {
                lines.push("750行目: 後半の重要キーワード発見".to_string());
            } else {
                lines.push(format!("{i}行目: ダミーログ出力"));
            }
        }
        let doc = lines.join("\n");
        let q = parse_query(
            "重要キーワード",
            false,
            SearchScope::Content,
            FileKind::All,
            DateFilter::Any,
            SizeFilter::Any,
            "",
        )
        .unwrap();

        let data = build_text_preview(&doc, false, &q);
        assert_eq!(data.matches.len(), 1);
        assert_eq!(data.matches[0].line_no, 750);
        assert!(data.window.start_line <= 749 && 749 < data.window.end_line);
        let vis = data.window.match_visual_line[&0];
        assert_eq!(data.window.lines[vis].line_no, 750);
    }
}
