use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AnyElement, CursorStyle, ObjectFit, RenderImage, ScrollHandle, StyledText, div, img,
    prelude::*, px,
};
use image::{RgbaImage, imageops::FilterType};
use smallvec::smallvec;

use crate::core::extract::extract_document;
use crate::core::index_db::IndexDb;
use crate::core::search::{SearchQuery, find_match_ranges};
use crate::core::types::{FileKind, SearchHit, format_mtime, format_size};
use crate::i18n::Localizer;
use crate::ui::theme::Theme;

/// Cap rendered lines in preview to keep GPUI text shaping instantaneous even on large logs.
const MAX_PREVIEW_LINES: usize = 500;
const MAX_THUMB_W: u32 = 720;
const MAX_THUMB_H: u32 = 460;

#[derive(Clone)]
pub struct TextPreviewData {
    pub lines: Vec<PreviewLine>,
    pub match_line_indices: Vec<usize>,
    pub is_scanned_pdf: bool,
}

#[derive(Clone)]
pub struct PreviewLine {
    pub line_no: usize,
    pub text: String,
    /// `(byte_range_in_line, global_match_index)`
    pub highlights: Vec<(Range<usize>, usize)>,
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
    pub scroll_handle: ScrollHandle,
}

impl PreviewState {
    pub fn new() -> Self {
        Self {
            path: None,
            content: PreviewContent::Empty,
            active_match: 0,
            scroll_handle: ScrollHandle::new(),
        }
    }

    pub fn match_count(&self) -> usize {
        match &self.content {
            PreviewContent::Text(data) => data.match_line_indices.len(),
            _ => 0,
        }
    }

    pub fn jump_match(&mut self, delta: isize) {
        let count = self.match_count();
        if count == 0 {
            self.active_match = 0;
            return;
        }
        let next = (self.active_match as isize + delta).rem_euclid(count as isize) as usize;
        self.active_match = next;
        self.scroll_to_active_match();
    }

    pub fn scroll_to_active_match(&self) {
        if let PreviewContent::Text(data) = &self.content
            && let Some(&line_idx) = data.match_line_indices.get(self.active_match)
        {
            self.scroll_handle.scroll_to_item(line_idx.saturating_sub(3));
        }
    }
}

/// Converts an `RgbaImage` into a GPUI `RenderImage` with BGRA channel ordering
/// (required by GPUI Windows Direct3D backend per `gpui-windows-dev`).
pub fn rgba_to_render_image(src: &RgbaImage) -> Arc<RenderImage> {
    let (w, h) = src.dimensions();
    let mut bgra = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px_rgba in src.pixels() {
        bgra.push(px_rgba[2]);
        bgra.push(px_rgba[1]);
        bgra.push(px_rgba[0]);
        bgra.push(px_rgba[3]);
    }
    let frame_img = RgbaImage::from_raw(w, h, bgra).expect("BGRA buffer size matches dimensions");
    Arc::new(RenderImage::new(smallvec![image::Frame::new(frame_img)]))
}

/// Loads preview data off the UI thread (reads SQLite cache first, falls back to direct extraction,
/// or decodes raster images into BGRA `RenderImage`).
pub fn load_preview_blocking(
    path: &Path,
    kind: FileKind,
    db_path: &Path,
    query: &SearchQuery,
) -> PreviewContent {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    if kind == FileKind::Image && matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "bmp") {
        match image::open(path) {
            Ok(dyn_img) => {
                let (orig_w, orig_h) = (dyn_img.width(), dyn_img.height());
                let resized = if orig_w > MAX_THUMB_W || orig_h > MAX_THUMB_H {
                    dyn_img.resize(MAX_THUMB_W, MAX_THUMB_H, FilterType::Triangle)
                } else {
                    dyn_img
                };
                let rgba = resized.to_rgba8();
                return PreviewContent::Image(ImagePreviewData {
                    render_image: rgba_to_render_image(&rgba),
                    width: orig_w,
                    height: orig_h,
                    format_label: ext.to_ascii_uppercase(),
                });
            }
            Err(e) => {
                return PreviewContent::Unsupported(format!("Image decode error: {e}"));
            }
        }
    }

    // Try cached extracted content first
    let cached = IndexDb::open(db_path)
        .ok()
        .and_then(|db| db.get_cached_content(path));

    let (text, is_scanned_pdf) = if let Some((cached_text, scanned)) = cached
        && (!cached_text.is_empty() || scanned)
    {
        (cached_text, scanned)
    } else if kind.is_content_indexable() || matches!(ext.as_str(), "svg" | "dxf") {
        match extract_document(path) {
            Ok(doc) => (doc.text, doc.is_scanned_pdf),
            Err(e) => return PreviewContent::Unsupported(e),
        }
    } else {
        return PreviewContent::Unsupported(String::new());
    };

    PreviewContent::Text(build_text_preview(&text, is_scanned_pdf, query))
}

pub fn build_text_preview(
    text: &str,
    is_scanned_pdf: bool,
    query: &SearchQuery,
) -> TextPreviewData {
    if is_scanned_pdf {
        return TextPreviewData {
            lines: Vec::new(),
            match_line_indices: Vec::new(),
            is_scanned_pdf: true,
        };
    }

    let global_ranges = find_match_ranges(text, query);
    let mut lines = Vec::new();
    let mut match_line_indices = Vec::new();

    let mut byte_offset = 0usize;
    let mut range_cursor = 0usize;

    for (line_idx, raw_line) in text.split('\n').enumerate() {
        let line_no = line_idx + 1;
        let line_len = raw_line.len();
        let line_start = byte_offset;
        let line_end = line_start + line_len;
        byte_offset = line_end + 1; // +1 for '\n'

        if lines.len() >= MAX_PREVIEW_LINES {
            break;
        }

        while range_cursor < global_ranges.len() && global_ranges[range_cursor].end <= line_start {
            range_cursor += 1;
        }

        let mut highlights = Vec::new();
        let mut scan = range_cursor;
        while scan < global_ranges.len() && global_ranges[scan].start < line_end {
            let r = &global_ranges[scan];
            let local_start = r.start.saturating_sub(line_start).min(line_len);
            let local_end = r.end.saturating_sub(line_start).min(line_len);
            if local_start < local_end
                && raw_line.is_char_boundary(local_start)
                && raw_line.is_char_boundary(local_end)
            {
                highlights.push((local_start..local_end, scan));
                match_line_indices.push(lines.len());
            }
            if r.end <= line_end {
                scan += 1;
            } else {
                break;
            }
        }

        lines.push(PreviewLine {
            line_no,
            text: raw_line.to_string(),
            highlights,
        });
    }

    TextPreviewData {
        lines,
        match_line_indices,
        is_scanned_pdf: false,
    }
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
    cx: &mut gpui::Context<V>,
) -> AnyElement {
    let Some(hit) = selected else {
        return div()
            .flex_1()
            .h_full()
            .bg(t.panel_bg)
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

    let kind_color = t.kind_color(hit.kind);
    let match_count = preview.match_count();
    let active_match = preview.active_match;

    let body: AnyElement = match &preview.content {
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
                        format_size(hit.size)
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

            div()
                .id("preview-text-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .track_scroll(&scroll)
                .px(px(10.0))
                .py(px(8.0))
                .flex()
                .flex_col()
                .gap(px(1.0))
                .children(data.lines.iter().enumerate().map(|(idx, line)| {
                    let is_active_line = data
                        .match_line_indices
                        .get(active_match)
                        .is_some_and(|&mi| mi == idx);
                    let styled = build_highlighted_styled_text(
                        &line.text,
                        &line.highlights,
                        active_match,
                        t,
                    );
                    div()
                        .id(("pv-line", idx))
                        .w_full()
                        .px(px(6.0))
                        .py(px(1.5))
                        .rounded(px(3.0))
                        .when(is_active_line, |el| el.bg(t.accent_soft))
                        .flex()
                        .items_start()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex_shrink_0()
                                .w(px(32.0))
                                .text_size(px(10.5))
                                .text_color(t.text_muted)
                                .child(format!("{:>3}", line.line_no)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .line_height(px(18.0))
                                .text_color(t.text_primary)
                                .child(styled),
                        )
                }))
                .into_any_element()
        }
    };

    div()
        .w(px(400.0))
        .flex_shrink_0()
        .h_full()
        .bg(t.panel_bg)
        .border_l_1()
        .border_color(t.border)
        .flex()
        .flex_col()
        .overflow_hidden()
        // Header: File info + metadata
        .child(
            div()
                .w_full()
                .px(px(12.0))
                .py(px(10.0))
                .bg(t.bar_bg)
                .border_b_1()
                .border_color(t.border)
                .flex()
                .flex_col()
                .gap(px(4.0))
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
                        .child(format_size(hit.size))
                        .child(format_mtime(hit.mtime_secs)),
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
                .gap(px(6.0))
                .child(action_btn(
                    "pv-open",
                    loc.t("preview.open"),
                    true,
                    t,
                    cx.listener(move |this, _, window, cx| on_open(this, window, cx)),
                ))
                .child(action_btn(
                    "pv-explorer",
                    loc.t("preview.explorer"),
                    false,
                    t,
                    cx.listener(move |this, _, window, cx| on_explorer(this, window, cx)),
                ))
                .child(action_btn(
                    "pv-copy",
                    loc.t("preview.copy_path"),
                    false,
                    t,
                    cx.listener(move |this, _, window, cx| on_copy_path(this, window, cx)),
                )),
        )
        // Match navigation bar (when hits exist)
        .when(match_count > 0, |el| {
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
                                t,
                                cx.listener(move |this, _, window, cx| on_prev_hit(this, window, cx)),
                            ))
                            .child(action_btn(
                                "pv-next-hit",
                                loc.t("preview.next_hit"),
                                false,
                                t,
                                cx.listener(move |this, _, window, cx| on_next_hit(this, window, cx)),
                            )),
                    ),
            )
        })
        // Body
        .child(body)
        .into_any_element()
}

fn action_btn(
    id: &'static str,
    label: &'static str,
    primary: bool,
    t: Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(5.0))
        .cursor(CursorStyle::PointingHand)
        .bg(if primary { t.accent } else { t.card_bg })
        .border_1()
        .border_color(if primary { t.accent } else { t.border_subtle })
        .hover(move |s| {
            s.bg(if primary {
                t.accent_hover
            } else {
                t.card_hover
            })
        })
        .text_size(px(11.0))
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
        .on_click(on_click)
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
        let data = build_text_preview("1行目 電源回路\n2行目 テスト\n3行目 電源とノイズ対策", false, &q);
        assert_eq!(data.lines.len(), 3);
        assert_eq!(data.match_line_indices, vec![0, 2]);

        let mut st = PreviewState::new();
        st.content = PreviewContent::Text(data);
        assert_eq!(st.match_count(), 2);
        st.jump_match(1);
        assert_eq!(st.active_match, 1);
        st.jump_match(1);
        assert_eq!(st.active_match, 0);
        st.jump_match(-1);
        assert_eq!(st.active_match, 1);
    }
}
