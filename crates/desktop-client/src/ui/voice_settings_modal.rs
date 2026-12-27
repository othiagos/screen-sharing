//! Voice & Audio Settings modal with live microphone level metering, device
//! selection, VAD sensitivity threshold, Push-to-Talk key binding, and `RNNoise` toggle.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, IndexPath, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, FocusHandle, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement, Render, SharedString, Styled, Subscription, Window,
    div, hsla, px, relative,
};
use rust_i18n::t;

use crate::config::{AppConfig, VoiceActivationMode};
use crate::media::voice::{db_to_meter_fraction, list_input_devices};
use crate::media::{AudioDeviceInfo, PeerAudioMixer};

/// Snapshot of user-editable voice settings emitted whenever any control changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceSettingsSnapshot {
    /// Preferred microphone device name (`None` = OS default).
    pub input_device: Option<String>,
    /// Preferred output device name (`None` = OS default).
    pub output_device: Option<String>,
    /// Voice Activity vs. Push-to-Talk mode.
    pub activation_mode: VoiceActivationMode,
    /// VAD threshold in dBFS (`-70..=-10`).
    pub vad_threshold_db: i32,
    /// Lowercase Push-to-Talk key name.
    pub ptt_key: String,
    /// Whether `RNNoise` noise suppression is enabled.
    pub noise_suppression: bool,
    /// Input gain percentage (`0..=200`).
    pub input_gain_pct: u32,
}

impl VoiceSettingsSnapshot {
    #[must_use]
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            input_device: config.voice_input_device.clone(),
            output_device: config.voice_output_device.clone(),
            activation_mode: config.voice_activation_mode,
            vad_threshold_db: config.voice_vad_threshold_db.clamp(-70, -10),
            ptt_key: config.voice_ptt_key.clone(),
            noise_suppression: config.voice_noise_suppression,
            input_gain_pct: config.voice_input_gain_pct.clamp(0, 200),
        }
    }
}

/// Events emitted by [`VoiceSettingsModalState`] back to [`crate::ui::AppView`].
#[derive(Debug, Clone)]
pub enum VoiceSettingsEvent {
    /// User changed one or more voice settings; apply live and persist.
    Changed(VoiceSettingsSnapshot),
    /// Dialog was closed by the user.
    Closed,
}

impl EventEmitter<VoiceSettingsEvent> for VoiceSettingsModalState {}

/// Callback polling `(normalized_mic_level_0_to_1, optional_device_error)` for the live test bar.
pub type VoiceMeterReader = Arc<dyn Fn() -> (f32, Option<String>) + Send + Sync>;

/// State backing the Voice & Audio Settings dialog.
pub struct VoiceSettingsModalState {
    settings: VoiceSettingsSnapshot,
    input_devices: Vec<Option<String>>,
    output_devices: Vec<Option<String>>,
    input_select: Entity<SelectState<Vec<String>>>,
    output_select: Entity<SelectState<Vec<String>>>,
    gain_slider: Entity<SliderState>,
    vad_slider: Entity<SliderState>,
    live_level: f32,
    device_error: Option<String>,
    listening_for_ptt_key: bool,
    focus_handle: FocusHandle,
    _subs: Vec<Subscription>,
}

fn build_device_choices(
    devices: Vec<AudioDeviceInfo>,
    selected: Option<&str>,
) -> (Vec<Option<String>>, Vec<String>, usize) {
    let mut values: Vec<Option<String>> = Vec::with_capacity(devices.len() + 1);
    let mut labels: Vec<String> = Vec::with_capacity(devices.len() + 1);

    values.push(None);
    labels.push(t!("voice.system_default").into_owned());

    for dev in devices {
        values.push(Some(dev.id));
        labels.push(dev.label);
    }

    let idx = values
        .iter()
        .position(|v| v.as_deref() == selected)
        .unwrap_or(0);
    (values, labels, idx)
}

impl VoiceSettingsModalState {
    fn new(
        config: &AppConfig,
        meter_reader: VoiceMeterReader,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = VoiceSettingsSnapshot::from_config(config);
        let (input_devices, input_labels, input_idx) =
            build_device_choices(list_input_devices(), settings.input_device.as_deref());
        let (output_devices, output_labels, output_idx) = build_device_choices(
            PeerAudioMixer::list_output_devices(),
            settings.output_device.as_deref(),
        );

        let input_select = cx.new(|cx| {
            SelectState::new(
                input_labels,
                Some(IndexPath::default().row(input_idx)),
                window,
                cx,
            )
        });
        let output_select = cx.new(|cx| {
            SelectState::new(
                output_labels,
                Some(IndexPath::default().row(output_idx)),
                window,
                cx,
            )
        });

        let gain_slider = cx.new(|_| {
            SliderState::new()
                .min(0.0)
                .max(200.0)
                .step(5.0)
                .default_value(settings.input_gain_pct as f32)
        });
        let vad_slider = cx.new(|_| {
            SliderState::new()
                .min(-70.0)
                .max(-10.0)
                .step(1.0)
                .default_value(settings.vad_threshold_db as f32)
        });

        let sub_in = cx.subscribe(
            &input_select,
            |this, state, ev: &SelectEvent<Vec<String>>, cx| {
                if let SelectEvent::Confirm(Some(_)) = ev
                    && let Some(ix) = state.read(cx).selected_index(cx)
                    && let Some(choice) = this.input_devices.get(ix.row).cloned()
                {
                    this.settings.input_device = choice;
                    this.emit_changed(cx);
                }
            },
        );
        let sub_out = cx.subscribe(
            &output_select,
            |this, state, ev: &SelectEvent<Vec<String>>, cx| {
                if let SelectEvent::Confirm(Some(_)) = ev
                    && let Some(ix) = state.read(cx).selected_index(cx)
                    && let Some(choice) = this.output_devices.get(ix.row).cloned()
                {
                    this.settings.output_device = choice;
                    this.emit_changed(cx);
                }
            },
        );
        let sub_gain = cx.subscribe(&gain_slider, |this, _, ev: &SliderEvent, cx| {
            let (SliderEvent::Change(val) | SliderEvent::Release(val)) = ev;
            let pct = val.end().clamp(0.0, 200.0).round() as u32;
            if this.settings.input_gain_pct != pct {
                this.settings.input_gain_pct = pct;
                this.emit_changed(cx);
            }
        });
        let sub_vad = cx.subscribe(&vad_slider, |this, _, ev: &SliderEvent, cx| {
            let (SliderEvent::Change(val) | SliderEvent::Release(val)) = ev;
            let db = val.end().clamp(-70.0, -10.0).round() as i32;
            if this.settings.vad_threshold_db != db {
                this.settings.vad_threshold_db = db;
                this.emit_changed(cx);
            }
        });

        let (initial_level, initial_err) = meter_reader();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
                let (next_level, next_err) = meter_reader();
                let keep_going = this.update(cx, |modal, cx| {
                    let level_changed = (modal.live_level - next_level).abs() > 0.008;
                    let err_changed = modal.device_error != next_err;
                    if level_changed || err_changed {
                        modal.live_level = next_level;
                        modal.device_error = next_err;
                        cx.notify();
                    }
                });
                if keep_going.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            settings,
            input_devices,
            output_devices,
            input_select,
            output_select,
            gain_slider,
            vad_slider,
            live_level: initial_level,
            device_error: initial_err,
            listening_for_ptt_key: false,
            focus_handle: cx.focus_handle(),
            _subs: vec![sub_in, sub_out, sub_gain, sub_vad],
        }
    }

    fn emit_changed(&self, cx: &mut Context<Self>) {
        cx.emit(VoiceSettingsEvent::Changed(self.settings.clone()));
        cx.notify();
    }

    fn refresh_devices(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (in_vals, in_labels, in_idx) =
            build_device_choices(list_input_devices(), self.settings.input_device.as_deref());
        self.input_devices = in_vals;
        self.input_select.update(cx, |sel, cx| {
            sel.set_items(in_labels, window, cx);
            sel.set_selected_index(Some(IndexPath::default().row(in_idx)), window, cx);
        });

        let (out_vals, out_labels, out_idx) = build_device_choices(
            PeerAudioMixer::list_output_devices(),
            self.settings.output_device.as_deref(),
        );
        self.output_devices = out_vals;
        self.output_select.update(cx, |sel, cx| {
            sel.set_items(out_labels, window, cx);
            sel.set_selected_index(Some(IndexPath::default().row(out_idx)), window, cx);
        });
        cx.notify();
    }
}

impl Render for VoiceSettingsModalState {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bg = cx.theme().background;
        let border = cx.theme().border;
        let fg = cx.theme().foreground;
        let muted = cx.theme().muted_foreground;
        let accent = cx.theme().accent;
        let danger = cx.theme().danger;

        let is_vad = self.settings.activation_mode == VoiceActivationMode::VoiceActivity;
        let vad_fraction = db_to_meter_fraction(self.settings.vad_threshold_db as f32);
        let level_fraction = self.live_level.clamp(0.0, 1.0);
        let meter_active = !is_vad || level_fraction >= vad_fraction;
        let meter_color = if meter_active {
            hsla(0.38, 0.72, 0.45, 1.0)
        } else {
            accent
        };

        v_flex()
            .w_full()
            .gap_4()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if !this.listening_for_ptt_key {
                    return;
                }
                let key = event.keystroke.key.trim().to_ascii_lowercase();
                if key == "escape" {
                    this.listening_for_ptt_key = false;
                    cx.notify();
                } else if !key.is_empty() {
                    this.settings.ptt_key = key;
                    this.listening_for_ptt_key = false;
                    this.emit_changed(cx);
                }
            }))
            .when_some(self.device_error.as_ref(), |el, _| {
                el.child(
                    div()
                        .p_2p5()
                        .rounded(cx.theme().radius)
                        .bg(hsla(0.0, 0.7, 0.4, 0.16))
                        .border_1()
                        .border_color(danger)
                        .text_xs()
                        .text_color(danger)
                        .child(t!("voice.no_microphone").into_owned()),
                )
            })
            .child(
                v_flex()
                    .gap_2p5()
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(muted)
                                            .child(t!("voice.input_device").into_owned()),
                                    )
                                    .child(
                                        Button::new("voice-refresh-devices")
                                            .compact()
                                            .ghost()
                                            .label(t!("voice.refresh_devices").into_owned())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.refresh_devices(window, cx);
                                            })),
                                    ),
                            )
                            .child(Select::new(&self.input_select)),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(t!("voice.output_device").into_owned()),
                            )
                            .child(Select::new(&self.output_select)),
                    ),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(t!("voice.mic_level").into_owned()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(format!("{}%", (level_fraction * 100.0).round() as u32)),
                            ),
                    )
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .h(px(12.))
                            .rounded_full()
                            .bg(bg)
                            .border_1()
                            .border_color(border)
                            .overflow_hidden()
                            .child(div().h_full().w(relative(level_fraction)).bg(meter_color))
                            .when(is_vad, |el| {
                                el.child(
                                    div()
                                        .absolute()
                                        .top_0()
                                        .bottom_0()
                                        .left(relative(vad_fraction))
                                        .w(px(2.))
                                        .bg(fg),
                                )
                            }),
                    ),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(t!("voice.input_gain").into_owned()),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(fg)
                                    .child(format!("{}%", self.settings.input_gain_pct)),
                            ),
                    )
                    .child(Slider::new(&self.gain_slider).horizontal()),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("voice.activation_mode").into_owned()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(if is_vad {
                                Button::new("voice-mode-vad")
                                    .primary()
                                    .label(t!("voice.mode_vad").into_owned())
                                    .into_any_element()
                            } else {
                                Button::new("voice-mode-vad")
                                    .outline()
                                    .label(t!("voice.mode_vad").into_owned())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.settings.activation_mode =
                                            VoiceActivationMode::VoiceActivity;
                                        this.listening_for_ptt_key = false;
                                        this.emit_changed(cx);
                                    }))
                                    .into_any_element()
                            }))
                            .child(div().flex_1().child(if is_vad {
                                Button::new("voice-mode-ptt")
                                    .outline()
                                    .label(t!("voice.mode_ptt").into_owned())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.settings.activation_mode =
                                            VoiceActivationMode::PushToTalk;
                                        this.emit_changed(cx);
                                    }))
                                    .into_any_element()
                            } else {
                                Button::new("voice-mode-ptt")
                                    .primary()
                                    .label(t!("voice.mode_ptt").into_owned())
                                    .into_any_element()
                            })),
                    )
                    .child(if is_vad {
                        v_flex()
                            .gap_1()
                            .child(
                                div().text_xs().text_color(muted).child(
                                    t!("voice.vad_threshold", db = self.settings.vad_threshold_db)
                                        .into_owned(),
                                ),
                            )
                            .child(Slider::new(&self.vad_slider).horizontal())
                            .into_any_element()
                    } else {
                        let key_display = self.settings.ptt_key.to_ascii_uppercase();
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(t!("voice.ptt_key").into_owned()),
                            )
                            .child(
                                Button::new("voice-ptt-rebind")
                                    .outline()
                                    .compact()
                                    .label(if self.listening_for_ptt_key {
                                        t!("voice.ptt_press_key").into_owned()
                                    } else {
                                        SharedString::from(key_display).to_string()
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.listening_for_ptt_key = !this.listening_for_ptt_key;
                                        if this.listening_for_ptt_key {
                                            window.focus(&this.focus_handle, cx);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .into_any_element()
                    }),
            )
            .child(
                v_flex()
                    .gap_1()
                    .pt_1()
                    .border_t_1()
                    .border_color(border)
                    .child(
                        Switch::new("voice-rnnoise-switch")
                            .checked(self.settings.noise_suppression)
                            .label(t!("voice.noise_suppression").into_owned())
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.settings.noise_suppression = *checked;
                                this.emit_changed(cx);
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("voice.noise_suppression_hint").into_owned()),
                    ),
            )
    }
}

/// Opens the Voice & Audio Settings modal dialog and returns its state entity.
pub fn open_voice_settings_dialog(
    config: &AppConfig,
    meter_reader: VoiceMeterReader,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) -> Entity<VoiceSettingsModalState> {
    let modal = cx.new(|cx| VoiceSettingsModalState::new(config, meter_reader, window, cx));
    let modal_body = modal.clone();
    let modal_close = modal.clone();

    window.open_dialog(cx, move |dialog, _, _| {
        let m_close = modal_close.clone();
        let m_done = modal_close.clone();
        dialog
            .title(t!("voice.settings_title").into_owned())
            .width(px(500.))
            .centered()
            .on_close(move |_, _, cx| {
                m_close.update(cx, |_, cx| {
                    cx.emit(VoiceSettingsEvent::Closed);
                });
            })
            .child(modal_body.clone())
            .footer(
                DialogFooter::new().child(
                    Button::new("voice-settings-done")
                        .primary()
                        .label(t!("voice.close").into_owned())
                        .on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            m_done.update(cx, |_, cx| {
                                cx.emit(VoiceSettingsEvent::Closed);
                            });
                        }),
                ),
            )
    });

    modal
}
