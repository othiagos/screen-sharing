use crate::config::VoiceActivationMode;
use crate::i18n::video_mode_label;
use crate::ui::app_view::{AppView, StageLayout, render_update_button};
use crate::ui::video_surface::{
    VideoSlot, VideoTileKey, VideoTileOptions, VideoTileStats, format_friendly_resolution,
    friendly_throttle_message, is_significant_throttle, render_video_tile,
};
use gpui_kit::assets::IconName as LucideIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::clipboard::Clipboard;
use gpui_kit::component::slider::Slider;
use gpui_kit::component::{ActiveTheme, Disableable as _, Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, InteractiveElement, IntoElement, ParentElement, RenderImage, SharedString,
    StatefulInteractiveElement as _, Styled, Window, black, div, hsla, px,
};
use rust_i18n::t;
use shared_protocol::{PeerId, ThrottleReason};
use std::sync::Arc;

fn sync_video_slots(app: &mut AppView, window: &mut Window) {
    let stale_keys: Vec<PeerId> = app
        .video_slots
        .keys()
        .copied()
        .filter(|id| !app.subscribed_peers.contains(id))
        .collect();
    for peer_id in stale_keys {
        if let Some(mut slot) = app.video_slots.remove(&peer_id) {
            slot.clear(window);
        }
    }

    for peer_id in app.subscribed_peers.iter().copied() {
        if let Some(frame) = app.video_store.latest_peer_frame(peer_id) {
            app.video_slots
                .entry(peer_id)
                .or_default()
                .sync(&frame, window);
        }
    }

    if app.local_broadcast.is_some() && app.show_local_preview {
        if let Some(local_frame) = app.video_store.latest_local_preview() {
            app.local_preview_slot.sync(&local_frame, window);
        }
    } else {
        app.local_preview_slot.clear(window);
    }
}

fn tile_info(
    app: &AppView,
    key: VideoTileKey,
) -> (
    SharedString,
    Option<Arc<RenderImage>>,
    Option<VideoTileStats>,
) {
    match key {
        VideoTileKey::LocalPreview => {
            let label = match &app.local_broadcast_label {
                Some(src) => SharedString::from(
                    t!("stage.your_stream_named", source = src.as_str()).into_owned(),
                ),
                None => SharedString::from(t!("stage.your_stream_preview").into_owned()),
            };
            let img_arc = app.local_preview_slot.image();
            let stats = app.broadcast_stats.as_ref().map(|bs| VideoTileStats {
                width: bs.width,
                height: bs.height,
                fps: if bs.encoded_fps > 0 {
                    bs.encoded_fps
                } else {
                    bs.effective_fps
                },
                effective_fps: (bs.effective_fps > 0).then_some(bs.effective_fps),
                target_fps: (bs.configured_fps > 0).then_some(bs.configured_fps),
                backend: Some(bs.backend.clone()),
                bitrate_kbps: Some(bs.target_bitrate_kbps),
                max_bitrate_kbps: (bs.max_bitrate_kbps > 0).then_some(bs.max_bitrate_kbps),
                throttle_reason: bs.throttle_reason,
                rtt_ms: app.rtt_ms,
                warning: bs.warning.clone(),
            });
            (label, img_arc, stats)
        }
        VideoTileKey::Remote(peer_id) => {
            let nick = app.peers.iter().find(|p| p.peer_id == peer_id).map_or_else(
                || t!("stage.participant_fallback", id = &peer_id.to_string()[..6]).into_owned(),
                |p| p.nickname.clone(),
            );
            let img_arc = app.video_slots.get(&peer_id).and_then(VideoSlot::image);
            let frame_opt = app.video_store.latest_peer_frame(peer_id);
            let meta_opt = app
                .peers
                .iter()
                .find(|p| p.peer_id == peer_id)
                .and_then(|p| p.active_stream.as_ref());

            let stats = frame_opt
                .as_ref()
                .map(|f| VideoTileStats {
                    width: f.width,
                    height: f.height,
                    fps: f.fps_estimate,
                    effective_fps: None,
                    target_fps: meta_opt.map(|m| u32::from(m.fps)),
                    backend: meta_opt.map(|m| m.codec_name.clone()),
                    bitrate_kbps: None,
                    max_bitrate_kbps: None,
                    throttle_reason: ThrottleReason::None,
                    rtt_ms: app.rtt_ms,
                    warning: None,
                })
                .or_else(|| {
                    meta_opt.map(|m| VideoTileStats {
                        width: m.width,
                        height: m.height,
                        fps: u32::from(m.fps),
                        effective_fps: None,
                        target_fps: Some(u32::from(m.fps)),
                        backend: Some(m.codec_name.clone()),
                        bitrate_kbps: None,
                        max_bitrate_kbps: None,
                        throttle_reason: ThrottleReason::None,
                        rtt_ms: app.rtt_ms,
                        warning: None,
                    })
                });
            (SharedString::from(nick), img_arc, stats)
        }
    }
}

fn build_clickable_tile(
    app: &AppView,
    key: VideoTileKey,
    tile_id_prefix: &'static str,
    focused: bool,
    multi_tile: bool,
    cx: &mut Context<AppView>,
) -> impl IntoElement {
    let (label, img_arc, stats) = tile_info(app, key);
    let el_id = match key {
        VideoTileKey::LocalPreview => (tile_id_prefix, 0usize),
        VideoTileKey::Remote(id) => (tile_id_prefix, id.as_u128() as usize),
    };
    let show_overlays = !app.is_fullscreen || app.fullscreen_overlay_visible;
    render_video_tile(
        el_id,
        label,
        img_arc,
        stats.as_ref(),
        VideoTileOptions {
            show_label: show_overlays,
            show_stats: app.show_stats && show_overlays,
            is_focused: focused,
        },
        cx,
    )
    .cursor_pointer()
    .on_click(
        cx.listener(move |this, ev: &gpui_kit::ClickEvent, window, cx| {
            if ev.click_count() >= 2 {
                this.stage_layout = StageLayout::Focus(key);
                this.toggle_fullscreen(window, cx);
            } else if multi_tile {
                this.stage_layout = StageLayout::Focus(key);
                cx.notify();
            }
        }),
    )
}

pub fn render_stage(
    app: &mut AppView,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> impl IntoElement {
    sync_video_slots(app, window);

    let bg = cx.theme().background;
    let secondary = cx.theme().secondary;
    let border = cx.theme().border;
    let fg = cx.theme().foreground;
    let muted = cx.theme().muted_foreground;
    let accent = cx.theme().accent;
    let danger = cx.theme().danger;

    let mut stage_keys: Vec<VideoTileKey> = app
        .subscribed_peers
        .iter()
        .copied()
        .map(VideoTileKey::Remote)
        .collect();
    let has_remote_tiles = !stage_keys.is_empty();
    let has_local_broadcast = app.local_broadcast.is_some();
    let show_local_preview = has_local_broadcast && app.show_local_preview;

    if show_local_preview && !has_remote_tiles {
        stage_keys.push(VideoTileKey::LocalPreview);
    }

    if app.is_fullscreen {
        let mut fs_keys = stage_keys.clone();
        if show_local_preview && !fs_keys.contains(&VideoTileKey::LocalPreview) {
            fs_keys.push(VideoTileKey::LocalPreview);
        }
        let target_key = match app.stage_layout {
            StageLayout::Focus(k) if fs_keys.contains(&k) => Some(k),
            _ => fs_keys.first().copied(),
        };
        if let Some(target_key) = target_key {
            let show_overlays = app.fullscreen_overlay_visible;
            let tile = build_clickable_tile(app, target_key, "fs-tile", false, false, cx);

            return div()
                .size_full()
                .relative()
                .bg(black())
                .child(tile)
                .when(show_overlays, |el| {
                    el.child(
                        div()
                            .absolute()
                            .right(px(14.))
                            .bottom(px(14.))
                            .px_3()
                            .py_1p5()
                            .rounded(cx.theme().radius)
                            .bg(hsla(0., 0., 0., 0.72))
                            .text_xs()
                            .text_color(gpui_kit::white())
                            .child(t!("stage.fullscreen_hint").into_owned()),
                    )
                })
                .into_any_element();
        }
        app.apply_os_fullscreen(false, window);
        app.is_fullscreen = false;
    }

    let (rtt_text, rtt_color) = match app.rtt_ms {
        Some(ms) if ms <= 45 => (format!("{ms} ms"), hsla(0.38, 0.7, 0.45, 1.0)),
        Some(ms) if ms <= 120 => (format!("{ms} ms"), hsla(0.12, 0.85, 0.55, 1.0)),
        Some(ms) => (format!("{ms} ms"), danger),
        None => ("-- ms".to_string(), muted),
    };

    let is_focus_layout = matches!(app.stage_layout, StageLayout::Focus(_));
    let first_available_key = stage_keys
        .first()
        .copied()
        .or_else(|| show_local_preview.then_some(VideoTileKey::LocalPreview));

    let top_bar = h_flex()
        .h(px(54.))
        .px_4()
        .justify_between()
        .items_center()
        .bg(secondary)
        .border_b_1()
        .border_color(border)
        .child(
            h_flex()
                .gap_2p5()
                .items_center()
                .child(
                    h_flex()
                        .pl_2p5()
                        .pr_1()
                        .py_0p5()
                        .gap_1p5()
                        .items_center()
                        .rounded(cx.theme().radius)
                        .bg(bg)
                        .border_1()
                        .border_color(border)
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::BOLD)
                                .text_color(fg)
                                .child(
                                    t!("stage.room_prefix", id = app.room_id.as_str()).into_owned(),
                                ),
                        )
                        .child(
                            Clipboard::new("btn-copy-room")
                                .value(app.room_id.clone())
                                .tooltip(t!("stage.copy_room_tooltip").into_owned())
                                .accessibility_label(t!("stage.copy_room_tooltip").into_owned()),
                        ),
                )
                .child(
                    h_flex()
                        .px_2()
                        .py_1()
                        .gap_1p5()
                        .items_center()
                        .rounded(cx.theme().radius)
                        .bg(bg)
                        .border_1()
                        .border_color(border)
                        .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(rtt_color))
                        .child(div().text_xs().text_color(fg).child(rtt_text)),
                ),
        )
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(
                    Button::new("btn-toggle-layout")
                        .compact()
                        .outline()
                        .label(if is_focus_layout {
                            t!("stage.layout_grid").into_owned()
                        } else {
                            t!("stage.layout_focus").into_owned()
                        })
                        .disabled(first_available_key.is_none())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.stage_layout = match this.stage_layout {
                                StageLayout::Grid => {
                                    if let Some(k) = first_available_key {
                                        StageLayout::Focus(k)
                                    } else {
                                        StageLayout::Grid
                                    }
                                }
                                StageLayout::Focus(_) => StageLayout::Grid,
                            };
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("btn-fullscreen")
                        .compact()
                        .outline()
                        .label(t!("stage.fullscreen").into_owned())
                        .disabled(first_available_key.is_none())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_fullscreen(true, window, cx);
                        })),
                )
                .child(
                    Button::new("btn-stats-toggle")
                        .compact()
                        .outline()
                        .label(if app.show_stats {
                            t!("stage.hide_details").into_owned()
                        } else {
                            t!("stage.details").into_owned()
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_stats = !this.show_stats;
                            cx.notify();
                        })),
                )
                .when(has_local_broadcast, |el| {
                    el.child(
                        Button::new("btn-toggle-local-preview")
                            .compact()
                            .outline()
                            .label(if app.show_local_preview {
                                t!("stage.hide_preview").into_owned()
                            } else {
                                t!("stage.show_preview").into_owned()
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_local_preview(window, cx);
                            })),
                    )
                })
                .child(if has_local_broadcast {
                    Button::new("btn-stop-share")
                        .danger()
                        .label(t!("stage.stop_sharing").into_owned())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.stop_local_broadcast(window, cx);
                        }))
                        .into_any_element()
                } else {
                    Button::new("btn-open-share")
                        .primary()
                        .label(t!("stage.share_screen").into_owned())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_capture_picker(window, cx);
                        }))
                        .into_any_element()
                })
                .child(
                    Button::new("btn-leave-room")
                        .ghost()
                        .label(t!("stage.leave").into_owned())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.leave_room(window, cx);
                        })),
                )
                .when_some(render_update_button(app, cx), ParentElement::child),
        );

    let active_warning = app.active_warning();
    let speaking_green = hsla(0.38, 0.72, 0.45, 1.0);

    let peer_cards: Vec<_> = app
        .peers
        .iter()
        .enumerate()
        .map(|(ix, peer)| {
            let peer_id = peer.peer_id;
            let is_local = app.local_peer_id == Some(peer_id);
            let is_live = peer.active_stream.is_some();
            let is_sub = app.subscribed_peers.contains(&peer_id);
            let is_speaking = if is_local {
                app.local_speaking
            } else {
                app.speaking_peers.contains(&peer_id)
            };
            let peer_voice_muted = if is_local {
                app.voice_muted
            } else {
                peer.voice.muted
            };
            let peer_voice_deafened = if is_local {
                app.voice_deafened
            } else {
                peer.voice.deafened
            };
            let stream_desc = peer.active_stream.as_ref().map(|m| {
                format!(
                    "{} • {}",
                    format_friendly_resolution(m.width, m.height),
                    video_mode_label(m.fps),
                )
            });
            let voice_state = app.peer_voice_sliders.get(&peer_id).cloned();
            let stream_audio_state = app.peer_sliders.get(&peer_id).cloned();
            let card_border = if is_speaking {
                speaking_green
            } else if is_sub {
                accent
            } else {
                border
            };

            v_flex()
                .id(("peer-card", ix))
                .p_3()
                .gap_2()
                .rounded(cx.theme().radius)
                .bg(bg)
                .border_1()
                .border_color(card_border)
                .child(
                    h_flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            h_flex()
                                .min_w_0()
                                .flex_1()
                                .gap_1p5()
                                .items_center()
                                .child(div().w(px(8.)).h(px(8.)).flex_shrink_0().rounded_full().bg(
                                    if is_speaking {
                                        speaking_green
                                    } else if peer_voice_deafened || peer_voice_muted {
                                        danger
                                    } else {
                                        muted
                                    },
                                ))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                                        .text_color(fg)
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(if is_local {
                                            t!("stage.you_suffix", name = peer.nickname.as_str())
                                                .into_owned()
                                        } else {
                                            peer.nickname.clone()
                                        }),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1p5()
                                .items_center()
                                .when(peer_voice_muted, |el| {
                                    el.child(
                                        div()
                                            .text_color(danger)
                                            .child(Icon::new(LucideIcon::MicOff).size(px(14.))),
                                    )
                                })
                                .when(peer_voice_deafened, |el| {
                                    el.child(
                                        div().text_color(danger).child(
                                            Icon::new(LucideIcon::HeadphoneOff).size(px(14.)),
                                        ),
                                    )
                                })
                                .when(is_live, |el| {
                                    el.child(
                                        div()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded(cx.theme().radius)
                                            .bg(danger)
                                            .text_xs()
                                            .font_weight(gpui_kit::FontWeight::BOLD)
                                            .text_color(gpui_kit::white())
                                            .child(t!("stage.live_badge").into_owned()),
                                    )
                                }),
                        ),
                )
                .when_some(stream_desc, |el, desc| {
                    el.child(div().text_xs().text_color(muted).child(desc))
                })
                .when(!is_local && (is_live || is_sub), |el| {
                    el.child(h_flex().gap_2().child(if is_sub {
                        Button::new(("watch-btn", ix))
                            .compact()
                            .outline()
                            .label(t!("stage.stop_watching").into_owned())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_peer_subscription(peer_id, false, window, cx);
                            }))
                            .into_any_element()
                    } else {
                        Button::new(("watch-btn", ix))
                            .compact()
                            .primary()
                            .label(t!("stage.watch").into_owned())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_peer_subscription(peer_id, true, window, cx);
                            }))
                            .into_any_element()
                    }))
                })
                .when(!is_local, |el| {
                    el.when_some(voice_state, |row, voice| {
                        let voice_tip = t!("voice.peer_voice_tooltip").into_owned();
                        let voice_btn = if voice.muted {
                            Button::new(("voice-mute-btn", ix))
                                .compact()
                                .danger()
                                .icon(LucideIcon::MicOff)
                                .tooltip(voice_tip.clone())
                                .accessibility_label(voice_tip)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_peer_voice_mute(peer_id, cx);
                                }))
                                .into_any_element()
                        } else {
                            Button::new(("voice-mute-btn", ix))
                                .compact()
                                .outline()
                                .icon(LucideIcon::Mic)
                                .tooltip(voice_tip.clone())
                                .accessibility_label(voice_tip)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_peer_voice_mute(peer_id, cx);
                                }))
                                .into_any_element()
                        };
                        row.child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(voice_btn)
                                .child(
                                    div()
                                        .w(px(42.))
                                        .text_xs()
                                        .text_color(muted)
                                        .child(t!("voice.peer_voice_label").into_owned()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .child(Slider::new(&voice.slider).horizontal()),
                                )
                                .child(
                                    div()
                                        .w(px(36.))
                                        .text_xs()
                                        .text_color(muted)
                                        .child(format!("{}%", voice.volume_pct)),
                                ),
                        )
                    })
                })
                .when(!is_local && is_sub, |el| {
                    el.when_some(stream_audio_state, |row, audio| {
                        let stream_tip = t!("voice.peer_stream_tooltip").into_owned();
                        let stream_btn = if audio.muted {
                            Button::new(("mute-btn", ix))
                                .compact()
                                .danger()
                                .icon(LucideIcon::VolumeX)
                                .tooltip(stream_tip.clone())
                                .accessibility_label(stream_tip)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_peer_mute(peer_id, cx);
                                }))
                                .into_any_element()
                        } else {
                            Button::new(("mute-btn", ix))
                                .compact()
                                .outline()
                                .icon(LucideIcon::Volume2)
                                .tooltip(stream_tip.clone())
                                .accessibility_label(stream_tip)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_peer_mute(peer_id, cx);
                                }))
                                .into_any_element()
                        };
                        row.child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(stream_btn)
                                .child(
                                    div()
                                        .w(px(42.))
                                        .text_xs()
                                        .text_color(muted)
                                        .child(t!("voice.peer_stream_label").into_owned()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .child(Slider::new(&audio.slider).horizontal()),
                                )
                                .child(
                                    div()
                                        .w(px(36.))
                                        .text_xs()
                                        .text_color(muted)
                                        .child(format!("{}%", audio.volume_pct)),
                                ),
                        )
                    })
                })
        })
        .collect();

    let local_voice_status = if app.voice_device_error.is_some() {
        t!("voice.no_microphone").into_owned()
    } else if app.voice_deafened {
        t!("voice.deafened_status").into_owned()
    } else if app.voice_muted {
        t!("voice.muted_status").into_owned()
    } else if app.config.voice_activation_mode == VoiceActivationMode::PushToTalk {
        let key_upper = app.config.voice_ptt_key.to_ascii_uppercase();
        t!("voice.ptt_status", key = key_upper.as_str()).into_owned()
    } else {
        t!("voice.connected").into_owned()
    };

    let local_mic_tip = if app.voice_muted {
        t!("voice.unmute_mic_tooltip").into_owned()
    } else {
        t!("voice.mute_mic_tooltip").into_owned()
    };
    let local_deafen_tip = if app.voice_deafened {
        t!("voice.undeafen_tooltip").into_owned()
    } else {
        t!("voice.deafen_tooltip").into_owned()
    };
    let settings_tip = t!("voice.settings_tooltip").into_owned();

    let mic_button = if app.voice_muted {
        Button::new("btn-self-mic")
            .compact()
            .danger()
            .icon(LucideIcon::MicOff)
            .tooltip(local_mic_tip.clone())
            .accessibility_label(local_mic_tip)
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_local_voice_mute(cx);
            }))
            .into_any_element()
    } else {
        Button::new("btn-self-mic")
            .compact()
            .outline()
            .icon(LucideIcon::Mic)
            .tooltip(local_mic_tip.clone())
            .accessibility_label(local_mic_tip)
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_local_voice_mute(cx);
            }))
            .into_any_element()
    };

    let deafen_button = if app.voice_deafened {
        Button::new("btn-self-deafen")
            .compact()
            .danger()
            .icon(LucideIcon::HeadphoneOff)
            .tooltip(local_deafen_tip.clone())
            .accessibility_label(local_deafen_tip)
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_local_voice_deafen(cx);
            }))
            .into_any_element()
    } else {
        Button::new("btn-self-deafen")
            .compact()
            .outline()
            .icon(LucideIcon::Headphones)
            .tooltip(local_deafen_tip.clone())
            .accessibility_label(local_deafen_tip)
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_local_voice_deafen(cx);
            }))
            .into_any_element()
    };

    let voice_dock = h_flex()
        .px_3()
        .py_2p5()
        .gap_2()
        .justify_between()
        .items_center()
        .bg(bg)
        .border_t_1()
        .border_color(border)
        .child(
            h_flex()
                .min_w_0()
                .flex_1()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .w(px(10.))
                        .h(px(10.))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(if app.local_speaking {
                            speaking_green
                        } else if app.voice_device_error.is_some()
                            || app.voice_deafened
                            || app.voice_muted
                        {
                            danger
                        } else {
                            muted
                        }),
                )
                .child(
                    v_flex()
                        .min_w_0()
                        .flex_1()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui_kit::FontWeight::BOLD)
                                .text_color(fg)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(app.config.nickname.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(if app.voice_device_error.is_some() {
                                    danger
                                } else if app.local_speaking {
                                    speaking_green
                                } else {
                                    muted
                                })
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(local_voice_status),
                        ),
                ),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .gap_1()
                .items_center()
                .child(mic_button)
                .child(deafen_button)
                .child(
                    Button::new("btn-voice-settings")
                        .compact()
                        .ghost()
                        .icon(LucideIcon::Settings)
                        .tooltip(settings_tip.clone())
                        .accessibility_label(settings_tip)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_voice_settings(window, cx);
                        })),
                ),
        );

    let sidebar = v_flex()
        .w(px(295.))
        .h_full()
        .bg(secondary)
        .border_r_1()
        .border_color(border)
        .child(
            v_flex()
                .flex_1()
                .min_h_0()
                .p_3()
                .gap_3()
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui_kit::FontWeight::BOLD)
                        .text_color(muted)
                        .child(
                            t!("stage.participants_header", count = app.peers.len()).into_owned(),
                        ),
                )
                .child(
                    div()
                        .id("sidebar-peers-scroll")
                        .flex_1()
                        .overflow_y_scroll()
                        .child(v_flex().gap_2().children(peer_cards)),
                ),
        )
        .child(voice_dock);

    let main_video_area = if stage_keys.is_empty() && has_local_broadcast {
        let fallback_source = t!("stage.active_capture_fallback").into_owned();
        let source_desc = app
            .local_broadcast_label
            .as_deref()
            .unwrap_or(&fallback_source);
        let (stats_desc, adapt_badge) = match &app.broadcast_stats {
            Some(bs) if bs.width > 0 && bs.height > 0 => {
                let mode_fps = if bs.configured_fps > 0 {
                    bs.configured_fps.min(u32::from(u8::MAX)) as u8
                } else {
                    bs.effective_fps.min(u32::from(u8::MAX)) as u8
                };
                let mode_txt = video_mode_label(mode_fps);
                let desc = format!(
                    "{source_desc} • {} • {mode_txt}",
                    format_friendly_resolution(bs.width, bs.height),
                );
                let show_badge = is_significant_throttle(
                    bs.throttle_reason,
                    bs.target_bitrate_kbps,
                    bs.max_bitrate_kbps,
                    bs.effective_fps,
                    bs.configured_fps,
                );
                let badge = show_badge
                    .then(|| friendly_throttle_message(bs.throttle_reason))
                    .flatten();
                (desc, badge)
            }
            _ => (source_desc.to_string(), None),
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .w(px(500.))
                    .p_6()
                    .gap_3()
                    .items_center()
                    .rounded(cx.theme().radius_lg)
                    .bg(secondary)
                    .border_1()
                    .border_color(border)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().w(px(10.)).h(px(10.)).rounded_full().bg(danger))
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(gpui_kit::FontWeight::BOLD)
                                    .text_color(fg)
                                    .child(t!("stage.broadcasting_title").into_owned()),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .text_xs()
                            .text_color(fg)
                            .child(SharedString::from(stats_desc)),
                    )
                    .when_some(adapt_badge, |el, msg| {
                        el.child(
                            div()
                                .px_2p5()
                                .py_1()
                                .rounded(cx.theme().radius)
                                .bg(hsla(0.11, 0.85, 0.35, 0.22))
                                .border_1()
                                .border_color(hsla(0.11, 0.85, 0.45, 0.55))
                                .text_xs()
                                .text_color(fg)
                                .child(SharedString::from(msg)),
                        )
                    })
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("stage.preview_hidden_hint").into_owned()),
                    )
                    .child(
                        div().pt_1().child(
                            Button::new("btn-empty-show-preview")
                                .outline()
                                .label(t!("stage.view_my_stream").into_owned())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.toggle_local_preview(window, cx);
                                })),
                        ),
                    ),
            )
            .into_any_element()
    } else if stage_keys.is_empty() {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .w(px(440.))
                    .p_6()
                    .gap_2()
                    .items_center()
                    .rounded(cx.theme().radius_lg)
                    .bg(secondary)
                    .border_1()
                    .border_color(border)
                    .child(
                        div()
                            .text_base()
                            .font_weight(gpui_kit::FontWeight::BOLD)
                            .text_color(fg)
                            .child(t!("stage.empty_title").into_owned()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("stage.empty_hint").into_owned()),
                    ),
            )
            .into_any_element()
    } else {
        let mut all_focusable = stage_keys.clone();
        if show_local_preview && !all_focusable.contains(&VideoTileKey::LocalPreview) {
            all_focusable.push(VideoTileKey::LocalPreview);
        }

        match app.stage_layout {
            StageLayout::Focus(focused_key) if all_focusable.contains(&focused_key) => {
                let others: Vec<VideoTileKey> = all_focusable
                    .iter()
                    .copied()
                    .filter(|k| *k != focused_key)
                    .collect();
                let main_tile =
                    build_clickable_tile(app, focused_key, "focus-main", true, false, cx);

                v_flex()
                    .size_full()
                    .gap_3()
                    .child(div().flex_1().w_full().min_h_0().child(main_tile))
                    .when(!others.is_empty(), |el| {
                        let thumbs: Vec<_> = others
                            .into_iter()
                            .enumerate()
                            .map(|(ix, key)| {
                                div().w(px(220.)).h_full().child(build_clickable_tile(
                                    app,
                                    key,
                                    match ix {
                                        0 => "thumb-0",
                                        1 => "thumb-1",
                                        2 => "thumb-2",
                                        _ => "thumb-n",
                                    },
                                    false,
                                    true,
                                    cx,
                                ))
                            })
                            .collect();
                        el.child(h_flex().h(px(124.)).gap_2p5().children(thumbs))
                    })
                    .into_any_element()
            }
            _ => {
                let multi = stage_keys.len() > 1;
                let grid = if stage_keys.len() <= 1 {
                    let key = stage_keys[0];
                    build_clickable_tile(app, key, "grid-single", false, false, cx)
                        .into_any_element()
                } else {
                    let mut rows = v_flex().size_full().gap_3();
                    for chunk in stage_keys.chunks(2) {
                        let mut row = h_flex().flex_1().min_h_0().w_full().gap_3();
                        for key in chunk {
                            row = row.child(div().flex_1().h_full().min_w_0().child(
                                build_clickable_tile(app, *key, "grid-cell", false, multi, cx),
                            ));
                        }
                        rows = rows.child(row);
                    }
                    rows.into_any_element()
                };

                if show_local_preview && has_remote_tiles {
                    let pip_tile = build_clickable_tile(
                        app,
                        VideoTileKey::LocalPreview,
                        "local-pip",
                        false,
                        true,
                        cx,
                    );
                    div()
                        .relative()
                        .size_full()
                        .child(grid)
                        .child(
                            div()
                                .absolute()
                                .right(px(16.))
                                .bottom(px(16.))
                                .w(px(260.))
                                .h(px(148.))
                                .child(pip_tile),
                        )
                        .into_any_element()
                } else {
                    grid
                }
            }
        }
    };

    v_flex()
        .size_full()
        .bg(bg)
        .child(top_bar)
        .when_some(active_warning, |el, warn_msg| {
            el.child(
                h_flex()
                    .px_4()
                    .py_2()
                    .justify_between()
                    .items_center()
                    .bg(hsla(0.11, 0.85, 0.35, 0.25))
                    .border_b_1()
                    .border_color(hsla(0.11, 0.85, 0.45, 0.8))
                    .child(div().text_xs().text_color(fg).child(warn_msg.clone()))
                    .child(
                        Button::new("btn-dismiss-warn")
                            .compact()
                            .ghost()
                            .label(t!("stage.dismiss_ok").into_owned())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.dismiss_warning(warn_msg.clone(), cx);
                            })),
                    ),
            )
        })
        .child(
            h_flex().flex_1().min_h_0().w_full().child(sidebar).child(
                div()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .p_3()
                    .child(main_video_area),
            ),
        )
        .into_any_element()
}
