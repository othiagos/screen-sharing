//! Native GPUI desktop client binary entrypoint for Screen Share.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;

use anyhow::{Context, Result};
use desktop_client::config::AppConfig;
use desktop_client::install::{
    APP_ID, CliAction, cli_help_text, cli_version_text, install_current_user, parse_cli_args,
    uninstall_current_user,
};
use desktop_client::ui::{AppAssets, AppView, apply_app_theme};
use gpui_kit::component::ThemeMode;
use gpui_kit::{AppContext as _, Bounds, WindowBounds, WindowOptions, px, size};
use tracing_subscriber::EnvFilter;

fn load_window_icon() -> Option<Arc<image::RgbaImage>> {
    let bytes = include_bytes!("../icons/icon.png");
    image::load_from_memory(bytes)
        .ok()
        .map(|img| Arc::new(img.into_rgba8()))
}

#[cfg(target_os = "windows")]
fn attach_parent_console_for_cli() {
    // SAFETY: `AttachConsole(ATTACH_PARENT_PROCESS)` safely attaches stdout/stderr to the invoking
    // console (if any) when CLI flags are passed under `windows_subsystem = "windows"`.
    unsafe {
        let _ = windows::Win32::System::Console::AttachConsole(
            windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
        );
    }
}

#[cfg(not(target_os = "windows"))]
fn attach_parent_console_for_cli() {}

fn handle_cli_action(action: CliAction) -> Result<bool> {
    match action {
        CliAction::RunGui => Ok(false),
        CliAction::PrintHelp => {
            attach_parent_console_for_cli();
            println!("{}", cli_help_text());
            Ok(true)
        }
        CliAction::PrintVersion => {
            attach_parent_console_for_cli();
            println!("{}", cli_version_text());
            Ok(true)
        }
        CliAction::Install { prefix } => {
            attach_parent_console_for_cli();
            let report = install_current_user(prefix.as_deref())?;
            println!("Installed Screen Share successfully:");
            println!("  Executable : {}", report.binary_path.display());
            println!("  Launcher   : {}", report.desktop_entry_path.display());
            println!("You can now launch Screen Share from your system application menu.");
            if !report.bin_dir_in_path
                && let Some(bin_dir) = report.binary_path.parent()
            {
                println!(
                    "Note: '{}' is not in your shell PATH (the desktop menu shortcut still works immediately).",
                    bin_dir.display()
                );
            }
            Ok(true)
        }
        CliAction::Uninstall {
            prefix,
            purge_config,
        } => {
            attach_parent_console_for_cli();
            let report = uninstall_current_user(prefix.as_deref(), purge_config)?;
            if report.removed_files.is_empty() {
                println!("Screen Share is not currently installed in this prefix.");
            } else {
                println!("Removed Screen Share desktop integration:");
                for file in &report.removed_files {
                    println!("  Removed : {}", file.display());
                }
            }
            if report.config_purged {
                println!("Saved configuration removed.");
            } else if report.config_path.exists() {
                println!(
                    "Saved configuration preserved at '{}' (pass --purge-config to remove it).",
                    report.config_path.display()
                );
            }
            Ok(true)
        }
    }
}

fn main() -> Result<()> {
    let action = match parse_cli_args(std::env::args_os().skip(1)) {
        Ok(action) => action,
        Err(err) => {
            attach_parent_console_for_cli();
            return Err(err.into());
        }
    };
    if handle_cli_action(action)? {
        return Ok(());
    }

    desktop_client::updater::cleanup_previous_exe_backup();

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
        .with_assets(AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            desktop_client::i18n::apply_locale(initial_locale);
            apply_app_theme(initial_mode, cx);

            let bounds = Bounds::centered(None, size(px(1240.), px(800.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                app_id: Some(APP_ID.to_string()),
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
