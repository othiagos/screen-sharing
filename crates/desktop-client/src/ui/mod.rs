//! Native GPUI views for the Lobby, Capture Picker, and Stage screens.

use std::borrow::Cow;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{AssetSource, Hsla, Result, SharedString, hsla, transparent_black};

pub(crate) mod app_view;
pub(crate) mod lobby;
pub(crate) mod picker_modal;
pub(crate) mod stage;
pub(crate) mod video_surface;
pub(crate) mod voice_settings_modal;

pub use app_view::AppView;

/// Applies the application color theme while clearing the default `gpui-component` dialog overlay
/// color.
///
/// In `gpui-component 0.9.1` / `gpui-base 0.9.1`, modal backdrops are rendered over the un-inset
/// window viewport `(0, 0)..viewport_size`, which bleeds a dark translucent strip 20 px outside
/// the visible rounded frame on Linux client-side decorations. Making that un-inset backdrop
/// transparent preserves click-to-dismiss hit-testing while [`AppView`] paints a properly inset,
/// corner-rounded scrim inside the window frame.
pub fn apply_app_theme(mode: ThemeMode, cx: &mut gpui_kit::App) {
    Theme::change(mode, None, cx);
    Theme::update(cx, |theme| {
        theme.colors.overlay = transparent_black();
    });
}

/// Returns the translucent scrim color rendered inside the clipped window frame while a modal
/// dialog is open.
#[must_use]
pub(crate) fn dialog_scrim_color(is_dark: bool) -> Hsla {
    if is_dark {
        hsla(0., 0., 0., 0.28)
    } else {
        hsla(0., 0., 0., 0.10)
    }
}

gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        Download,
        HeadphoneOff,
        Headphones,
        Mic,
        MicOff,
        Settings,
        Volume2,
        VolumeX,
    ]
);

/// Combined GPUI asset source serving the default `gpui-kit` component icons plus the extra
/// Lucide icons used by Screen Share (voice controls, audio controls, and auto-updater).
#[derive(Clone, Copy, Debug, Default)]
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::AssetSource as _;
    use gpui_kit::assets::IconName as LucideIcon;
    use gpui_kit::component::IconName as ComponentIcon;

    use super::{AppAssets, dialog_scrim_color};

    mod theme {
        use super::*;

        #[test]
        fn scrim_color_is_translucent_and_stronger_in_dark_mode() {
            let dark = dialog_scrim_color(true);
            let light = dialog_scrim_color(false);
            assert!(
                dark.a > light.a && light.a > 0.0 && dark.a < 1.0,
                "dark scrim alpha ({}) must exceed light scrim alpha ({}) within (0, 1)",
                dark.a,
                light.a
            );
        }
    }

    mod assets {
        use super::*;

        #[test]
        fn resolves_all_application_and_component_icons() {
            let extra_icons = [
                LucideIcon::Download,
                LucideIcon::Globe,
                LucideIcon::HeadphoneOff,
                LucideIcon::Headphones,
                LucideIcon::Mic,
                LucideIcon::MicOff,
                LucideIcon::Settings,
                LucideIcon::Volume2,
                LucideIcon::VolumeX,
            ];
            for icon in extra_icons {
                let path = icon.path();
                let bytes = AppAssets
                    .load(path.as_ref())
                    .expect("icon load should not error")
                    .expect("icon SVG bytes must be embedded");
                assert!(
                    !bytes.is_empty(),
                    "embedded icon '{path}' must not be empty"
                );
            }

            let component_icons = [
                ComponentIcon::Globe,
                ComponentIcon::Copy,
                ComponentIcon::Check,
                ComponentIcon::ChevronDown,
                ComponentIcon::Close,
            ];
            for icon in component_icons {
                let path = gpui_kit::component::IconNamed::path(icon);
                let bytes = AppAssets
                    .load(path.as_ref())
                    .expect("component icon load should not error")
                    .expect("component icon SVG bytes must be embedded");
                assert!(
                    !bytes.is_empty(),
                    "embedded component icon '{path}' must not be empty"
                );
            }
        }
    }
}
