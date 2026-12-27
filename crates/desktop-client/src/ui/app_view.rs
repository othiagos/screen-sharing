use crate::config::{AppConfig, VoiceActivationMode};
use crate::i18n::AppLocale;
use crate::media::{
    AudioTrackKind, BroadcastStats, LocalBroadcastSession, LocalVoiceSession, MediaError,
    PeerAudioMixer, PeerMediaReceiver, PeerVideoStore, VoiceRuntimeSettings,
};
use crate::net::{
    ConnectOutcome, ConnectRequest, DisconnectKind, NetworkError, SfuClient, SfuEvent, connect_sfu,
};
use crate::ui::lobby::{LobbyEntities, TofuPromptState, render_lobby};
use crate::ui::picker_modal::{PickerModalEvent, PickerModalState, open_picker_dialog};
use crate::ui::stage::render_stage;
use crate::ui::video_surface::{VideoSlot, VideoTileKey};
use crate::ui::voice_settings_modal::{
    VoiceSettingsEvent, VoiceSettingsModalState, VoiceSettingsSnapshot, open_voice_settings_dialog,
};
use crate::ui::{apply_app_theme, dialog_scrim_color};
use crate::updater::{
    ApplyOutcome, STARTUP_CHECK_DELAY, StagedUpdate, apply_staged_update,
    check_and_stage_update_default,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::DialogFooter;
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::{
    ActiveTheme, Disableable as _, ThemeMode, WindowExt as _, window_corner_radii,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _, IntoElement,
    KeyDownEvent, KeyUpEvent, MouseMoveEvent, ParentElement, Pixels, Point, Render, RenderImage,
    Styled, Subscription, Window, div, px,
};
use rust_i18n::t;
use shared_protocol::{ControlErrorCode, PeerId, PeerInfo, StreamConfig};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const FULLSCREEN_OVERLAY_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) fn format_server_error(code: ControlErrorCode) -> String {
    match code {
        ControlErrorCode::InvalidPassword => t!("errors.invalid_password").into_owned(),
        ControlErrorCode::RoomNotFound => t!("errors.room_not_found").into_owned(),
        ControlErrorCode::Unauthorized => t!("errors.unauthorized").into_owned(),
        ControlErrorCode::ProtocolMismatch => t!("errors.protocol_mismatch").into_owned(),
        ControlErrorCode::NotInRoom => t!("errors.not_in_room").into_owned(),
        ControlErrorCode::BadRequest => t!("errors.bad_request").into_owned(),
        ControlErrorCode::Internal => t!("errors.server_internal").into_owned(),
    }
}

pub(crate) fn is_unauthorized_error(err: &NetworkError) -> bool {
    matches!(
        err,
        NetworkError::ServerRejected {
            code: ControlErrorCode::Unauthorized,
            ..
        }
    )
}

pub(crate) fn format_connection_error(err: &NetworkError) -> String {
    match err {
        NetworkError::ServerRejected { code, .. } => format_server_error(*code),
        NetworkError::InvalidServerAddress { .. } => {
            t!("errors.invalid_server_address").into_owned()
        }
        NetworkError::DnsResolution { .. } | NetworkError::NoResolvedAddress { .. } => {
            t!("errors.server_not_found").into_owned()
        }
        NetworkError::HandshakeTimeout
        | NetworkError::Connection(quinn::ConnectionError::TimedOut) => {
            t!("errors.connection_timeout").into_owned()
        }
        NetworkError::Connection(quinn::ConnectionError::Reset) => {
            t!("errors.server_unreachable").into_owned()
        }
        NetworkError::ConnectInit(_)
        | NetworkError::Connection(_)
        | NetworkError::TlsConfig(_)
        | NetworkError::SocketBind(_)
        | NetworkError::HandshakeClosed
        | NetworkError::UnexpectedHandshake(_)
        | NetworkError::Protocol(_)
        | NetworkError::ControlFrameTooLarge { .. }
        | NetworkError::AudioPayloadTooLarge { .. }
        | NetworkError::UnknownStreamKind { .. }
        | NetworkError::StreamRead(_)
        | NetworkError::StreamReadToEnd(_)
        | NetworkError::StreamWrite(_) => t!("errors.connection_failed").into_owned(),
    }
}

pub(crate) fn format_disconnect_reason(kind: DisconnectKind) -> String {
    match kind {
        DisconnectKind::TimedOut => t!("errors.disconnect_timeout").into_owned(),
        DisconnectKind::Closed => t!("errors.disconnect_closed").into_owned(),
        DisconnectKind::Reset => t!("errors.disconnect_reset").into_owned(),
        DisconnectKind::Other => t!("errors.disconnect_generic").into_owned(),
    }
}

pub(crate) fn format_capture_start_error(err: &MediaError) -> String {
    match err {
        MediaError::SourceNotFound(_) => t!("errors.capture_not_found").into_owned(),
        MediaError::Cancelled(_) => t!("errors.capture_cancelled").into_owned(),
        MediaError::VideoCapture(_)
        | MediaError::AudioCapture(_)
        | MediaError::Codec(_)
        | MediaError::AudioPlayback(_)
        | MediaError::Protocol(_) => t!("errors.capture_start_failed").into_owned(),
    }
}

pub(crate) fn should_show_fullscreen_overlays(
    is_fullscreen: bool,
    last_activity: Instant,
    now: Instant,
) -> bool {
    !is_fullscreen || now.saturating_duration_since(last_activity) < FULLSCREEN_OVERLAY_IDLE_TIMEOUT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppScreen {
    Lobby,
    Stage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StageLayout {
    Grid,
    Focus(VideoTileKey),
}

#[derive(Clone)]
pub(crate) struct PeerAudioUiState {
    pub(crate) slider: Entity<SliderState>,
    pub(crate) volume_pct: u32,
    pub(crate) muted: bool,
    _sub: Rc<Subscription>,
}

/// Root GPUI view coordinating Lobby, TOFU TLS verification, Capture Picker, and Stage.
pub struct AppView {
    tokio_rt: Arc<tokio::runtime::Runtime>,
    pub(crate) config: AppConfig,
    pub(crate) screen: AppScreen,
    pub(crate) lobby_entities: LobbyEntities,
    pub(crate) show_advanced_lobby: bool,
    _lobby_subs: Vec<Subscription>,
    pub(crate) tofu_prompt: Option<TofuPromptState>,
    pub(crate) is_connecting: bool,
    pending_create_room: bool,
    pending_room_id: String,
    pending_room_password: Option<String>,
    pub(crate) status_message: Option<(String, bool)>,
    pub(crate) warning_banner: Option<String>,
    dismissed_warning: Option<String>,

    session_cancel: CancellationToken,
    pub(crate) video_store: Arc<PeerVideoStore>,
    pub(crate) audio_mixer: PeerAudioMixer,
    pub(crate) media_receiver: Arc<PeerMediaReceiver>,
    sfu_client: Option<SfuClient>,
    event_rx: Option<mpsc::UnboundedReceiver<SfuEvent>>,
    frame_notify_flag: Arc<AtomicBool>,

    pub(crate) local_broadcast: Option<LocalBroadcastSession>,
    pub(crate) local_broadcast_label: Option<String>,
    pub(crate) show_local_preview: bool,
    pub(crate) room_id: String,
    pub(crate) local_peer_id: Option<PeerId>,
    pub(crate) peers: Vec<PeerInfo>,
    pub(crate) subscribed_peers: HashSet<PeerId>,
    pub(crate) peer_sliders: HashMap<PeerId, PeerAudioUiState>,
    pub(crate) peer_voice_sliders: HashMap<PeerId, PeerAudioUiState>,
    pub(crate) local_voice: Option<Arc<LocalVoiceSession>>,
    pub(crate) voice_muted: bool,
    pub(crate) voice_deafened: bool,
    pre_deafen_muted: bool,
    pub(crate) local_speaking: bool,
    pub(crate) speaking_peers: HashSet<PeerId>,
    pub(crate) voice_device_error: Option<String>,
    ptt_held: bool,
    pub(crate) video_slots: HashMap<PeerId, VideoSlot>,
    pub(crate) local_preview_slot: VideoSlot,
    stale_images: Vec<Arc<RenderImage>>,

    pub(crate) stage_layout: StageLayout,
    pub(crate) is_fullscreen: bool,
    pub(crate) fullscreen_overlay_visible: bool,
    fullscreen_last_activity: Instant,
    fullscreen_last_mouse_pos: Option<Point<Pixels>>,
    pending_os_fullscreen: Option<(bool, Instant)>,
    force_exit_os_fullscreen: bool,
    pub(crate) show_stats: bool,
    pub(crate) rtt_ms: Option<u32>,
    pub(crate) broadcast_stats: Option<BroadcastStats>,
    picker_state: Option<(Entity<PickerModalState>, Subscription)>,
    voice_settings_state: Option<(Entity<VoiceSettingsModalState>, Subscription)>,
    pub(crate) ready_update: Option<StagedUpdate>,
    pub(crate) is_applying_update: bool,
    connect_generation: u64,
    pump_active: bool,
    focus_handle: FocusHandle,
    _window_active_sub: Subscription,
}

pub(crate) fn render_update_button(app: &AppView, cx: &mut Context<AppView>) -> Option<Button> {
    let staged = app.ready_update.as_ref()?;
    let version = staged.version.to_string();
    let tooltip = if app.is_applying_update {
        t!("update.applying_tooltip").into_owned()
    } else {
        t!("update.ready_tooltip", version = version.as_str()).into_owned()
    };

    Some(
        Button::new("btn-update-ready")
            .success()
            .compact()
            .icon(gpui_kit::assets::IconName::Download)
            .tooltip(tooltip.clone())
            .accessibility_label(tooltip)
            .disabled(app.is_applying_update)
            .on_click(cx.listener(|this, _, window, cx| {
                this.on_update_button_click(window, cx);
            })),
    )
}

impl AppView {
    /// Creates the root [`AppView`] bound to the given Tokio runtime and persisted [`AppConfig`].
    pub fn new(
        tokio_rt: Arc<tokio::runtime::Runtime>,
        config: AppConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (lobby_entities, lobby_subs) = LobbyEntities::new(&config, window, cx);
        let session_cancel = CancellationToken::new();
        let video_store = PeerVideoStore::new();
        let audio_mixer = PeerAudioMixer::new(session_cancel.clone());
        audio_mixer.set_output_device(config.voice_output_device.clone());
        audio_mixer.set_deafened(config.voice_deafened);
        let media_receiver = PeerMediaReceiver::new(Arc::clone(&video_store), audio_mixer.clone());
        let frame_notify_flag = Arc::new(AtomicBool::new(false));
        let notify_flag = Arc::clone(&frame_notify_flag);
        media_receiver.set_frame_notifier(Arc::new(move || {
            notify_flag.store(true, Ordering::Release);
        }));

        let voice_deafened = config.voice_deafened;
        let voice_muted = config.voice_muted || voice_deafened;
        let pre_deafen_muted = if voice_deafened { false } else { voice_muted };
        let window_active_sub = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.set_ptt_held(false, cx);
            }
        });

        let view = Self {
            tokio_rt,
            config,
            screen: AppScreen::Lobby,
            lobby_entities,
            show_advanced_lobby: false,
            _lobby_subs: lobby_subs,
            tofu_prompt: None,
            is_connecting: false,
            pending_create_room: false,
            pending_room_id: String::new(),
            pending_room_password: None,
            status_message: None,
            warning_banner: None,
            dismissed_warning: None,
            session_cancel,
            video_store,
            audio_mixer,
            media_receiver,
            sfu_client: None,
            event_rx: None,
            frame_notify_flag,
            local_broadcast: None,
            local_broadcast_label: None,
            show_local_preview: false,
            room_id: String::new(),
            local_peer_id: None,
            peers: Vec::new(),
            subscribed_peers: HashSet::new(),
            peer_sliders: HashMap::new(),
            peer_voice_sliders: HashMap::new(),
            local_voice: None,
            voice_muted,
            voice_deafened,
            pre_deafen_muted,
            local_speaking: false,
            speaking_peers: HashSet::new(),
            voice_device_error: None,
            ptt_held: false,
            video_slots: HashMap::new(),
            local_preview_slot: VideoSlot::default(),
            stale_images: Vec::new(),
            stage_layout: StageLayout::Grid,
            is_fullscreen: false,
            fullscreen_overlay_visible: true,
            fullscreen_last_activity: Instant::now(),
            fullscreen_last_mouse_pos: None,
            pending_os_fullscreen: None,
            force_exit_os_fullscreen: false,
            show_stats: false,
            rtt_ms: None,
            broadcast_stats: None,
            picker_state: None,
            voice_settings_state: None,
            ready_update: None,
            is_applying_update: false,
            connect_generation: 0,
            pump_active: false,
            focus_handle: cx.focus_handle(),
            _window_active_sub: window_active_sub,
        };
        view.spawn_startup_update_check(cx);
        view
    }

    fn spawn_startup_update_check(&self, cx: &mut Context<Self>) {
        let rt = Arc::clone(&self.tokio_rt);
        let check_task = rt.spawn(async move {
            tokio::time::sleep(STARTUP_CHECK_DELAY).await;
            check_and_stage_update_default().await
        });

        cx.spawn(async move |this, cx| {
            let outcome = check_task.await;
            match outcome {
                Ok(Ok(Some(staged))) => {
                    let _ = this.update(cx, |app, cx| {
                        app.ready_update = Some(staged);
                        cx.notify();
                    });
                }
                Ok(Ok(None)) => {}
                Ok(Err(err)) => {
                    tracing::warn!("Background update check/staging failed: {err}");
                }
                Err(join_err) => {
                    tracing::warn!("Background update task join error: {join_err}");
                }
            }
        })
        .detach();
    }

    pub(crate) fn on_update_button_click(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_applying_update {
            return;
        }
        let Some(staged) = self.ready_update.clone() else {
            return;
        };

        if self.screen == AppScreen::Lobby {
            self.begin_apply_update(cx);
            return;
        }

        let version = staged.version.to_string();
        let title = t!("update.confirm_title", version = version.as_str()).into_owned();
        let body = if self.local_broadcast.is_some() {
            t!("update.confirm_body_broadcast", version = version.as_str()).into_owned()
        } else {
            t!("update.confirm_body_room", version = version.as_str()).into_owned()
        };
        let app_handle = cx.entity().downgrade();

        window.open_dialog(cx, move |dialog, _, cx| {
            let handle_close = app_handle.clone();
            let handle_cancel = app_handle.clone();
            let handle_confirm = app_handle.clone();
            dialog
                .title(title.clone())
                .width(px(460.))
                .centered()
                .on_close(move |_, _, cx| {
                    let _ = handle_close.update(cx, |_, cx| cx.notify());
                })
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(body.clone()),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("update-dialog-cancel")
                                .ghost()
                                .label(t!("update.confirm_cancel").into_owned())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = handle_cancel.update(cx, |_, cx| cx.notify());
                                }),
                        )
                        .child(
                            Button::new("update-dialog-confirm")
                                .success()
                                .label(t!("update.confirm_restart").into_owned())
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = handle_confirm.update(cx, |app, cx| {
                                        app.begin_apply_update(cx);
                                        cx.notify();
                                    });
                                }),
                        ),
                )
        });
        cx.notify();
    }

    fn shutdown_active_session(&mut self) {
        if let Some(voice) = self.local_voice.take() {
            voice.stop();
        }
        if let Some(sfu) = self.sfu_client.take() {
            if let Some(broadcast) = self.local_broadcast.take() {
                broadcast.stop(&sfu);
            }
            sfu.leave_room();
            sfu.disconnect();
        } else {
            self.local_broadcast = None;
        }
        self.event_rx = None;
        self.media_receiver.attach_sfu(None);
        self.media_receiver.stop_all();
        self.session_cancel.cancel();
    }

    fn report_update_notice(&mut self, msg: String, is_error: bool) {
        if self.screen == AppScreen::Lobby {
            self.status_message = Some((msg, is_error));
        } else {
            self.warning_banner = Some(msg);
        }
    }

    fn begin_apply_update(&mut self, cx: &mut Context<Self>) {
        if self.is_applying_update {
            return;
        }
        let Some(staged) = self.ready_update.clone() else {
            return;
        };

        self.is_applying_update = true;
        let interactive_elevation = staged.install_kind.requires_interactive_elevation();
        if !interactive_elevation {
            self.shutdown_active_session();
        }
        cx.notify();

        let version = staged.version.to_string();
        let rt = Arc::clone(&self.tokio_rt);
        let apply_task = rt.spawn_blocking(move || apply_staged_update(&staged));

        cx.spawn(async move |this, cx| {
            let outcome = apply_task.await;
            let _ = this.update(cx, |app, cx| match outcome {
                Ok(Ok(ApplyOutcome::QuitToRestart)) => {
                    if interactive_elevation {
                        app.shutdown_active_session();
                    }
                    cx.quit();
                }
                Ok(Ok(ApplyOutcome::CancelledByUser)) => {
                    app.is_applying_update = false;
                    cx.notify();
                }
                Ok(Ok(ApplyOutcome::OpenedReleasePage { .. })) => {
                    app.is_applying_update = false;
                    app.report_update_notice(
                        t!("update.fallback_opened", version = version.as_str()).into_owned(),
                        false,
                    );
                    cx.notify();
                }
                Ok(Err(err)) => {
                    tracing::warn!("Failed applying staged update: {err}");
                    app.is_applying_update = false;
                    app.report_update_notice(
                        t!("update.failed_banner", version = version.as_str()).into_owned(),
                        true,
                    );
                    cx.notify();
                }
                Err(join_err) => {
                    tracing::warn!("Update apply worker join error: {join_err}");
                    app.is_applying_update = false;
                    app.report_update_notice(
                        t!("update.failed_banner", version = version.as_str()).into_owned(),
                        true,
                    );
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn toggle_theme(&mut self, dark: bool, cx: &mut Context<Self>) {
        self.config.dark_mode = dark;
        let _ = self.config.save();
        let mode = if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        apply_app_theme(mode, cx);
        cx.notify();
    }

    pub(crate) fn set_locale(
        &mut self,
        locale: AppLocale,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.config.locale = Some(locale.code().to_string());
        let _ = self.config.save();
        crate::i18n::apply_locale(locale);
        self.lobby_entities.refresh_placeholders(window, cx);
        if !self.is_connecting {
            self.status_message = None;
        }
        cx.notify();
    }

    pub(crate) fn begin_connect(&mut self, create_room: bool, cx: &mut Context<Self>) {
        if self.is_connecting {
            return;
        }
        let server_addr = self
            .lobby_entities
            .server_addr
            .read(cx)
            .value()
            .trim()
            .to_string();
        let nickname = self
            .lobby_entities
            .nickname
            .read(cx)
            .value()
            .trim()
            .to_string();
        let token_raw = self
            .lobby_entities
            .auth_token
            .read(cx)
            .value()
            .trim()
            .to_string();
        let room_id = self
            .lobby_entities
            .room_id
            .read(cx)
            .value()
            .trim()
            .to_string();
        let pass_raw = self
            .lobby_entities
            .room_password
            .read(cx)
            .value()
            .to_string();

        if server_addr.is_empty() {
            self.status_message = Some((t!("errors.enter_server").into_owned(), true));
            cx.notify();
            return;
        }
        if nickname.is_empty() {
            self.status_message = Some((t!("errors.enter_name").into_owned(), true));
            cx.notify();
            return;
        }
        if !create_room && room_id.is_empty() {
            self.status_message = Some((t!("errors.enter_room_code").into_owned(), true));
            cx.notify();
            return;
        }

        let auth_token = (!token_raw.is_empty()).then_some(token_raw);
        let password = (!pass_raw.is_empty()).then_some(pass_raw);

        self.config.server_addr.clone_from(&server_addr);
        self.config.nickname.clone_from(&nickname);
        self.config.auth_token.clone_from(&auth_token);
        let _ = self.config.save();

        self.pending_create_room = create_room;
        self.pending_room_id = room_id;
        self.pending_room_password = password;
        self.tofu_prompt = None;
        self.is_connecting = true;
        self.status_message = Some((t!("lobby.status_connecting").into_owned(), false));
        self.connect_generation = self.connect_generation.wrapping_add(1);
        let connect_gen = self.connect_generation;

        let pinned = self
            .config
            .pinned_fingerprint(&server_addr)
            .map(str::to_string);
        let req = ConnectRequest {
            server_addr,
            nickname,
            auth_token,
            pinned_fingerprint: pinned,
        };

        let (event_tx, event_rx) = mpsc::unbounded_channel::<SfuEvent>();
        self.event_rx = Some(event_rx);
        self.ensure_pump_started(cx);

        let rt = Arc::clone(&self.tokio_rt);
        let sink = Arc::clone(&self.media_receiver);
        let conn_task = rt.spawn(async move { connect_sfu(req, event_tx, sink).await });

        cx.spawn(async move |this, cx| {
            let outcome = conn_task.await;
            let _ = this.update(cx, |app, cx| {
                if app.connect_generation != connect_gen {
                    return;
                }
                match outcome {
                    Ok(Ok(ConnectOutcome::Connected(sfu))) => {
                        app.media_receiver.attach_sfu(Some(sfu.clone()));
                        app.local_peer_id = Some(sfu.local_peer_id());
                        if app.pending_create_room {
                            sfu.create_room(app.pending_room_password.clone());
                        } else {
                            sfu.join_room(
                                app.pending_room_id.clone(),
                                app.pending_room_password.clone(),
                            );
                        }
                        app.sfu_client = Some(sfu);
                        app.status_message = Some((t!("lobby.status_joining").into_owned(), false));
                    }
                    Ok(Ok(ConnectOutcome::TrustRequired {
                        server_addr,
                        fingerprint,
                        changed_from,
                    })) => {
                        app.is_connecting = false;
                        app.status_message = None;
                        app.tofu_prompt = Some(TofuPromptState {
                            server_addr,
                            fingerprint,
                            changed_from,
                            create_room: app.pending_create_room,
                        });
                    }
                    Ok(Err(err)) => {
                        app.is_connecting = false;
                        tracing::warn!("Failed connecting to server: {err}");
                        if is_unauthorized_error(&err) {
                            app.show_advanced_lobby = true;
                        }
                        app.status_message = Some((format_connection_error(&err), true));
                    }
                    Err(join_err) => {
                        app.is_connecting = false;
                        tracing::warn!("Internal connection task join error: {join_err}");
                        app.status_message =
                            Some((t!("errors.connection_retry").into_owned(), true));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn cancel_tofu(&mut self, cx: &mut Context<Self>) {
        self.tofu_prompt = None;
        self.status_message = Some((t!("lobby.status_cancelled").into_owned(), false));
        cx.notify();
    }

    pub(crate) fn confirm_tofu_and_connect(&mut self, cx: &mut Context<Self>) {
        let Some(tofu) = self.tofu_prompt.take() else {
            return;
        };
        self.config
            .trust_fingerprint(&tofu.server_addr, &tofu.fingerprint);
        let _ = self.config.save();
        self.begin_connect(tofu.create_room, cx);
    }

    pub(crate) fn open_capture_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let modal = open_picker_dialog(&self.config, window, cx);
        let sub = cx.subscribe(&modal, |this, _, ev: &PickerModalEvent, cx| match ev {
            PickerModalEvent::Start { config, label } => {
                this.picker_state = None;
                this.start_local_broadcast(config, label.clone(), cx);
                cx.notify();
            }
            PickerModalEvent::Cancelled => {
                this.picker_state = None;
                cx.notify();
            }
        });
        self.picker_state = Some((modal, sub));
        cx.notify();
    }

    pub(crate) fn open_voice_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // In the Lobby, spin up a temporary monitor-only LocalVoiceSession so the live mic meter
        // works before joining any room; it is stopped automatically when the dialog closes.
        if self.local_voice.is_none() {
            let mut runtime_cfg = VoiceRuntimeSettings::from_config(&self.config);
            runtime_cfg.muted = self.voice_muted;
            runtime_cfg.deafened = self.voice_deafened;
            self.local_voice = Some(Arc::new(LocalVoiceSession::start(
                self.sfu_client.clone(),
                runtime_cfg,
            )));
        }

        let voice_ref = self.local_voice.clone();
        let meter_reader = Arc::new(move || match &voice_ref {
            Some(session) => (session.input_level_normalized(), session.device_error()),
            None => (0.0, None),
        });

        let modal = open_voice_settings_dialog(&self.config, meter_reader, window, cx);
        let sub = cx.subscribe(&modal, |this, _, ev: &VoiceSettingsEvent, cx| match ev {
            VoiceSettingsEvent::Changed(snapshot) => {
                this.apply_voice_settings_snapshot(snapshot, cx);
            }
            VoiceSettingsEvent::Closed => {
                this.voice_settings_state = None;
                if this.screen == AppScreen::Lobby
                    && let Some(voice) = this.local_voice.take()
                {
                    voice.stop();
                }
                cx.notify();
            }
        });
        self.voice_settings_state = Some((modal, sub));
        cx.notify();
    }

    fn apply_voice_settings_snapshot(
        &mut self,
        snapshot: &VoiceSettingsSnapshot,
        cx: &mut Context<Self>,
    ) {
        self.config
            .voice_input_device
            .clone_from(&snapshot.input_device);
        self.config
            .voice_output_device
            .clone_from(&snapshot.output_device);
        self.config.voice_activation_mode = snapshot.activation_mode;
        self.config.voice_vad_threshold_db = snapshot.vad_threshold_db;
        self.config.voice_ptt_key.clone_from(&snapshot.ptt_key);
        self.config.voice_noise_suppression = snapshot.noise_suppression;
        self.config.voice_input_gain_pct = snapshot.input_gain_pct;
        let _ = self.config.save();

        self.audio_mixer
            .set_output_device(self.config.voice_output_device.clone());
        self.sync_local_voice_settings();
        if self.config.voice_activation_mode != VoiceActivationMode::PushToTalk {
            self.set_ptt_held(false, cx);
        }
        cx.notify();
    }

    fn sync_local_voice_settings(&self) {
        if let Some(voice) = &self.local_voice {
            let mut runtime_cfg = VoiceRuntimeSettings::from_config(&self.config);
            runtime_cfg.muted = self.voice_muted;
            runtime_cfg.deafened = self.voice_deafened;
            voice.update_settings(runtime_cfg);
        }
    }

    pub(crate) fn toggle_local_voice_mute(&mut self, cx: &mut Context<Self>) {
        if self.voice_deafened {
            // Unmuting while deafened also restores audio output.
            self.voice_deafened = false;
            self.voice_muted = false;
        } else {
            self.voice_muted = !self.voice_muted;
        }
        self.pre_deafen_muted = self.voice_muted;
        self.persist_and_broadcast_voice_state(cx);
    }

    pub(crate) fn toggle_local_voice_deafen(&mut self, cx: &mut Context<Self>) {
        if self.voice_deafened {
            self.voice_deafened = false;
            self.voice_muted = self.pre_deafen_muted;
        } else {
            self.pre_deafen_muted = self.voice_muted;
            self.voice_deafened = true;
            self.voice_muted = true;
        }
        self.persist_and_broadcast_voice_state(cx);
    }

    fn persist_and_broadcast_voice_state(&mut self, cx: &mut Context<Self>) {
        self.config.voice_muted = self.voice_muted;
        self.config.voice_deafened = self.voice_deafened;
        let _ = self.config.save();

        self.audio_mixer.set_deafened(self.voice_deafened);
        self.sync_local_voice_settings();
        if let Some(sfu) = &self.sfu_client {
            sfu.set_voice_state(self.voice_muted, self.voice_deafened);
        }
        if let Some(local_id) = self.local_peer_id
            && let Some(peer) = self.peers.iter_mut().find(|p| p.peer_id == local_id)
        {
            peer.voice.muted = self.voice_muted;
            peer.voice.deafened = self.voice_deafened;
        }
        if self.voice_muted {
            self.local_speaking = false;
        }
        cx.notify();
    }

    fn set_ptt_held(&mut self, held: bool, cx: &mut Context<Self>) {
        if self.ptt_held == held {
            return;
        }
        self.ptt_held = held;
        if let Some(voice) = &self.local_voice {
            voice.set_ptt_held(held);
        }
        cx.notify();
    }

    fn start_local_broadcast(
        &mut self,
        stream_cfg: &StreamConfig,
        source_label: String,
        cx: &mut Context<Self>,
    ) {
        let Some(sfu) = self.sfu_client.clone() else {
            return;
        };
        if let Some(old) = self.local_broadcast.take() {
            old.stop(&sfu);
        }

        self.config.resolution = stream_cfg.resolution;
        self.config.fps = stream_cfg.sanitized_fps();
        let _ = self.config.save();

        self.show_local_preview = false;
        self.video_store.clear_local_preview();
        self.dismissed_warning = None;
        let _rt_guard = self.tokio_rt.enter();
        let flag = Arc::clone(&self.frame_notify_flag);
        let preview_cb = Arc::new(move || {
            flag.store(true, Ordering::Release);
        });
        match LocalBroadcastSession::start(&sfu, stream_cfg, &self.video_store, Some(preview_cb)) {
            Ok(session) => {
                session.set_local_preview_enabled(false);
                self.broadcast_stats = Some(session.stats_snapshot());
                self.local_broadcast = Some(session);
                self.local_broadcast_label = Some(source_label);
                self.ensure_pump_started(cx);
            }
            Err(err) => {
                tracing::warn!("Failed starting local capture: {err}");
                self.local_broadcast_label = None;
                self.warning_banner = Some(format_capture_start_error(&err));
            }
        }
        cx.notify();
    }

    #[must_use]
    pub(crate) fn has_fullscreen_target(&self) -> bool {
        !self.subscribed_peers.is_empty()
            || (self.local_broadcast.is_some() && self.show_local_preview)
    }

    pub(crate) fn apply_os_fullscreen(&mut self, fullscreen: bool, window: &mut Window) {
        let current_target = self
            .pending_os_fullscreen
            .filter(|(_, ts)| ts.elapsed() < Duration::from_millis(800))
            .map_or_else(|| window.is_fullscreen(), |(target, _)| target);
        if current_target != fullscreen {
            window.toggle_fullscreen();
            self.pending_os_fullscreen = Some((fullscreen, Instant::now()));
        }
        self.force_exit_os_fullscreen = false;
    }

    fn reveal_fullscreen_overlays(&mut self, reset_mouse_pos: bool) {
        self.fullscreen_last_activity = Instant::now();
        self.fullscreen_overlay_visible = true;
        if reset_mouse_pos {
            self.fullscreen_last_mouse_pos = None;
        }
    }

    pub(crate) fn handle_fullscreen_mouse_move(
        &mut self,
        pos: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        if !self.is_fullscreen || self.fullscreen_last_mouse_pos == Some(pos) {
            return;
        }
        self.fullscreen_last_mouse_pos = Some(pos);
        let was_visible = self.fullscreen_overlay_visible;
        self.reveal_fullscreen_overlays(false);
        if !was_visible {
            cx.notify();
        }
    }

    pub(crate) fn set_fullscreen(
        &mut self,
        fullscreen: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_fullscreen = self.is_fullscreen;
        self.apply_os_fullscreen(fullscreen, window);
        self.is_fullscreen = fullscreen;
        if fullscreen && !was_fullscreen {
            self.reveal_fullscreen_overlays(true);
        } else if !fullscreen {
            self.fullscreen_overlay_visible = true;
            self.fullscreen_last_mouse_pos = None;
        }
        cx.notify();
    }

    pub(crate) fn toggle_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.is_fullscreen;
        self.set_fullscreen(next, window, cx);
    }

    fn sync_os_fullscreen(&mut self, window: &mut Window) {
        let os_fullscreen = window.is_fullscreen();
        if let Some((target, started_at)) = self.pending_os_fullscreen {
            if os_fullscreen == target || started_at.elapsed() >= Duration::from_millis(800) {
                self.pending_os_fullscreen = None;
            } else {
                return;
            }
        }
        if self.screen != AppScreen::Stage || (!self.is_fullscreen && self.force_exit_os_fullscreen)
        {
            self.force_exit_os_fullscreen = false;
            if os_fullscreen {
                window.toggle_fullscreen();
                self.pending_os_fullscreen = Some((false, Instant::now()));
            }
            self.is_fullscreen = false;
            self.fullscreen_overlay_visible = true;
            self.fullscreen_last_mouse_pos = None;
            return;
        }
        if os_fullscreen != self.is_fullscreen {
            self.is_fullscreen = os_fullscreen;
            if os_fullscreen {
                self.reveal_fullscreen_overlays(true);
            } else {
                self.fullscreen_overlay_visible = true;
                self.fullscreen_last_mouse_pos = None;
            }
        }
    }

    fn clear_local_broadcast_state(&mut self, window: Option<&mut Window>) {
        self.show_local_preview = false;
        self.local_broadcast_label = None;
        self.broadcast_stats = None;
        self.video_store.clear_local_preview();
        if let Some(win) = window {
            self.local_preview_slot.clear(win);
        } else if let Some(img) = self.local_preview_slot.take_image() {
            self.stale_images.push(img);
        }
        if matches!(
            self.stage_layout,
            StageLayout::Focus(VideoTileKey::LocalPreview)
        ) {
            self.stage_layout = StageLayout::Grid;
        }
    }

    fn handle_unexpected_broadcast_stop(&mut self, reason: String, cx: &mut Context<Self>) {
        if let Some(session) = self.local_broadcast.take()
            && let Some(sfu) = self.sfu_client.as_ref()
        {
            session.stop(sfu);
        }
        self.clear_local_broadcast_state(None);
        if self.is_fullscreen && self.subscribed_peers.is_empty() {
            self.is_fullscreen = false;
            self.force_exit_os_fullscreen = true;
        }
        self.warning_banner = Some(reason);
        cx.notify();
    }

    pub(crate) fn toggle_local_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.local_broadcast.is_none() {
            return;
        }
        self.show_local_preview = !self.show_local_preview;
        if let Some(session) = &self.local_broadcast {
            session.set_local_preview_enabled(self.show_local_preview);
        }
        if !self.show_local_preview {
            self.video_store.clear_local_preview();
            self.local_preview_slot.clear(window);
            if matches!(
                self.stage_layout,
                StageLayout::Focus(VideoTileKey::LocalPreview)
            ) {
                self.stage_layout = StageLayout::Grid;
            }
            if self.is_fullscreen && self.subscribed_peers.is_empty() {
                self.set_fullscreen(false, window, cx);
                return;
            }
        }
        cx.notify();
    }

    pub(crate) fn stop_local_broadcast(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(session), Some(sfu)) = (self.local_broadcast.take(), self.sfu_client.as_ref())
        {
            session.stop(sfu);
        }
        self.clear_local_broadcast_state(Some(window));
        if self.is_fullscreen && self.subscribed_peers.is_empty() {
            self.set_fullscreen(false, window, cx);
            return;
        }
        cx.notify();
    }

    pub(crate) fn toggle_peer_subscription(
        &mut self,
        peer_id: PeerId,
        subscribe: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(sfu) = self.sfu_client.as_ref() else {
            return;
        };
        if subscribe {
            self.subscribed_peers.insert(peer_id);
            self.media_receiver.begin_peer(peer_id);
            sfu.set_subscription(peer_id, true, true);
            sfu.request_keyframe(peer_id);
        } else {
            self.subscribed_peers.remove(&peer_id);
            sfu.set_subscription(peer_id, false, false);
            self.media_receiver.stop_peer(peer_id);
            if let Some(mut slot) = self.video_slots.remove(&peer_id) {
                slot.clear(window);
            }
            if matches!(self.stage_layout, StageLayout::Focus(VideoTileKey::Remote(id)) if id == peer_id)
            {
                self.stage_layout = StageLayout::Grid;
            }
        }
        cx.notify();
    }

    pub(crate) fn toggle_peer_mute(&mut self, peer_id: PeerId, cx: &mut Context<Self>) {
        if let Some(ui) = self.peer_sliders.get_mut(&peer_id) {
            ui.muted = !ui.muted;
            self.audio_mixer
                .set_peer_track_muted(peer_id, AudioTrackKind::Stream, ui.muted);
            cx.notify();
        }
    }

    pub(crate) fn toggle_peer_voice_mute(&mut self, peer_id: PeerId, cx: &mut Context<Self>) {
        if let Some(ui) = self.peer_voice_sliders.get_mut(&peer_id) {
            ui.muted = !ui.muted;
            self.audio_mixer
                .set_peer_track_muted(peer_id, AudioTrackKind::Voice, ui.muted);
            if let Some(sfu) = &self.sfu_client {
                sfu.set_voice_peer_muted(peer_id, ui.muted);
            }
            if ui.muted {
                self.speaking_peers.remove(&peer_id);
            }
            cx.notify();
        }
    }

    fn ensure_peer_slider(&mut self, peer_id: PeerId, cx: &mut Context<Self>) {
        if Some(peer_id) == self.local_peer_id {
            return;
        }
        self.peer_sliders.entry(peer_id).or_insert_with(|| {
            let slider = cx.new(|_| {
                SliderState::new()
                    .min(0.0)
                    .max(200.0)
                    .step(5.0)
                    .default_value(100.0)
            });
            let sub = cx.subscribe(&slider, move |this, _, ev: &SliderEvent, cx| {
                let (SliderEvent::Change(val) | SliderEvent::Release(val)) = ev;
                let pct = val.end().clamp(0.0, 200.0).round() as u32;
                if let Some(st) = this.peer_sliders.get_mut(&peer_id) {
                    st.volume_pct = pct;
                }
                this.audio_mixer.set_peer_track_volume(
                    peer_id,
                    AudioTrackKind::Stream,
                    (pct as f32) / 100.0,
                );
                cx.notify();
            });
            PeerAudioUiState {
                slider,
                volume_pct: 100,
                muted: false,
                _sub: Rc::new(sub),
            }
        });

        self.peer_voice_sliders.entry(peer_id).or_insert_with(|| {
            let slider = cx.new(|_| {
                SliderState::new()
                    .min(0.0)
                    .max(200.0)
                    .step(5.0)
                    .default_value(100.0)
            });
            let sub = cx.subscribe(&slider, move |this, _, ev: &SliderEvent, cx| {
                let (SliderEvent::Change(val) | SliderEvent::Release(val)) = ev;
                let pct = val.end().clamp(0.0, 200.0).round() as u32;
                if let Some(st) = this.peer_voice_sliders.get_mut(&peer_id) {
                    st.volume_pct = pct;
                }
                this.audio_mixer.set_peer_track_volume(
                    peer_id,
                    AudioTrackKind::Voice,
                    (pct as f32) / 100.0,
                );
                cx.notify();
            });
            PeerAudioUiState {
                slider,
                volume_pct: 100,
                muted: false,
                _sub: Rc::new(sub),
            }
        });
    }

    #[must_use]
    pub(crate) fn active_warning(&self) -> Option<String> {
        if let Some(w) = &self.warning_banner {
            return Some(w.clone());
        }
        if let Some(bs) = &self.broadcast_stats
            && let Some(w) = &bs.warning
            && self.dismissed_warning.as_ref() != Some(w)
        {
            return Some(w.clone());
        }
        None
    }

    pub(crate) fn dismiss_warning(&mut self, msg: String, cx: &mut Context<Self>) {
        if self.warning_banner.as_ref() == Some(&msg) {
            self.warning_banner = None;
        } else {
            self.dismissed_warning = Some(msg);
        }
        cx.notify();
    }

    pub(crate) fn leave_room(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(sfu) = self.sfu_client.take() {
            if let Some(broadcast) = self.local_broadcast.take() {
                broadcast.stop(&sfu);
            }
            sfu.leave_room();
            sfu.disconnect();
        } else {
            self.local_broadcast = None;
        }
        self.event_rx = None;
        self.reset_stage_state(Some(window), cx);
        self.status_message = None;
        cx.notify();
    }

    fn reset_stage_state(&mut self, window: Option<&mut Window>, _cx: &mut Context<Self>) {
        if let Some(voice) = self.local_voice.take() {
            voice.stop();
        }
        self.media_receiver.attach_sfu(None);
        self.media_receiver.stop_all();
        self.video_store.clear_local_preview();
        self.session_cancel.cancel();
        self.session_cancel = CancellationToken::new();
        self.audio_mixer = PeerAudioMixer::new(self.session_cancel.clone());
        self.audio_mixer
            .set_output_device(self.config.voice_output_device.clone());
        self.audio_mixer.set_deafened(self.voice_deafened);
        self.media_receiver =
            PeerMediaReceiver::new(Arc::clone(&self.video_store), self.audio_mixer.clone());
        let flag = Arc::clone(&self.frame_notify_flag);
        self.media_receiver.set_frame_notifier(Arc::new(move || {
            flag.store(true, Ordering::Release);
        }));

        if let Some(win) = window {
            self.apply_os_fullscreen(false, win);
            for (_, mut slot) in self.video_slots.drain() {
                slot.clear(win);
            }
            self.local_preview_slot.clear(win);
        } else {
            self.force_exit_os_fullscreen = self.is_fullscreen;
            for (_, mut slot) in self.video_slots.drain() {
                if let Some(img) = slot.take_image() {
                    self.stale_images.push(img);
                }
            }
            if let Some(img) = self.local_preview_slot.take_image() {
                self.stale_images.push(img);
            }
        }

        self.screen = AppScreen::Lobby;
        self.room_id.clear();
        self.local_peer_id = None;
        self.peers.clear();
        self.subscribed_peers.clear();
        self.peer_sliders.clear();
        self.peer_voice_sliders.clear();
        self.local_speaking = false;
        self.speaking_peers.clear();
        self.voice_device_error = None;
        self.ptt_held = false;
        self.stage_layout = StageLayout::Grid;
        self.is_fullscreen = false;
        self.show_local_preview = false;
        self.local_broadcast_label = None;
        self.rtt_ms = None;
        self.broadcast_stats = None;
        self.warning_banner = None;
        self.dismissed_warning = None;
    }

    fn ensure_pump_started(&mut self, cx: &mut Context<Self>) {
        if self.pump_active {
            return;
        }
        self.pump_active = true;
        cx.spawn(async move |this, cx| {
            let mut last_stats_tick = Instant::now();
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;

                let keep_going = this.update(cx, |app, cx| {
                    let has_events = app.drain_sfu_events(cx);
                    let mut unexpected_stopped = false;
                    if let Some(reason) = app
                        .local_broadcast
                        .as_ref()
                        .and_then(LocalBroadcastSession::unexpected_stop_reason)
                    {
                        app.handle_unexpected_broadcast_stop(reason, cx);
                        unexpected_stopped = true;
                    }
                    let mut overlay_changed = false;
                    if app.is_fullscreen {
                        let visible_now = should_show_fullscreen_overlays(
                            app.is_fullscreen,
                            app.fullscreen_last_activity,
                            Instant::now(),
                        );
                        if visible_now != app.fullscreen_overlay_visible {
                            app.fullscreen_overlay_visible = visible_now;
                            overlay_changed = true;
                        }
                    }
                    let has_frames = app.frame_notify_flag.swap(false, Ordering::AcqRel);
                    let mut voice_ui_changed = false;
                    if app.screen == AppScreen::Stage {
                        let local_spk = app.local_voice.as_ref().is_some_and(|v| v.is_speaking());
                        if local_spk != app.local_speaking {
                            app.local_speaking = local_spk;
                            voice_ui_changed = true;
                        }
                        let remote_spk = app.audio_mixer.speaking_peers();
                        if remote_spk != app.speaking_peers {
                            app.speaking_peers = remote_spk;
                            voice_ui_changed = true;
                        }
                        let dev_err = app.local_voice.as_ref().and_then(|v| v.device_error());
                        if dev_err != app.voice_device_error {
                            app.voice_device_error = dev_err;
                            voice_ui_changed = true;
                        }
                    }
                    let stats_interval = if app.local_broadcast.is_some() {
                        Duration::from_millis(250)
                    } else {
                        Duration::from_millis(500)
                    };
                    let periodic = last_stats_tick.elapsed() >= stats_interval;
                    if periodic {
                        last_stats_tick = Instant::now();
                        if let Some(sfu) = &app.sfu_client {
                            app.rtt_ms = Some(sfu.counters().rtt_ms);
                        }
                        if let Some(bc) = &app.local_broadcast {
                            app.broadcast_stats = Some(bc.stats_snapshot());
                        }
                    }

                    if has_events
                        || unexpected_stopped
                        || overlay_changed
                        || has_frames
                        || voice_ui_changed
                        || (periodic && app.screen == AppScreen::Stage)
                    {
                        cx.notify();
                    }

                    let active = app.is_connecting
                        || app.sfu_client.is_some()
                        || app.event_rx.is_some()
                        || app.screen == AppScreen::Stage;
                    if !active {
                        app.pump_active = false;
                    }
                    active
                });

                match keep_going {
                    Ok(true) => {}
                    _ => break,
                }
            }
        })
        .detach();
    }

    fn drain_sfu_events(&mut self, cx: &mut Context<Self>) -> bool {
        let mut events = Vec::new();
        if let Some(rx) = &mut self.event_rx {
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
        }
        if events.is_empty() {
            return false;
        }

        for ev in events {
            match ev {
                SfuEvent::TrustRequired { .. }
                | SfuEvent::Connected { .. }
                | SfuEvent::ForceKeyframe => {}
                SfuEvent::RoomJoined {
                    room_id,
                    local_peer_id,
                    peers,
                } => {
                    self.is_connecting = false;
                    self.status_message = None;
                    self.screen = AppScreen::Stage;
                    self.room_id = room_id;
                    self.local_peer_id = Some(local_peer_id);
                    self.peers = peers;
                    let ids: Vec<PeerId> = self.peers.iter().map(|p| p.peer_id).collect();
                    for id in ids {
                        self.ensure_peer_slider(id, cx);
                    }
                    if let Some(prev_voice) = self.local_voice.take() {
                        prev_voice.stop();
                    }
                    let mut voice_cfg = VoiceRuntimeSettings::from_config(&self.config);
                    voice_cfg.muted = self.voice_muted;
                    voice_cfg.deafened = self.voice_deafened;
                    self.local_voice = Some(Arc::new(LocalVoiceSession::start(
                        self.sfu_client.clone(),
                        voice_cfg,
                    )));
                    self.audio_mixer.set_deafened(self.voice_deafened);
                    if let Some(sfu) = &self.sfu_client {
                        sfu.set_voice_state(self.voice_muted, self.voice_deafened);
                    }
                }
                SfuEvent::PeerJoined(peer) => {
                    let pid = peer.peer_id;
                    if let Some(existing) = self.peers.iter_mut().find(|p| p.peer_id == pid) {
                        *existing = peer;
                    } else {
                        self.peers.push(peer);
                    }
                    self.ensure_peer_slider(pid, cx);
                }
                SfuEvent::PeerLeft { peer_id } => {
                    self.peers.retain(|p| p.peer_id != peer_id);
                    self.subscribed_peers.remove(&peer_id);
                    self.peer_sliders.remove(&peer_id);
                    self.peer_voice_sliders.remove(&peer_id);
                    self.speaking_peers.remove(&peer_id);
                    self.media_receiver.remove_peer_completely(peer_id);
                    if matches!(self.stage_layout, StageLayout::Focus(VideoTileKey::Remote(id)) if id == peer_id)
                    {
                        self.stage_layout = StageLayout::Grid;
                    }
                }
                SfuEvent::PeerBroadcastUpdated { peer_id, metadata } => {
                    let stopped = metadata.is_none();
                    if let Some(p) = self.peers.iter_mut().find(|p| p.peer_id == peer_id) {
                        p.active_stream = metadata;
                    }
                    if stopped {
                        self.subscribed_peers.remove(&peer_id);
                        self.media_receiver.stop_peer(peer_id);
                        if matches!(self.stage_layout, StageLayout::Focus(VideoTileKey::Remote(id)) if id == peer_id)
                        {
                            self.stage_layout = StageLayout::Grid;
                        }
                    }
                }
                SfuEvent::PeerVoiceStateUpdated { peer_id, voice } => {
                    if let Some(p) = self.peers.iter_mut().find(|p| p.peer_id == peer_id) {
                        p.voice = voice;
                    }
                }
                SfuEvent::RttUpdated { rtt_ms } => {
                    self.rtt_ms = Some(rtt_ms);
                }
                SfuEvent::ServerError { code, message } => {
                    tracing::warn!(?code, %message, "Server returned control error");
                    self.is_connecting = false;
                    let friendly = format_server_error(code);
                    if self.screen == AppScreen::Lobby {
                        if matches!(code, ControlErrorCode::Unauthorized) {
                            self.show_advanced_lobby = true;
                        }
                        self.status_message = Some((friendly, true));
                        if let Some(sfu) = self.sfu_client.take() {
                            sfu.disconnect();
                        }
                    } else {
                        self.warning_banner = Some(friendly);
                    }
                }
                SfuEvent::Disconnected { kind, reason } => {
                    tracing::warn!(?kind, %reason, "Disconnected from server");
                    self.is_connecting = false;
                    if let Some(bc) = self.local_broadcast.take()
                        && let Some(sfu) = &self.sfu_client
                    {
                        bc.stop(sfu);
                    }
                    self.sfu_client = None;
                    self.event_rx = None;
                    let was_stage = self.screen == AppScreen::Stage;
                    self.reset_stage_state(None, cx);
                    if was_stage || self.tofu_prompt.is_none() {
                        self.status_message = Some((format_disconnect_reason(kind), true));
                    }
                }
            }
        }
        true
    }
}

impl Drop for AppView {
    fn drop(&mut self) {
        if let Some(voice) = self.local_voice.take() {
            voice.stop();
        }
        if let Some(sfu) = self.sfu_client.take() {
            if let Some(bc) = self.local_broadcast.take() {
                bc.stop(&sfu);
            }
            sfu.disconnect();
        }
        self.media_receiver.stop_all();
        self.session_cancel.cancel();
    }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for stale in self.stale_images.drain(..) {
            let _ = window.drop_image(stale);
        }
        self.sync_os_fullscreen(window);
        let body = match self.screen {
            AppScreen::Lobby => render_lobby(self, window, cx).into_any_element(),
            AppScreen::Stage => render_stage(self, window, cx).into_any_element(),
        };
        let show_dialog_scrim = window.has_active_dialog(cx);
        let corner_radii = window_corner_radii(window, cx);
        let scrim_color = dialog_scrim_color(cx.theme().is_dark());

        div()
            .relative()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                this.handle_fullscreen_mouse_move(event.position, cx);
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && this.is_fullscreen {
                    this.set_fullscreen(false, window, cx);
                } else if event.keystroke.key.eq_ignore_ascii_case("f11")
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.platform
                {
                    if this.is_fullscreen {
                        this.set_fullscreen(false, window, cx);
                    } else if this.screen == AppScreen::Stage && this.has_fullscreen_target() {
                        this.set_fullscreen(true, window, cx);
                    }
                } else if event.keystroke.modifiers.control
                    && event.keystroke.modifiers.shift
                    && event.keystroke.key.eq_ignore_ascii_case("s")
                {
                    this.show_stats = !this.show_stats;
                    if this.is_fullscreen {
                        this.reveal_fullscreen_overlays(false);
                    }
                    cx.notify();
                } else if this.screen == AppScreen::Stage
                    && event.keystroke.modifiers.control
                    && event.keystroke.modifiers.shift
                    && event.keystroke.key.eq_ignore_ascii_case("m")
                {
                    this.toggle_local_voice_mute(cx);
                } else if this.screen == AppScreen::Stage
                    && event.keystroke.modifiers.control
                    && event.keystroke.modifiers.shift
                    && event.keystroke.key.eq_ignore_ascii_case("d")
                {
                    this.toggle_local_voice_deafen(cx);
                } else if this.screen == AppScreen::Stage
                    && this.config.voice_activation_mode == VoiceActivationMode::PushToTalk
                    && this.voice_settings_state.is_none()
                    && !event.keystroke.modifiers.control
                    && !event.keystroke.modifiers.alt
                    && !event.keystroke.modifiers.platform
                    && event
                        .keystroke
                        .key
                        .eq_ignore_ascii_case(&this.config.voice_ptt_key)
                {
                    this.set_ptt_held(true, cx);
                }
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, _, cx| {
                if this.ptt_held
                    && event
                        .keystroke
                        .key
                        .eq_ignore_ascii_case(&this.config.voice_ptt_key)
                {
                    this.set_ptt_held(false, cx);
                }
            }))
            .child(body)
            .when(show_dialog_scrim, |el| {
                el.child(
                    div()
                        .absolute()
                        .inset_0()
                        .rounded_tl(corner_radii.top_left)
                        .rounded_tr(corner_radii.top_right)
                        .rounded_bl(corner_radii.bottom_left)
                        .rounded_br(corner_radii.bottom_right)
                        .bg(scrim_color),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fullscreen_overlay_visibility_timeout() {
        let t0 = Instant::now();
        // Outside fullscreen, overlays always stay visible regardless of elapsed idle time.
        assert!(should_show_fullscreen_overlays(
            false,
            t0,
            t0 + Duration::from_secs(30)
        ));

        // Inside fullscreen, overlays remain visible until 5s of inactivity.
        assert!(should_show_fullscreen_overlays(
            true,
            t0,
            t0 + Duration::from_millis(4_999)
        ));
        assert!(!should_show_fullscreen_overlays(
            true,
            t0,
            t0 + Duration::from_secs(5)
        ));
        assert!(!should_show_fullscreen_overlays(
            true,
            t0,
            t0 + Duration::from_secs(12)
        ));

        // New mouse activity resets the 5s window.
        let t_move = t0 + Duration::from_secs(12);
        assert!(should_show_fullscreen_overlays(
            true,
            t_move,
            t_move + Duration::from_secs(2)
        ));
        assert!(!should_show_fullscreen_overlays(
            true,
            t_move,
            t_move + Duration::from_secs(5)
        ));
    }

    #[test]
    fn test_humanized_server_connection_and_disconnect_errors() {
        rust_i18n::set_locale("en");
        let server_codes = [
            ControlErrorCode::ProtocolMismatch,
            ControlErrorCode::Unauthorized,
            ControlErrorCode::InvalidPassword,
            ControlErrorCode::RoomNotFound,
            ControlErrorCode::NotInRoom,
            ControlErrorCode::BadRequest,
            ControlErrorCode::Internal,
        ];
        for code in server_codes {
            let msg = format_server_error(code);
            assert_ne!(msg, "");
            assert!(!msg.contains("SFU"));
            assert!(!msg.contains(&format!("{code:?}")));
        }

        let unauth_err = NetworkError::ServerRejected {
            code: ControlErrorCode::Unauthorized,
            message: "invalid token".to_string(),
        };
        assert_eq!(
            format_connection_error(&unauth_err),
            format_server_error(ControlErrorCode::Unauthorized)
        );
        assert!(is_unauthorized_error(&unauth_err));
        assert_eq!(
            format_connection_error(&NetworkError::ServerRejected {
                code: ControlErrorCode::ProtocolMismatch,
                message: "expected v4".to_string(),
            }),
            format_server_error(ControlErrorCode::ProtocolMismatch)
        );
        assert_eq!(
            format_connection_error(&NetworkError::InvalidServerAddress {
                addr: "bad".to_string(),
            }),
            "Invalid server address. Use the format example.com:4433."
        );
        assert_eq!(
            format_connection_error(&NetworkError::NoResolvedAddress {
                host: "bad.local:4433".to_string(),
            }),
            "Server not found. Check the address you entered."
        );
        assert_eq!(
            format_connection_error(&NetworkError::HandshakeTimeout),
            "The server did not respond in time. Check your connection and try again."
        );
        assert_eq!(
            format_connection_error(&NetworkError::Connection(quinn::ConnectionError::Reset)),
            "Could not reach the server. Check if it is running."
        );
        assert_eq!(
            format_connection_error(&NetworkError::HandshakeClosed),
            "Could not connect to the server. Check the address and your internet connection."
        );

        assert_eq!(
            format_disconnect_reason(DisconnectKind::TimedOut),
            "Connection lost: the server stopped responding."
        );
        assert_eq!(
            format_disconnect_reason(DisconnectKind::Closed),
            "Connection closed by the server."
        );
        assert_eq!(
            format_disconnect_reason(DisconnectKind::Reset),
            "Connection interrupted unexpectedly."
        );
        assert_eq!(
            format_disconnect_reason(DisconnectKind::Other),
            "You were disconnected from the server."
        );

        assert_eq!(
            format_capture_start_error(&MediaError::SourceNotFound("Monitor id=1".to_string())),
            "Could not find the selected screen or window."
        );
        assert_eq!(
            format_capture_start_error(&MediaError::Cancelled(
                "Portal returned no PipeWire streams".to_string()
            )),
            "Screen sharing cancelled."
        );
        assert_eq!(
            format_capture_start_error(&MediaError::VideoCapture("xcap error".to_string())),
            "Could not start screen sharing."
        );
    }
}
