//! Desktop client library for Screen Share: configuration, i18n, QUIC networking,
//! screen/audio capture & codecs, and native GPUI views.

extern crate gpui_kit as gpui;

rust_i18n::i18n!("locales", fallback = "en");

pub mod config;
pub mod i18n;
pub mod install;
pub mod media;
pub mod net;
pub mod ui;
pub mod updater;
