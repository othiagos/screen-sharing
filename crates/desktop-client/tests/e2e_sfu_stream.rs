//! End-to-end QUIC SFU streaming integration tests.

use std::sync::Arc;
use std::time::{Duration, Instant};

use desktop_client::media::mock::{MockAudioCapturer, MockVideoCapturer};
use desktop_client::media::voice::{OpusVoiceEncoder, VOICE_FRAME_SAMPLES_20MS, VOICE_SAMPLE_RATE};
use desktop_client::media::{
    AudioCapturer, AudioTrackKind, LocalBroadcastSession, MediaError, PeerAudioMixer,
    PeerMediaReceiver, PeerVideoStore, RawAudioFrame, RawVideoFrame, VideoCapturer,
};
use desktop_client::net::{
    ConnectOutcome, ConnectRequest, MediaSink, SfuClient, SfuEvent, connect_sfu,
};
use sfu_server::tls::TlsSource;
use sfu_server::{SfuServerConfig, spawn_sfu_server};
use shared_protocol::{
    AUDIO_FLAG_MONO, AUDIO_FLAG_OPUS, AUDIO_FLAG_VOICE, AudioCaptureMode, AudioPacketHeader,
    CaptureTarget, ControlErrorCode, PeerId, StreamConfig, TEXT_FOCUS_FPS, TargetResolution,
    VoicePeerState,
};
use tokio::sync::mpsc;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

struct PeerHarness {
    client: SfuClient,
    events: mpsc::UnboundedReceiver<SfuEvent>,
    video_store: Arc<PeerVideoStore>,
    audio_mixer: PeerAudioMixer,
    receiver: Arc<PeerMediaReceiver>,
    cancel: CancellationToken,
}

async fn connect_peer(
    server_addr: &str,
    nickname: &str,
    auth_token: Option<&str>,
    fingerprint: &str,
) -> anyhow::Result<PeerHarness> {
    let cancel = CancellationToken::new();
    let video_store = PeerVideoStore::new();
    let audio_mixer = PeerAudioMixer::new_headless(cancel.clone());
    let receiver = PeerMediaReceiver::new(Arc::clone(&video_store), audio_mixer.clone());
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();

    let media_sink: Arc<dyn MediaSink> = receiver.clone();
    let outcome = connect_sfu(
        ConnectRequest {
            server_addr: server_addr.to_string(),
            nickname: nickname.to_string(),
            auth_token: auth_token.map(str::to_string),
            pinned_fingerprint: Some(fingerprint.to_string()),
        },
        ev_tx,
        media_sink,
    )
    .await?;

    let client = match outcome {
        ConnectOutcome::Connected(c) => c,
        ConnectOutcome::TrustRequired { .. } => {
            anyhow::bail!("Unexpected TrustRequired with pinned fingerprint");
        }
    };
    receiver.attach_sfu(Some(client.clone()));

    Ok(PeerHarness {
        client,
        events: ev_rx,
        video_store,
        audio_mixer,
        receiver,
        cancel,
    })
}

async fn wait_for_event<F, T>(
    rx: &mut mpsc::UnboundedReceiver<SfuEvent>,
    timeout: Duration,
    mut pred: F,
) -> anyhow::Result<T>
where
    F: FnMut(SfuEvent) -> Option<T>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("Timed out waiting for expected SfuEvent");
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(ev)) => {
                if let Some(matched) = pred(ev) {
                    return Ok(matched);
                }
            }
            Ok(None) => anyhow::bail!("Event channel closed unexpectedly"),
            Err(_) => anyhow::bail!("Timed out waiting for SfuEvent"),
        }
    }
}

#[tokio::test]
async fn test_headless_three_peer_quic_sfu_stream_and_auth() -> anyhow::Result<()> {
    let (bound_addr, fingerprint, _state, server_task) = spawn_sfu_server(SfuServerConfig {
        bind_addr: "127.0.0.1:0".parse()?,
        auth_token: Some("top-secret-token".to_string()),
        tls: TlsSource::SelfSigned {
            cert_dir: None,
            extra_sans: vec![],
        },
    })
    .await?;
    let addr_str = bound_addr.to_string();

    // 1. Verify wrong server auth token is rejected cleanly
    let bad_auth = connect_peer(&addr_str, "Intruder", Some("bad-token"), &fingerprint).await;
    if let Ok(mut intruder) = bad_auth {
        let rejected = wait_for_event(
            &mut intruder.events,
            Duration::from_secs(3),
            |ev| match ev {
                SfuEvent::ServerError {
                    code: ControlErrorCode::Unauthorized,
                    ..
                }
                | SfuEvent::Disconnected { .. } => Some(()),
                _ => None,
            },
        )
        .await;
        assert!(rejected.is_ok(), "Expected Unauthorized or Disconnected");
        intruder.receiver.stop_all();
        intruder.cancel.cancel();
    }

    // 2. Broadcaster connects and creates password-protected room
    let mut broadcaster = connect_peer(
        &addr_str,
        "Broadcaster",
        Some("top-secret-token"),
        &fingerprint,
    )
    .await?;
    let broadcaster_id: PeerId = broadcaster.client.local_peer_id();
    broadcaster
        .client
        .create_room(Some("game-night".to_string()));
    let room_id = wait_for_event(&mut broadcaster.events, Duration::from_secs(3), |ev| {
        if let SfuEvent::RoomJoined { room_id, .. } = ev {
            Some(room_id)
        } else {
            None
        }
    })
    .await?;

    // 3. ViewerA tries wrong room password, then joins with correct password
    let mut viewer_a =
        connect_peer(&addr_str, "ViewerA", Some("top-secret-token"), &fingerprint).await?;
    viewer_a
        .client
        .join_room(room_id.clone(), Some("wrong-pass".to_string()));
    wait_for_event(
        &mut viewer_a.events,
        Duration::from_secs(3),
        |ev| match ev {
            SfuEvent::ServerError {
                code: ControlErrorCode::InvalidPassword,
                ..
            } => Some(()),
            _ => None,
        },
    )
    .await?;

    viewer_a
        .client
        .join_room(room_id.clone(), Some("game-night".to_string()));
    wait_for_event(&mut viewer_a.events, Duration::from_secs(3), |ev| {
        if let SfuEvent::RoomJoined { .. } = ev {
            Some(())
        } else {
            None
        }
    })
    .await?;

    // 4. Broadcaster starts headless 640x360@30fps video + 440Hz audio stream
    let stream_cfg = StreamConfig {
        target: CaptureTarget::Monitor {
            id: 0,
            name: "MockMonitor".to_string(),
        },
        resolution: TargetResolution::R720p,
        fps: 30,
        audio_mode: AudioCaptureMode::SystemGlobal,
    };

    let video_cap: Arc<dyn VideoCapturer> = Arc::new(MockVideoCapturer::new(640, 360));
    let audio_cap: Arc<dyn AudioCapturer> = Arc::new(MockAudioCapturer::new());
    let broadcast = LocalBroadcastSession::start_with_capturers(
        &broadcaster.client,
        &stream_cfg,
        &video_cap,
        &audio_cap,
        &broadcaster.video_store,
        None,
    )?;

    wait_for_event(
        &mut viewer_a.events,
        Duration::from_secs(3),
        |ev| match ev {
            SfuEvent::PeerBroadcastUpdated {
                peer_id,
                metadata: Some(_),
            } if peer_id == broadcaster_id => Some(()),
            _ => None,
        },
    )
    .await?;

    // 5. ViewerA subscribes immediately and verifies >= 25 video frames + >= 35 audio packets
    viewer_a.client.set_subscription(broadcaster_id, true, true);
    viewer_a.client.request_keyframe(broadcaster_id);

    let deadline_a = Instant::now() + Duration::from_secs(6);
    let mut viewer_a_frames = 0u64;
    let mut viewer_a_audio_pkts = 0u64;
    while Instant::now() < deadline_a {
        viewer_a_frames = viewer_a.video_store.latest_peer_generation(broadcaster_id);
        viewer_a_audio_pkts = viewer_a
            .audio_mixer
            .peer_audio_stats(broadcaster_id)
            .map_or(0, |s| s.3);
        if viewer_a_frames >= 25 && viewer_a_audio_pkts >= 35 {
            break;
        }
        sleep(Duration::from_millis(30)).await;
    }

    assert!(
        viewer_a_frames >= 25,
        "ViewerA expected >= 25 decoded video frames, got {viewer_a_frames}"
    );
    assert!(
        viewer_a_audio_pkts >= 35,
        "ViewerA expected >= 35 decoded Opus audio packets, got {viewer_a_audio_pkts}"
    );
    let sample_frame = viewer_a
        .video_store
        .latest_peer_frame(broadcaster_id)
        .expect("ViewerA decoded frame missing");
    assert_eq!(sample_frame.width, 640);
    assert_eq!(sample_frame.height, 360);
    assert_eq!(
        sample_frame.bgra_len,
        (sample_frame.width * sample_frame.height * 4) as usize
    );
    assert!(sample_frame.image.is_some());

    // 6. Late joiner ViewerB joins 700ms+ into stream, subscribes (verifies forced IDR keyframe)
    let mut viewer_b =
        connect_peer(&addr_str, "ViewerB", Some("top-secret-token"), &fingerprint).await?;
    viewer_b
        .client
        .join_room(room_id.clone(), Some("game-night".to_string()));
    wait_for_event(&mut viewer_b.events, Duration::from_secs(3), |ev| {
        if let SfuEvent::RoomJoined { .. } = ev {
            Some(())
        } else {
            None
        }
    })
    .await?;

    viewer_b.client.set_subscription(broadcaster_id, true, true);
    viewer_b.client.request_keyframe(broadcaster_id);

    let deadline_b = Instant::now() + Duration::from_secs(4);
    let mut late_viewer_frames = 0u64;
    while Instant::now() < deadline_b {
        late_viewer_frames = viewer_b.video_store.latest_peer_generation(broadcaster_id);
        if late_viewer_frames >= 4 {
            break;
        }
        sleep(Duration::from_millis(30)).await;
    }
    assert!(
        late_viewer_frames >= 4,
        "Late subscriber ViewerB expected >= 4 decoded frames via forced IDR, got {late_viewer_frames}"
    );

    // 7. ViewerB unsubscribes and stops receiving new frames while ViewerA keeps advancing
    viewer_b
        .client
        .set_subscription(broadcaster_id, false, false);
    sleep(Duration::from_millis(150)).await;
    let late_frozen_gen = viewer_b.video_store.latest_peer_generation(broadcaster_id);
    let viewer_a_before_gen = viewer_a.video_store.latest_peer_generation(broadcaster_id);

    sleep(Duration::from_millis(600)).await;
    let late_after_gen = viewer_b.video_store.latest_peer_generation(broadcaster_id);
    let viewer_a_after_gen = viewer_a.video_store.latest_peer_generation(broadcaster_id);

    assert_eq!(
        late_frozen_gen, late_after_gen,
        "Unsubscribed ViewerB should stop advancing video frames"
    );
    assert!(
        viewer_a_after_gen > viewer_a_before_gen,
        "ViewerA should continue advancing video frames ({viewer_a_before_gen} -> {viewer_a_after_gen})"
    );

    // Clean shutdown
    broadcast.stop(&broadcaster.client);
    wait_for_event(
        &mut viewer_a.events,
        Duration::from_secs(3),
        |ev| match ev {
            SfuEvent::PeerBroadcastUpdated {
                peer_id,
                metadata: None,
            } if peer_id == broadcaster_id => Some(()),
            _ => None,
        },
    )
    .await?;

    broadcaster.receiver.stop_all();
    viewer_a.receiver.stop_all();
    viewer_b.receiver.stop_all();
    broadcaster.client.disconnect();
    viewer_a.client.disconnect();
    viewer_b.client.disconnect();
    broadcaster.cancel.cancel();
    viewer_a.cancel.cancel();
    viewer_b.cancel.cancel();
    server_task.abort();

    Ok(())
}

struct EndingVideoCapturer;

impl VideoCapturer for EndingVideoCapturer {
    fn start_capture(
        &self,
        _target: CaptureTarget,
        _resolution: TargetResolution,
        _fps: u8,
        tx: mpsc::Sender<RawVideoFrame>,
        _cancel: CancellationToken,
    ) -> Result<(), MediaError> {
        tokio::spawn(async move {
            for idx in 0..2u64 {
                let frame = RawVideoFrame {
                    width: 320,
                    height: 180,
                    rgba: MockVideoCapturer::generate_smpte_bars(320, 180, idx).into(),
                    is_bgra: false,
                    timestamp_us: idx * 33_333,
                };
                if tx.send(frame).await.is_err() {
                    return;
                }
                sleep(Duration::from_millis(25)).await;
            }
            // Drop `tx` to simulate captured process/window termination.
        });
        Ok(())
    }
}

struct ObservingAudioCapturer {
    observed_cancel: Arc<parking_lot::Mutex<Option<CancellationToken>>>,
}

impl AudioCapturer for ObservingAudioCapturer {
    fn start_capture(
        &self,
        _mode: AudioCaptureMode,
        _tx: mpsc::Sender<RawAudioFrame>,
        cancel: CancellationToken,
    ) -> Result<(), MediaError> {
        *self.observed_cancel.lock() = Some(cancel);
        Ok(())
    }
}

#[tokio::test]
async fn test_unexpected_capture_end_stops_broadcast_and_notifies_peers() -> anyhow::Result<()> {
    let (bound_addr, fingerprint, _state, server_task) = spawn_sfu_server(SfuServerConfig {
        bind_addr: "127.0.0.1:0".parse()?,
        auth_token: None,
        tls: TlsSource::SelfSigned {
            cert_dir: None,
            extra_sans: vec![],
        },
    })
    .await?;
    let addr_str = bound_addr.to_string();

    let mut broadcaster = connect_peer(&addr_str, "Broadcaster", None, &fingerprint).await?;
    let broadcaster_id = broadcaster.client.local_peer_id();
    broadcaster.client.create_room(None);
    let room_id = wait_for_event(&mut broadcaster.events, Duration::from_secs(3), |ev| {
        if let SfuEvent::RoomJoined { room_id, .. } = ev {
            Some(room_id)
        } else {
            None
        }
    })
    .await?;

    let mut viewer = connect_peer(&addr_str, "Viewer", None, &fingerprint).await?;
    viewer.client.join_room(room_id, None);
    wait_for_event(&mut viewer.events, Duration::from_secs(3), |ev| {
        if let SfuEvent::RoomJoined { .. } = ev {
            Some(())
        } else {
            None
        }
    })
    .await?;

    let observed_audio_cancel = Arc::new(parking_lot::Mutex::new(None));
    let stream_cfg = StreamConfig {
        target: CaptureTarget::Window {
            id: 777,
            title: "ClosedGame".to_string(),
            pid: 99_999,
        },
        resolution: TargetResolution::R720p,
        fps: 30,
        audio_mode: AudioCaptureMode::SystemGlobal,
    };

    let video_cap: Arc<dyn VideoCapturer> = Arc::new(EndingVideoCapturer);
    let audio_cap: Arc<dyn AudioCapturer> = Arc::new(ObservingAudioCapturer {
        observed_cancel: Arc::clone(&observed_audio_cancel),
    });
    let broadcast = LocalBroadcastSession::start_with_capturers(
        &broadcaster.client,
        &stream_cfg,
        &video_cap,
        &audio_cap,
        &broadcaster.video_store,
        None,
    )?;

    wait_for_event(&mut viewer.events, Duration::from_secs(3), |ev| match ev {
        SfuEvent::PeerBroadcastUpdated {
            peer_id,
            metadata: Some(_),
        } if peer_id == broadcaster_id => Some(()),
        _ => None,
    })
    .await?;

    // Without calling broadcast.stop(), viewer should automatically receive metadata: None.
    wait_for_event(&mut viewer.events, Duration::from_secs(4), |ev| match ev {
        SfuEvent::PeerBroadcastUpdated {
            peer_id,
            metadata: None,
        } if peer_id == broadcaster_id => Some(()),
        _ => None,
    })
    .await?;

    let reason = broadcast
        .unexpected_stop_reason()
        .expect("unexpected stop reason should be populated");
    assert!(reason.contains("closed"));

    let audio_cancel = observed_audio_cancel
        .lock()
        .clone()
        .expect("audio capturer should have received cancellation token");
    assert!(
        audio_cancel.is_cancelled(),
        "audio capture should be cancelled automatically when video capture ends"
    );
    assert!(broadcaster.video_store.latest_local_preview().is_none());

    broadcaster.receiver.stop_all();
    viewer.receiver.stop_all();
    broadcaster.client.disconnect();
    viewer.client.disconnect();
    broadcaster.cancel.cancel();
    viewer.cancel.cancel();
    server_task.abort();

    Ok(())
}

#[tokio::test]
async fn test_reading_mode_5fps_vbr_stream_end_to_end() -> anyhow::Result<()> {
    let (bound_addr, fingerprint, _state, server_task) = spawn_sfu_server(SfuServerConfig {
        bind_addr: "127.0.0.1:0".parse()?,
        auth_token: None,
        tls: TlsSource::SelfSigned {
            cert_dir: None,
            extra_sans: vec![],
        },
    })
    .await?;
    let addr_str = bound_addr.to_string();

    let mut broadcaster = connect_peer(&addr_str, "ReaderHost", None, &fingerprint).await?;
    let broadcaster_id = broadcaster.client.local_peer_id();
    broadcaster.client.create_room(None);
    let room_id = wait_for_event(&mut broadcaster.events, Duration::from_secs(3), |ev| {
        if let SfuEvent::RoomJoined { room_id, .. } = ev {
            Some(room_id)
        } else {
            None
        }
    })
    .await?;

    let mut viewer = connect_peer(&addr_str, "ReaderViewer", None, &fingerprint).await?;
    viewer.client.join_room(room_id, None);
    wait_for_event(&mut viewer.events, Duration::from_secs(3), |ev| {
        if let SfuEvent::RoomJoined { .. } = ev {
            Some(())
        } else {
            None
        }
    })
    .await?;

    let stream_cfg = StreamConfig {
        target: CaptureTarget::Monitor {
            id: 0,
            name: "ReadingMonitor".to_string(),
        },
        resolution: TargetResolution::R720p,
        fps: TEXT_FOCUS_FPS,
        audio_mode: AudioCaptureMode::None,
    };

    let video_cap: Arc<dyn VideoCapturer> = Arc::new(MockVideoCapturer::new(640, 360));
    let audio_cap: Arc<dyn AudioCapturer> = Arc::new(MockAudioCapturer::new());
    let broadcast = LocalBroadcastSession::start_with_capturers(
        &broadcaster.client,
        &stream_cfg,
        &video_cap,
        &audio_cap,
        &broadcaster.video_store,
        None,
    )?;

    let announced_meta =
        wait_for_event(&mut viewer.events, Duration::from_secs(3), |ev| match ev {
            SfuEvent::PeerBroadcastUpdated {
                peer_id,
                metadata: Some(meta),
            } if peer_id == broadcaster_id => Some(meta),
            _ => None,
        })
        .await?;
    assert_eq!(announced_meta.fps, TEXT_FOCUS_FPS);
    assert_eq!(announced_meta.codec_name, "Tiles-4:4:4");
    assert!(!announced_meta.has_audio);

    viewer.client.set_subscription(broadcaster_id, true, false);
    viewer.client.request_keyframe(broadcaster_id);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut frames = 0u64;
    while Instant::now() < deadline {
        frames = viewer.video_store.latest_peer_generation(broadcaster_id);
        if frames >= 4 {
            break;
        }
        sleep(Duration::from_millis(40)).await;
    }
    assert!(
        frames >= 4,
        "Expected >= 4 decoded 5fps reading-mode frames, got {frames}"
    );

    let stats = broadcast.stats_snapshot();
    assert_eq!(stats.configured_fps, u32::from(TEXT_FOCUS_FPS));
    assert_eq!(stats.effective_fps, u32::from(TEXT_FOCUS_FPS));
    assert_eq!(stats.max_bitrate_kbps, 900);
    assert!(
        stats.target_bitrate_kbps >= 600 && stats.target_bitrate_kbps <= 900,
        "Expected 720p 5fps VBR target inside [600, 900] kbps, got {}",
        stats.target_bitrate_kbps
    );

    broadcast.stop(&broadcaster.client);
    broadcaster.receiver.stop_all();
    viewer.receiver.stop_all();
    broadcaster.client.disconnect();
    viewer.client.disconnect();
    broadcaster.cancel.cancel();
    viewer.cancel.cancel();
    server_task.abort();

    Ok(())
}

#[tokio::test]
async fn broadcaster_restart_resumes_viewer_audio_immediately() -> anyhow::Result<()> {
    let (bound_addr, fingerprint, _state, server_task) = spawn_sfu_server(SfuServerConfig {
        bind_addr: "127.0.0.1:0".parse()?,
        auth_token: None,
        tls: TlsSource::SelfSigned {
            cert_dir: None,
            extra_sans: vec![],
        },
    })
    .await?;
    let addr_str = bound_addr.to_string();

    let mut broadcaster = connect_peer(&addr_str, "RestartHost", None, &fingerprint).await?;
    let broadcaster_id = broadcaster.client.local_peer_id();
    broadcaster.client.create_room(None);
    let room_id = wait_for_event(&mut broadcaster.events, Duration::from_secs(3), |ev| {
        if let SfuEvent::RoomJoined { room_id, .. } = ev {
            Some(room_id)
        } else {
            None
        }
    })
    .await?;

    let mut viewer = connect_peer(&addr_str, "RestartViewer", None, &fingerprint).await?;
    viewer.client.join_room(room_id, None);
    wait_for_event(&mut viewer.events, Duration::from_secs(3), |ev| {
        if let SfuEvent::RoomJoined { .. } = ev {
            Some(())
        } else {
            None
        }
    })
    .await?;

    let stream_cfg = StreamConfig {
        target: CaptureTarget::Monitor {
            id: 0,
            name: "RestartMonitor".to_string(),
        },
        resolution: TargetResolution::R720p,
        fps: 30,
        audio_mode: AudioCaptureMode::SystemGlobal,
    };

    // 1. Start first broadcast and verify viewer decodes audio packets.
    let video_cap_first: Arc<dyn VideoCapturer> = Arc::new(MockVideoCapturer::new(320, 180));
    let audio_cap_first: Arc<dyn AudioCapturer> = Arc::new(MockAudioCapturer::new());
    let first_broadcast = LocalBroadcastSession::start_with_capturers(
        &broadcaster.client,
        &stream_cfg,
        &video_cap_first,
        &audio_cap_first,
        &broadcaster.video_store,
        None,
    )?;

    wait_for_event(&mut viewer.events, Duration::from_secs(3), |ev| match ev {
        SfuEvent::PeerBroadcastUpdated {
            peer_id,
            metadata: Some(_),
        } if peer_id == broadcaster_id => Some(()),
        _ => None,
    })
    .await?;

    viewer.receiver.begin_peer(broadcaster_id);
    viewer.client.set_subscription(broadcaster_id, true, true);
    viewer.client.request_keyframe(broadcaster_id);

    let first_deadline = Instant::now() + Duration::from_secs(4);
    let mut first_audio_pkts = 0u64;
    while Instant::now() < first_deadline {
        first_audio_pkts = viewer
            .audio_mixer
            .peer_audio_stats(broadcaster_id)
            .map_or(0, |s| s.3);
        if first_audio_pkts >= 10 {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert!(
        first_audio_pkts >= 10,
        "viewer expected >= 10 decoded Opus packets in first broadcast, got {first_audio_pkts}"
    );

    // 2. Stop first broadcast; mirror AppView cleanup on PeerBroadcastUpdated(None).
    first_broadcast.stop(&broadcaster.client);
    wait_for_event(&mut viewer.events, Duration::from_secs(3), |ev| match ev {
        SfuEvent::PeerBroadcastUpdated {
            peer_id,
            metadata: None,
        } if peer_id == broadcaster_id => Some(()),
        _ => None,
    })
    .await?;
    viewer.receiver.stop_peer(broadcaster_id);
    assert!(
        viewer
            .audio_mixer
            .peer_audio_stats(broadcaster_id)
            .is_none(),
        "stop_peer on broadcast end must clear stale audio track"
    );

    // 3. Immediately restart broadcast (audio_seq restarts at 1) and re-subscribe viewer.
    let video_cap_second: Arc<dyn VideoCapturer> = Arc::new(MockVideoCapturer::new(320, 180));
    let audio_cap_second: Arc<dyn AudioCapturer> = Arc::new(MockAudioCapturer::new());
    let second_broadcast = LocalBroadcastSession::start_with_capturers(
        &broadcaster.client,
        &stream_cfg,
        &video_cap_second,
        &audio_cap_second,
        &broadcaster.video_store,
        None,
    )?;

    wait_for_event(&mut viewer.events, Duration::from_secs(3), |ev| match ev {
        SfuEvent::PeerBroadcastUpdated {
            peer_id,
            metadata: Some(_),
        } if peer_id == broadcaster_id => Some(()),
        _ => None,
    })
    .await?;

    viewer.receiver.begin_peer(broadcaster_id);
    viewer.client.set_subscription(broadcaster_id, true, true);
    viewer.client.request_keyframe(broadcaster_id);

    let second_deadline = Instant::now() + Duration::from_secs(4);
    let mut second_audio_pkts = 0u64;
    while Instant::now() < second_deadline {
        second_audio_pkts = viewer
            .audio_mixer
            .peer_audio_stats(broadcaster_id)
            .map_or(0, |s| s.3);
        if second_audio_pkts >= 10 {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    assert!(
        second_audio_pkts >= 10,
        "viewer expected >= 10 decoded Opus packets immediately after restart, got {second_audio_pkts}"
    );

    second_broadcast.stop(&broadcaster.client);
    broadcaster.receiver.stop_all();
    viewer.receiver.stop_all();
    broadcaster.client.disconnect();
    viewer.client.disconnect();
    broadcaster.cancel.cancel();
    viewer.cancel.cancel();
    server_task.abort();

    Ok(())
}

#[tokio::test]
async fn voice_chat_delivers_audio_between_room_peers_and_respects_local_mute_and_deafen()
-> anyhow::Result<()> {
    let (bound_addr, fingerprint, _state, server_task) = spawn_sfu_server(SfuServerConfig {
        bind_addr: "127.0.0.1:0".parse()?,
        auth_token: None,
        tls: TlsSource::SelfSigned {
            cert_dir: None,
            extra_sans: vec![],
        },
    })
    .await?;
    let addr_str = bound_addr.to_string();

    let mut alice = connect_peer(&addr_str, "Alice", None, &fingerprint).await?;
    let mut bob = connect_peer(&addr_str, "Bob", None, &fingerprint).await?;
    let mut carol = connect_peer(&addr_str, "Carol", None, &fingerprint).await?;

    alice.client.create_room(None);
    let (room_id, alice_id) = wait_for_event(&mut alice.events, Duration::from_secs(3), |ev| {
        if let SfuEvent::RoomJoined {
            room_id,
            local_peer_id,
            ..
        } = ev
        {
            Some((room_id, local_peer_id))
        } else {
            None
        }
    })
    .await?;

    bob.client.join_room(room_id.clone(), None);
    wait_for_event(&mut bob.events, Duration::from_secs(3), |ev| {
        matches!(ev, SfuEvent::RoomJoined { .. }).then_some(())
    })
    .await?;

    carol.client.join_room(room_id, None);
    let carol_id = wait_for_event(&mut carol.events, Duration::from_secs(3), |ev| {
        if let SfuEvent::RoomJoined { local_peer_id, .. } = ev {
            Some(local_peer_id)
        } else {
            None
        }
    })
    .await?;

    // Synthesize 20 ms 48 kHz mono voice tone packets from Alice using OpusVoiceEncoder.
    let mut voice_enc = OpusVoiceEncoder::new()?;
    let mut mono = [0.0f32; VOICE_FRAME_SAMPLES_20MS];
    for (i, sample) in mono.iter_mut().enumerate() {
        let t = (i as f32) / (VOICE_SAMPLE_RATE as f32);
        *sample = (2.0 * std::f32::consts::PI * 350.0 * t).sin() * 0.45;
    }

    // 1. Alice speaks without any screen broadcast -> both Bob and Carol must decode voice
    //    and mark Alice as speaking.
    for seq in 1..=6u32 {
        let opus = voice_enc.encode_frame(&mono)?;
        let hdr = AudioPacketHeader {
            sender_id: alice_id,
            audio_seq: seq,
            timestamp_ms: seq * 20,
            flags: AUDIO_FLAG_OPUS | AUDIO_FLAG_VOICE | AUDIO_FLAG_MONO,
        };
        alice.client.send_audio_packet(&hdr, &opus)?;
        sleep(Duration::from_millis(10)).await;
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let bob_pkts = bob
            .audio_mixer
            .peer_track_audio_stats(alice_id, AudioTrackKind::Voice)
            .map_or(0, |s| s.3);
        let carol_pkts = carol
            .audio_mixer
            .peer_track_audio_stats(alice_id, AudioTrackKind::Voice)
            .map_or(0, |s| s.3);
        if bob_pkts >= 4 && carol_pkts >= 4 {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    assert!(
        bob.audio_mixer
            .peer_track_audio_stats(alice_id, AudioTrackKind::Voice)
            .is_some_and(|s| s.3 >= 4),
        "Bob must decode Alice's room voice packets without any video subscription"
    );
    assert!(
        bob.audio_mixer.speaking_peers().contains(&alice_id),
        "Bob's mixer must flag Alice as actively speaking"
    );
    assert!(
        carol
            .audio_mixer
            .peer_track_audio_stats(alice_id, AudioTrackKind::Voice)
            .is_some_and(|s| s.3 >= 4),
        "Carol must decode Alice's room voice packets without any video subscription"
    );

    // 2. Stopping a screen subscription via stop_peer must NOT wipe out Alice's voice track.
    bob.receiver.stop_peer(alice_id);
    assert!(
        bob.audio_mixer
            .peer_track_audio_stats(alice_id, AudioTrackKind::Voice)
            .is_some(),
        "stop_peer must preserve active room voice track"
    );

    // 3. Bob locally mutes Alice on SFU; Carol deafens herself (propagated to Alice/Bob).
    bob.client.set_voice_peer_muted(alice_id, true);
    carol.client.set_voice_state(false, true);

    let carol_state = wait_for_event(&mut alice.events, Duration::from_secs(3), |ev| match ev {
        SfuEvent::PeerVoiceStateUpdated { peer_id, voice } if peer_id == carol_id => Some(voice),
        _ => None,
    })
    .await?;
    assert_eq!(
        carol_state,
        VoicePeerState {
            muted: true,
            deafened: true,
        },
        "deafened Carol must advertise muted=true, deafened=true to room peers"
    );

    // Ensure Bob's mute control is processed before sending the next batch.
    sleep(Duration::from_millis(80)).await;
    let bob_before = bob
        .audio_mixer
        .peer_track_audio_stats(alice_id, AudioTrackKind::Voice)
        .map_or(0, |s| s.3);
    let carol_before = carol
        .audio_mixer
        .peer_track_audio_stats(alice_id, AudioTrackKind::Voice)
        .map_or(0, |s| s.3);

    for seq in 7..=12u32 {
        let opus = voice_enc.encode_frame(&mono)?;
        let hdr = AudioPacketHeader {
            sender_id: alice_id,
            audio_seq: seq,
            timestamp_ms: seq * 20,
            flags: AUDIO_FLAG_OPUS | AUDIO_FLAG_VOICE | AUDIO_FLAG_MONO,
        };
        alice.client.send_audio_packet(&hdr, &opus)?;
        sleep(Duration::from_millis(10)).await;
    }
    sleep(Duration::from_millis(120)).await;

    let bob_after = bob
        .audio_mixer
        .peer_track_audio_stats(alice_id, AudioTrackKind::Voice)
        .map_or(0, |s| s.3);
    let carol_after = carol
        .audio_mixer
        .peer_track_audio_stats(alice_id, AudioTrackKind::Voice)
        .map_or(0, |s| s.3);
    assert_eq!(
        bob_after, bob_before,
        "SFU must stop forwarding Alice's voice to Bob after SetVoicePeerMuted(true)"
    );
    assert_eq!(
        carol_after, carol_before,
        "SFU must stop forwarding Alice's voice to deafened Carol"
    );

    alice.receiver.stop_all();
    bob.receiver.stop_all();
    carol.receiver.stop_all();
    alice.client.disconnect();
    bob.client.disconnect();
    carol.client.disconnect();
    alice.cancel.cancel();
    bob.cancel.cancel();
    carol.cancel.cancel();
    server_task.abort();

    Ok(())
}
