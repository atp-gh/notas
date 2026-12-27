//! Notas desktop application entry point.

// Release builds on Windows are windowed applications; debug and test builds keep a console for
// panic output and captured test logs.
#![cfg_attr(
    all(windows, not(debug_assertions), not(test)),
    windows_subsystem = "windows"
)]

rust_i18n::i18n!("locales", fallback = "en-US");

mod actions;
mod app;
mod app_assets;
mod encryption;
mod i18n;
mod image;
mod index_worker;
mod markdown;
mod mermaid;
mod mermaid_engine;
mod mermaid_viewer;
mod model;
mod search;
mod settings;
mod sync_worker;
#[cfg(test)]
mod tests;
mod view;

use gpui_kit::*;

use crate::app::NotasApp;
use crate::app_assets::AppAssets;

fn main() {
    application().with_assets(AppAssets).run(|cx| {
        init(cx);
        actions::bind_keys(cx);

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1280.), px(800.)),
                cx,
            ))),
            window_min_size: Some(size(px(900.), px(600.))),
            titlebar: Some(TitlebarOptions {
                title: Some("Notas".into()),
                ..Default::default()
            }),
            app_id: Some("notas".into()),
            ..Default::default()
        };

        open_window(options, cx, |window, cx| {
            cx.new(|cx| NotasApp::new(window, cx))
        })
        .detach_and_log_err(cx);
    });
}
