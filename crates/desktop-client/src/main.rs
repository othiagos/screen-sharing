//! Native GPUI desktop client binary entrypoint for Screen Share.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;

use anyhow::{Context, Result};
use desktop_client::{config::AppConfig, ui::AppView};
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{AppContext as _, Bounds, WindowBounds, WindowOptions, px, size};
use tracing_subscriber::EnvFilter;

fn load_window_icon() -> Option<Arc<image::RgbaImage>> {
    let bytes = include_bytes!("../icons/icon.png");
    image::load_from_memory(bytes)
        .ok()
        .map(|img| Arc::new(img.into_rgba8()))
}

fn main() -> Result<()> {
    #[cfg(target_os = "windows")]
    // SAFETY: Setting per-monitor DPI awareness before any Win32 window is created is a safe
    // process-wide Win32 API call that takes a predefined constant handle.
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,quinn=warn,rustls=warn")),
        )
        .init();

    let tokio_rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("sfu-tokio")
            .build()
            .context("failed to initialize Tokio runtime")?,
    );

    let initial_config = AppConfig::load();
    let initial_locale =
        desktop_client::i18n::AppLocale::from_saved_or_system(initial_config.locale.as_deref());
    let initial_mode = if initial_config.dark_mode {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            desktop_client::i18n::apply_locale(initial_locale);
            Theme::change(initial_mode, None, cx);

            let bounds = Bounds::centered(None, size(px(1240.), px(800.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                app_id: Some("com.screenshare.client".to_string()),
                icon: load_window_icon(),
                ..Default::default()
            };

            let rt = Arc::clone(&tokio_rt);
            let cfg = initial_config;
            if let Err(err) = gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title("Screen Share");
                cx.new(|cx| AppView::new(rt, cfg, window, cx))
            }) {
                tracing::error!("Failed to open main window: {err}");
            }
        });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::load_window_icon;

    #[test]
    fn test_load_window_icon_decodes_png() {
        let icon = load_window_icon().expect("embedded icon.png should decode");
        assert_eq!(icon.dimensions(), (256, 256));
        assert_ne!(icon.as_raw().as_slice(), &[] as &[u8]);
    }
}
