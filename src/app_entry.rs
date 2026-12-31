mod app_meta;
mod cleanup;
mod core;
mod i18n;
mod sample_workspace;
mod sendto;
mod settings;
mod ui;
#[cfg(not(feature = "offline"))]
mod updater;
mod win32;

use std::ffi::OsString;
use std::path::PathBuf;

use gpui::{
    App, Bounds, TitlebarOptions, Window, WindowBounds, WindowOptions, prelude::*, px, size,
};
use gpui_platform::application;

use crate::app_meta::display_name;
use crate::core::types::format_size;
use crate::i18n::Localizer;
use crate::settings::{MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, load_settings};
use crate::ui::app_view::{self, MainView};
use crate::ui::command_palette;
use crate::ui::text_input;

#[derive(Debug, Default, PartialEq, Eq)]
struct CliOptions {
    uninstall: bool,
    assume_yes: bool,
    paths: Vec<PathBuf>,
}

fn parse_cli_args(args: impl IntoIterator<Item = OsString>) -> CliOptions {
    let mut opts = CliOptions::default();
    for arg in args {
        if let Some(s) = arg.to_str() {
            match s {
                "--uninstall" => {
                    opts.uninstall = true;
                    continue;
                }
                "--yes" | "-y" => {
                    opts.assume_yes = true;
                    continue;
                }
                _ => {}
            }
        }
        let p = PathBuf::from(arg);
        if p.exists() {
            opts.paths.push(p);
        }
    }
    opts
}

fn run_cli_uninstall(assume_yes: bool) -> i32 {
    if assume_yes {
        win32::attach_parent_console();
    }

    let lang = load_settings().language;
    let loc = Localizer::new(lang);
    let app_name = display_name(lang);
    let targets = cleanup::CleanupTargets::detect_default();
    let summary = cleanup::inspect_targets(&targets);

    if !assume_yes {
        let title = format!("{app_name} — {}", loc.t("uninstall.modal_title"));
        let mut msg = format!(
            "{}\n\n{}: {}\n",
            loc.t("uninstall.confirm_body"),
            loc.t("uninstall.current_size"),
            format_size(summary.total_bytes),
        );
        if summary.data_dir_exists {
            msg.push_str(&format!("\n• {}", targets.data_dir.display()));
        }
        if summary.temp_dir_exists {
            msg.push_str(&format!("\n• {}", targets.temp_dir.display()));
        }
        if summary.sendto_exists
            && let Some(lnk) = targets.sendto_shortcut_path()
        {
            msg.push_str(&format!("\n• {}", lnk.display()));
        }
        for tmp in &summary.updater_temp_files {
            msg.push_str(&format!("\n• {}", tmp.display()));
        }
        if !win32::message_box_confirm_blocking(&title, &msg) {
            return 0;
        }
    }

    let report = cleanup::execute_cleanup(&targets);

    if assume_yes {
        println!(
            "[{app_name}] uninstall cleanup: removed={}, freed={}, remaining={}",
            report.removed_paths.len(),
            format_size(report.freed_bytes),
            report.remaining.len()
        );
        for item in &report.remaining {
            eprintln!("  remaining: {} ({})", item.path.display(), item.reason);
        }
    } else {
        let title = format!("{app_name} — {}", loc.t("uninstall.done_title"));
        let mut msg = if report.is_completely_clean() {
            format!(
                "{}\n\n{}: {}",
                loc.t("uninstall.done_clean"),
                loc.t("uninstall.freed_label"),
                format_size(report.freed_bytes)
            )
        } else {
            let mut s = format!("{}\n", loc.t("uninstall.done_partial"));
            for item in &report.remaining {
                s.push_str(&format!("\n• {} ({})", item.path.display(), item.reason));
            }
            s
        };
        if let Some(ref exe) = targets.exe_path {
            msg.push_str(&format!("\n\nEXE: {}", exe.display()));
        }
        win32::message_box_info_blocking(&title, &msg, !report.is_completely_clean());
        if let Some(ref exe) = targets.exe_path {
            let _ = win32::reveal_in_explorer(exe);
        }
    }

    if report.is_completely_clean() { 0 } else { 1 }
}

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
    let cli = parse_cli_args(std::env::args_os().skip(1));
    if cli.uninstall {
        let code = run_cli_uninstall(cli.assume_yes);
        std::process::exit(code);
    }

    #[cfg(not(feature = "offline"))]
    updater::cleanup_old_binary();

    let cli_paths = cli.paths;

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

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn parses_uninstall_and_yes_flags() {
        let dir = tempfile::tempdir().unwrap();
        let opts = parse_cli_args([
            OsString::from("--uninstall"),
            OsString::from("-y"),
            dir.path().as_os_str().to_os_string(),
        ]);
        assert!(opts.uninstall);
        assert!(opts.assume_yes);
        assert_eq!(opts.paths, vec![dir.path().to_path_buf()]);

        let opts_long = parse_cli_args([OsString::from("--uninstall"), OsString::from("--yes")]);
        assert!(opts_long.uninstall);
        assert!(opts_long.assume_yes);
        assert!(opts_long.paths.is_empty());

        let opts_plain = parse_cli_args([OsString::from("--uninstall")]);
        assert!(opts_plain.uninstall);
        assert!(!opts_plain.assume_yes);
    }
}
