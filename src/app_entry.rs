mod app_meta;
mod core;
mod i18n;
mod sample_workspace;
mod sendto;
mod settings;
mod ui;
#[cfg(not(feature = "offline"))]
mod updater;
mod win32;

use std::path::PathBuf;

use gpui::{
    App, Bounds, TitlebarOptions, Window, WindowBounds, WindowOptions, prelude::*, px, size,
};
use gpui_platform::application;

use crate::i18n::Localizer;
use crate::settings::{MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, load_settings};
use crate::ui::app_view::{self, MainView};
use crate::ui::command_palette;
use crate::ui::text_input;

fn capture_window_size(window: &Window) -> (f64, f64, bool) {
    let (b, maximized) = match window.window_bounds() {
        WindowBounds::Maximized(b) => (b, true),
        WindowBounds::Windowed(b) | WindowBounds::Fullscreen(b) => (b, false),
    };
    (
        f32::from(b.size.width) as f64,
        f32::from(b.size.height) as f64,
        maximized,
    )
}

fn main() {
    #[cfg(not(feature = "offline"))]
    updater::cleanup_old_binary();

    let cli_paths: Vec<PathBuf> = std::env::args_os()
        .skip(1)
        .filter_map(|a| {
            let p = PathBuf::from(a);
            p.exists().then_some(p)
        })
        .collect();

    let initial_settings = load_settings();
    let initial_loc = Localizer::new(initial_settings.language);
    let initial_title = initial_loc.t("window.title").to_string();

    application().run(move |cx: &mut App| {
        text_input::register_key_bindings(cx);
        command_palette::register_key_bindings(cx);
        app_view::register_key_bindings(cx);

        let (work_w, work_h) = cx
            .displays()
            .into_iter()
            .next()
            .map(|d| {
                let b = d.bounds();
                (f32::from(b.size.width), f32::from(b.size.height))
            })
            .unwrap_or((1920.0, 1080.0));

        let (w, h) = initial_settings.resolved_window_size(work_w, work_h);
        let centered = Bounds::centered(None, size(px(w), px(h)), cx);
        let window_bounds = if initial_settings.window_maximized {
            WindowBounds::Maximized(centered)
        } else {
            WindowBounds::Windowed(centered)
        };

        let settings_for_view = initial_settings.clone();
        let cli_for_view = cli_paths.clone();

        cx.open_window(
            WindowOptions {
                window_bounds: Some(window_bounds),
                window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
                titlebar: Some(TitlebarOptions {
                    title: Some(initial_title.into()),
                    ..Default::default()
                }),
                is_resizable: true,
                is_minimizable: true,
                ..Default::default()
            },
            move |window, cx| {
                if let Some(hwnd) = win32::extract_hwnd(window) {
                    win32::set_window_icon_from_resource(hwnd);
                }
                let view = cx.new(|cx| MainView::new(window, cx, settings_for_view, cli_for_view));
                let view_for_close = view.clone();

                window.on_window_should_close(cx, move |window, cx| {
                    let (w, h, maximized) = capture_window_size(window);
                    view_for_close.update(cx, |v, _| v.shutdown_and_save(w, h, maximized));
                    true
                });

                view
            },
        )
        .detach_and_log_err(cx);

        cx.activate(true);
    });
}
