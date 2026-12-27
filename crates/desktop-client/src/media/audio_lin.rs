#![cfg(target_os = "linux")]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use pipewire as pw;
use pw::{properties::properties, spa};
use shared_protocol::AudioCaptureMode;
use spa::pod::{Pod, Value, ValueArray, deserialize::PodDeserializer};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::media::audio_out::PeerAudioMixer;
use crate::media::traits::{
    AudioCapturer, AudioDeviceInfo, MediaError, RawAudioFrame, format_human_audio_devices,
};

/// Collects `root_pid` and all recursive child process IDs from `/proc`.
#[must_use]
pub fn collect_process_tree_pids(root_pid: u32) -> HashSet<u32> {
    let mut pids = HashSet::new();
    if root_pid == 0 {
        return pids;
    }

    let mut stack = vec![root_pid];
    while let Some(pid) = stack.pop() {
        if !pids.insert(pid) {
            continue;
        }
        let task_dir = format!("/proc/{pid}/task");
        if let Ok(tasks) = std::fs::read_dir(task_dir) {
            for task in tasks.flatten() {
                let children_path = task.path().join("children");
                if let Ok(content) = std::fs::read_to_string(children_path) {
                    for token in content.split_whitespace() {
                        if let Ok(child_pid) = token.parse::<u32>()
                            && !pids.contains(&child_pid)
                        {
                            stack.push(child_pid);
                        }
                    }
                }
            }
        }
    }

    pids
}

struct CaptureCallbackState {
    sample_accum: Vec<f32>,
    tx: mpsc::Sender<RawAudioFrame>,
    channels: usize,
}

/// Linux `PipeWire` audio capturer supporting both Process-Isolated (`application.process.id`)
/// and System Global loopback capture.
#[derive(Debug, Clone, Default)]
pub struct PipeWireAudioCapturer;

impl PipeWireAudioCapturer {
    /// Creates a new [`PipeWireAudioCapturer`].
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl AudioCapturer for PipeWireAudioCapturer {
    fn start_capture(
        &self,
        mode: AudioCaptureMode,
        tx: mpsc::Sender<RawAudioFrame>,
        cancel: CancellationToken,
    ) -> Result<(), MediaError> {
        self.start_capture_with_warnings(mode, tx, None, cancel)
    }

    fn start_capture_with_warnings(
        &self,
        mode: AudioCaptureMode,
        tx: mpsc::Sender<RawAudioFrame>,
        warning_tx: Option<mpsc::UnboundedSender<String>>,
        cancel: CancellationToken,
    ) -> Result<(), MediaError> {
        if matches!(mode, AudioCaptureMode::None) {
            return Ok(());
        }

        std::thread::Builder::new()
            .name("pipewire-audio-capture".to_string())
            .spawn(move || {
                if let Err(err) = run_pipewire_capture_loop(mode, tx, warning_tx.as_ref(), &cancel)
                {
                    warn!("PipeWire audio capture loop exited: {err}");
                }
            })
            .map_err(|e| {
                MediaError::AudioCapture(format!("Failed to spawn PipeWire thread: {e}"))
            })?;

        Ok(())
    }
}

fn run_pipewire_capture_loop(
    mode: AudioCaptureMode,
    tx: mpsc::Sender<RawAudioFrame>,
    warning_tx: Option<&mpsc::UnboundedSender<String>>,
    cancel: &CancellationToken,
) -> Result<(), MediaError> {
    pw::init();

    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire MainLoop init failed: {e}")))?;
    let context = pw::context::ContextBox::new(mainloop.loop_(), None)
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire Context init failed: {e}")))?;
    let core = context
        .connect(None)
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire daemon connect failed: {e}")))?;
    let registry = core
        .get_registry()
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire get_registry failed: {e}")))?;

    let target_pids: HashSet<u32> = match mode {
        AudioCaptureMode::ApplicationOnly { pid } => collect_process_tree_pids(pid),
        _ => HashSet::new(),
    };

    let matched_target: Rc<RefCell<Option<(u32, String)>>> = Rc::new(RefCell::new(None));
    let matched_clone = Rc::clone(&matched_target);

    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != pw::types::ObjectType::Node || target_pids.is_empty() {
                return;
            }
            if let Some(props) = global.props
                && let Some(pid_str) = props.get(*pw::keys::APP_PROCESS_ID)
                && let Ok(node_pid) = pid_str.trim().parse::<u32>()
                && target_pids.contains(&node_pid)
            {
                let target_obj = props
                    .get("object.serial")
                    .map_or_else(|| global.id.to_string(), str::to_string);
                info!(
                    node_id = global.id,
                    target_object = %target_obj,
                    node_pid,
                    "Matched PipeWire audio node for target process tree"
                );
                *matched_clone.borrow_mut() = Some((global.id, target_obj));
            }
        })
        .register();

    // Perform an initial roundtrip so the registry listener inspects all existing nodes first.
    let sync_seq = core
        .sync(0)
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire core.sync failed: {e}")))?;
    let mainloop_sync = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == sync_seq {
                mainloop_sync.quit();
            }
        })
        .register();

    mainloop.run();

    if cancel.is_cancelled() {
        return Ok(());
    }

    let resolved_target = matched_target.borrow().clone();
    let props = match (mode, resolved_target) {
        (AudioCaptureMode::ApplicationOnly { pid }, Some((node_id, target_obj))) => {
            debug!(pid, node_id, target_obj = %target_obj, "Connecting PipeWire capture stream to application node");
            properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Communication",
                "target.object" => target_obj.as_str(),
                *pw::keys::STREAM_CAPTURE_SINK => "true",
            }
        }
        (AudioCaptureMode::ApplicationOnly { pid }, None) => {
            warn!(
                pid,
                "PipeWire audio node not found for PID; falling back to system global audio"
            );
            if let Some(wtx) = warning_tx {
                let _ = wtx.send(rust_i18n::t!("warnings.audio_fallback_system").into_owned());
            }
            properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Communication",
                *pw::keys::STREAM_CAPTURE_SINK => "true",
            }
        }
        _ => {
            debug!("Connecting PipeWire capture stream to default sink monitor");
            properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Communication",
                *pw::keys::STREAM_CAPTURE_SINK => "true",
            }
        }
    };

    let stream = pw::stream::StreamBox::new(&core, "screen-share-audio", props)
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire Stream::new failed: {e}")))?;

    let state = CaptureCallbackState {
        sample_accum: Vec::with_capacity(RawAudioFrame::TOTAL_SAMPLES_20MS * 2),
        tx,
        channels: RawAudioFrame::CHANNELS as usize,
    };

    let mainloop_proc = mainloop.clone();
    let cancel_proc = cancel.clone();

    let _stream_listener = stream
        .add_local_listener_with_user_data(state)
        .process(move |stream, user_data| {
            if cancel_proc.is_cancelled() {
                mainloop_proc.quit();
                return;
            }
            if let Some(mut buffer) = stream.dequeue_buffer() {
                let datas = buffer.datas_mut();
                if datas.is_empty() {
                    return;
                }
                let data = &mut datas[0];
                let chunk_size = data.chunk().size() as usize;
                let chunk_offset = data.chunk().offset() as usize;

                if let Some(raw_bytes) = data.data() {
                    let end = (chunk_offset + chunk_size).min(raw_bytes.len());
                    if chunk_offset < end {
                        let valid_slice = &raw_bytes[chunk_offset..end];
                        for &sample_bytes in valid_slice.as_chunks::<4>().0 {
                            let sample = f32::from_le_bytes(sample_bytes);
                            user_data.sample_accum.push(sample);
                        }
                    }

                    while user_data.sample_accum.len() >= RawAudioFrame::TOTAL_SAMPLES_20MS {
                        let chunk: Vec<f32> = user_data
                            .sample_accum
                            .drain(..RawAudioFrame::TOTAL_SAMPLES_20MS)
                            .collect();
                        let frame = RawAudioFrame {
                            sample_rate: RawAudioFrame::SAMPLE_RATE,
                            channels: user_data.channels as u16,
                            samples: chunk,
                        };
                        if user_data.tx.try_send(frame).is_err() {
                            break;
                        }
                    }
                }
            }
        })
        .register()
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire stream listener failed: {e}")))?;

    let mut audio_info = spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
    audio_info.set_rate(RawAudioFrame::SAMPLE_RATE);
    audio_info.set_channels(u32::from(RawAudioFrame::CHANNELS));

    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: pw::spa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };

    let pod_bytes: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map_err(|e| MediaError::AudioCapture(format!("SPA Pod serialize failed: {e:?}")))?
    .0
    .into_inner();

    let pod = Pod::from_bytes(&pod_bytes)
        .ok_or_else(|| MediaError::AudioCapture("Invalid SPA Pod bytes".to_string()))?;
    let mut params = [pod];

    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire stream.connect failed: {e}")))?;

    let mainloop_timer = mainloop.clone();
    let cancel_timer = cancel.clone();
    let timer = mainloop.loop_().add_timer(move |_| {
        if cancel_timer.is_cancelled() {
            mainloop_timer.quit();
        }
    });
    let _ = timer
        .update_timer(
            Some(Duration::from_millis(50)),
            Some(Duration::from_millis(50)),
        )
        .into_result();

    mainloop.run();
    let _ = stream.disconnect();
    Ok(())
}

const SPA_PARAM_ROUTE_DIRECTION: u32 = 2;
const SPA_PARAM_ROUTE_DEVICE: u32 = 3;
const SPA_PARAM_ROUTE_AVAILABLE: u32 = 7;
const SPA_PARAM_ROUTE_DEVICES: u32 = 11;
const SPA_DIRECTION_INPUT: u32 = 0;
const SPA_DIRECTION_OUTPUT: u32 = 1;
const SPA_PARAM_AVAILABILITY_NO: u32 = 1;

struct DiscoveredPipeWireNode {
    node_name: String,
    nick: Option<String>,
    description: Option<String>,
    device_id: Option<u32>,
    card_profile_device: Option<i32>,
}

type RawPipeWireNodeList = Rc<RefCell<Vec<DiscoveredPipeWireNode>>>;
type BoundPipeWireDevices = Rc<RefCell<Vec<(pw::device::DeviceListener, pw::device::Device)>>>;
type BoundPipeWireNodes = Rc<RefCell<Vec<(pw::node::NodeListener, pw::node::Node)>>>;
/// Maps `(device_id, card_profile_device)` to `(total_routes, available_or_unknown_routes)`.
type RouteAvailabilityMap = HashMap<(u32, i32), (usize, usize)>;

fn record_enum_route_availability(
    pod: &Pod,
    device_id: u32,
    expected_direction: u32,
    availability: &mut RouteAvailabilityMap,
) {
    let Ok((_, Value::Object(obj))) = PodDeserializer::deserialize_any_from(pod.as_bytes()) else {
        return;
    };

    let mut direction: Option<u32> = None;
    let mut available: Option<u32> = None;
    let mut devices: Vec<i32> = Vec::new();

    for prop in obj.properties {
        match (prop.key, prop.value) {
            (SPA_PARAM_ROUTE_DIRECTION, Value::Id(id)) => direction = Some(id.0),
            (SPA_PARAM_ROUTE_AVAILABLE, Value::Id(id)) => available = Some(id.0),
            (SPA_PARAM_ROUTE_DEVICE, Value::Int(dev)) => devices.push(dev),
            (SPA_PARAM_ROUTE_DEVICES, Value::ValueArray(ValueArray::Int(devs))) => {
                devices.extend(devs);
            }
            _ => {}
        }
    }

    if direction != Some(expected_direction) || devices.is_empty() {
        return;
    }

    devices.sort_unstable();
    devices.dedup();
    let is_usable = available != Some(SPA_PARAM_AVAILABILITY_NO);
    for dev_idx in devices {
        let entry = availability.entry((device_id, dev_idx)).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(1);
        if is_usable {
            entry.1 = entry.1.saturating_add(1);
        }
    }
}

fn is_pipewire_port_unavailable(
    availability: &RouteAvailabilityMap,
    device_id: Option<u32>,
    card_profile_device: Option<i32>,
) -> bool {
    let (Some(dev_id), Some(cpd)) = (device_id, card_profile_device) else {
        return false;
    };
    availability
        .get(&(dev_id, cpd))
        .is_some_and(|&(total, usable)| total > 0 && usable == 0)
}

/// Enumerates connected human-readable `PipeWire` audio sinks (`is_input = false`) or microphone
/// sources (`is_input = true`) directly from the `PipeWire` registry, hiding unplugged ports whose
/// `EnumRoute` availability is explicitly `no` (such as unused HDMI/DisplayPort audio pipes).
///
/// # Errors
/// Returns [`MediaError::AudioCapture`] / [`MediaError::AudioPlayback`] if the `PipeWire` daemon
/// cannot be contacted.
pub fn list_pipewire_audio_devices(is_input: bool) -> Result<Vec<AudioDeviceInfo>, MediaError> {
    pw::init();

    let make_err = |msg: String| {
        if is_input {
            MediaError::AudioCapture(msg)
        } else {
            MediaError::AudioPlayback(msg)
        }
    };

    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| make_err(format!("PipeWire MainLoop init failed: {e}")))?;
    let context = pw::context::ContextRc::new(&mainloop, None)
        .map_err(|e| make_err(format!("PipeWire Context init failed: {e}")))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| make_err(format!("PipeWire daemon connect failed: {e}")))?;
    let registry = core
        .get_registry_rc()
        .map_err(|e| make_err(format!("PipeWire get_registry failed: {e}")))?;

    let collected: RawPipeWireNodeList = Rc::new(RefCell::new(Vec::new()));
    let collected_cb = Rc::clone(&collected);
    let availability: Rc<RefCell<RouteAvailabilityMap>> = Rc::new(RefCell::new(HashMap::new()));
    let availability_cb = Rc::clone(&availability);
    let bound_devices: BoundPipeWireDevices = Rc::new(RefCell::new(Vec::new()));
    let bound_devices_cb = Rc::clone(&bound_devices);
    let bound_nodes: BoundPipeWireNodes = Rc::new(RefCell::new(Vec::new()));
    let bound_nodes_cb = Rc::clone(&bound_nodes);
    let registry_cb = registry.clone();
    let expected_dir = if is_input {
        SPA_DIRECTION_INPUT
    } else {
        SPA_DIRECTION_OUTPUT
    };

    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            let Some(props) = global.props else {
                return;
            };
            let Some(media_class) = props.get("media.class") else {
                return;
            };

            if global.type_ == pw::types::ObjectType::Device && media_class == "Audio/Device" {
                if let Ok(device) = registry_cb.bind::<pw::device::Device, _>(global) {
                    let avail_inner = Rc::clone(&availability_cb);
                    let dev_id = global.id;
                    let listener = device
                        .add_listener_local()
                        .param(move |_seq, id, _index, _next, pod| {
                            if id == spa::param::ParamType::EnumRoute
                                && let Some(pod) = pod
                            {
                                record_enum_route_availability(
                                    pod,
                                    dev_id,
                                    expected_dir,
                                    &mut avail_inner.borrow_mut(),
                                );
                            }
                        })
                        .register();
                    device.enum_params(0, Some(spa::param::ParamType::EnumRoute), 0, u32::MAX);
                    bound_devices_cb.borrow_mut().push((listener, device));
                }
                return;
            }

            if global.type_ != pw::types::ObjectType::Node {
                return;
            }
            let Some(node_name) = props.get("node.name") else {
                return;
            };
            let matches_class = if is_input {
                (media_class == "Audio/Source" || media_class == "Audio/Source/Virtual")
                    && !node_name.ends_with(".monitor")
            } else {
                media_class == "Audio/Sink"
            };
            if !matches_class {
                return;
            }

            let nick = props.get("node.nick").map(str::to_string);
            let desc = props.get("node.description").map(str::to_string);
            let device_id = props.get("device.id").and_then(|s| s.parse::<u32>().ok());
            let card_profile_device = props
                .get("card.profile.device")
                .and_then(|s| s.parse::<i32>().ok());
            let node_idx = {
                let mut list = collected_cb.borrow_mut();
                let idx = list.len();
                list.push(DiscoveredPipeWireNode {
                    node_name: node_name.to_string(),
                    nick,
                    description: desc,
                    device_id,
                    card_profile_device,
                });
                idx
            };

            // `card.profile.device` is usually exposed on `NodeInfo::props` rather than the
            // lightweight registry global props, so bind matching device-backed nodes to read it.
            if device_id.is_some()
                && card_profile_device.is_none()
                && let Ok(node) = registry_cb.bind::<pw::node::Node, _>(global)
            {
                let collected_inner = Rc::clone(&collected_cb);
                let listener = node
                    .add_listener_local()
                    .info(move |info| {
                        if let Some(cpd) = info
                            .props()
                            .and_then(|p| p.get("card.profile.device"))
                            .and_then(|s| s.parse::<i32>().ok())
                            && let Some(entry) = collected_inner.borrow_mut().get_mut(node_idx)
                        {
                            entry.card_profile_device = Some(cpd);
                        }
                    })
                    .register();
                bound_nodes_cb.borrow_mut().push((listener, node));
            }
        })
        .register();

    let target_sync = Rc::new(Cell::new(None::<spa::utils::result::AsyncSeq>));
    let target_sync_cb = Rc::clone(&target_sync);
    let mainloop_done = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && target_sync_cb.get() == Some(seq) {
                mainloop_done.quit();
            }
        })
        .register();

    let mainloop_timeout = mainloop.clone();
    let timeout_timer = mainloop.loop_().add_timer(move |_| {
        mainloop_timeout.quit();
    });
    let _ = timeout_timer
        .update_timer(Some(Duration::from_secs(2)), None)
        .into_result();

    // Roundtrip 1: discover all Audio/Node and Audio/Device globals (and queue EnumRoute queries).
    let sync1 = core
        .sync(0)
        .map_err(|e| make_err(format!("PipeWire core.sync failed: {e}")))?;
    target_sync.set(Some(sync1));
    mainloop.run();

    // Roundtrip 2: flush EnumRoute availability replies from bound Audio/Device objects
    // and full NodeInfo properties (`card.profile.device`) from bound Audio/Node objects.
    if (!bound_devices.borrow().is_empty() || !bound_nodes.borrow().is_empty())
        && let Ok(sync2) = core.sync(0)
    {
        target_sync.set(Some(sync2));
        mainloop.run();
    }

    let avail = availability.borrow();
    let filtered_raw: Vec<(String, Option<String>, Option<String>)> = collected
        .borrow()
        .iter()
        .filter(|node| {
            !is_pipewire_port_unavailable(&avail, node.device_id, node.card_profile_device)
        })
        .map(|node| {
            (
                node.node_name.clone(),
                node.nick.clone(),
                node.description.clone(),
            )
        })
        .collect();
    let result = format_human_audio_devices(&filtered_raw);
    debug!(
        is_input,
        count = result.len(),
        devices = ?result.iter().map(|d| d.label.as_str()).collect::<Vec<_>>(),
        "Enumerated connected PipeWire audio devices"
    );
    Ok(result)
}

fn pipewire_node_exists(
    core: &pw::core::Core,
    mainloop: &pw::main_loop::MainLoopRc,
    target_node: &str,
    is_input: bool,
) -> bool {
    let Ok(registry) = core.get_registry() else {
        return false;
    };
    let found = Rc::new(RefCell::new(false));
    let found_cb = Rc::clone(&found);
    let target = target_node.to_string();

    let _reg_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != pw::types::ObjectType::Node {
                return;
            }
            let Some(props) = global.props else {
                return;
            };
            let Some(media_class) = props.get("media.class") else {
                return;
            };
            let Some(node_name) = props.get("node.name") else {
                return;
            };
            let matches_class = if is_input {
                media_class == "Audio/Source" || media_class == "Audio/Source/Virtual"
            } else {
                media_class == "Audio/Sink"
            };
            if matches_class && node_name == target {
                *found_cb.borrow_mut() = true;
            }
        })
        .register();

    let Ok(sync_seq) = core.sync(0) else {
        return false;
    };
    let ml_done = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == sync_seq {
                ml_done.quit();
            }
        })
        .register();

    let ml_timeout = mainloop.clone();
    let timer = mainloop.loop_().add_timer(move |_| {
        ml_timeout.quit();
    });
    let _ = timer
        .update_timer(Some(Duration::from_secs(1)), None)
        .into_result();

    mainloop.run();
    *found.borrow()
}

struct PipeWirePlaybackState {
    mixer: PeerAudioMixer,
    scratch: Vec<f32>,
}

/// Runs a native 48 kHz stereo `F32LE` `PipeWire` playback stream pulling mixed audio from
/// `mixer`, targeting `target_node` (`Audio/Sink` `node.name`) when present or OS default
/// otherwise. Exits cleanly on cancellation, device hot-swap, stream error, or idle timeout.
///
/// # Errors
/// Returns [`MediaError::AudioPlayback`] if the `PipeWire` daemon or stream cannot be opened.
pub fn run_pipewire_playback_stream(
    target_node: Option<&str>,
    mixer: &PeerAudioMixer,
    device_generation: &Arc<AtomicU64>,
    active_gen: u64,
    cancel: &CancellationToken,
) -> Result<(), MediaError> {
    pw::init();

    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| MediaError::AudioPlayback(format!("PipeWire MainLoop init failed: {e}")))?;
    let context = pw::context::ContextBox::new(mainloop.loop_(), None)
        .map_err(|e| MediaError::AudioPlayback(format!("PipeWire Context init failed: {e}")))?;
    let core = context
        .connect(None)
        .map_err(|e| MediaError::AudioPlayback(format!("PipeWire daemon connect failed: {e}")))?;

    let effective_target = target_node.filter(|name| {
        let present = pipewire_node_exists(&core, &mainloop, name, false);
        if !present {
            info!(
                device = name,
                "Preferred PipeWire output sink is unavailable; falling back to system default"
            );
        }
        present
    });

    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::NODE_LATENCY => "960/48000",
    };
    if let Some(target) = effective_target {
        props.insert("target.object", target);
    }

    let stream = pw::stream::StreamBox::new(&core, "Screen Share", props).map_err(|e| {
        MediaError::AudioPlayback(format!("PipeWire playback Stream::new failed: {e}"))
    })?;

    let state = PipeWirePlaybackState {
        mixer: mixer.clone(),
        scratch: Vec::with_capacity(RawAudioFrame::TOTAL_SAMPLES_20MS * 2),
    };

    let ml_state = mainloop.clone();
    let _stream_listener = stream
        .add_local_listener_with_user_data(state)
        .state_changed(move |_, _, _, new_state| {
            if let pw::stream::StreamState::Error(msg) = new_state {
                warn!("PipeWire playback stream error: {msg}");
                ml_state.quit();
            }
        })
        .process(move |stream, user_data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested = buffer.requested() as usize;
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let stride = std::mem::size_of::<f32>() * (RawAudioFrame::CHANNELS as usize);
            let data = &mut datas[0];
            let n_frames = if let Some(slice) = data.data() {
                let max_frames = slice.len() / stride;
                let frames = if requested > 0 {
                    requested.min(max_frames)
                } else {
                    max_frames.min(RawAudioFrame::SAMPLES_PER_CHANNEL_20MS)
                };
                if frames > 0 {
                    let sample_count = frames * (RawAudioFrame::CHANNELS as usize);
                    user_data.scratch.resize(sample_count, 0.0);
                    user_data
                        .mixer
                        .mix_stereo_into(&mut user_data.scratch[..sample_count]);
                    for (dst_bytes, &sample) in slice[..frames * stride]
                        .as_chunks_mut::<4>()
                        .0
                        .iter_mut()
                        .zip(user_data.scratch[..sample_count].iter())
                    {
                        *dst_bytes = sample.to_le_bytes();
                    }
                }
                frames
            } else {
                0
            };

            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as i32;
            *chunk.size_mut() = (n_frames * stride) as u32;
        })
        .register()
        .map_err(|e| {
            MediaError::AudioPlayback(format!("PipeWire playback listener failed: {e}"))
        })?;

    let mut audio_info = spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
    audio_info.set_rate(RawAudioFrame::SAMPLE_RATE);
    audio_info.set_channels(u32::from(RawAudioFrame::CHANNELS));

    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: pw::spa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let pod_bytes: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map_err(|e| MediaError::AudioPlayback(format!("SPA Pod serialize failed: {e:?}")))?
    .0
    .into_inner();
    let pod = Pod::from_bytes(&pod_bytes)
        .ok_or_else(|| MediaError::AudioPlayback("Invalid SPA Pod bytes".to_string()))?;
    let mut params = [pod];

    stream
        .connect(
            spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
        .map_err(|e| {
            MediaError::AudioPlayback(format!("PipeWire playback stream.connect failed: {e}"))
        })?;

    info!(
        target = effective_target.unwrap_or("<system default>"),
        "Opened native PipeWire audio playback stream"
    );

    let ml_timer = mainloop.clone();
    let cancel_timer = cancel.clone();
    let mixer_timer = mixer.clone();
    let gen_timer = Arc::clone(device_generation);
    let idle_since = RefCell::new(None::<Instant>);
    let timer = mainloop.loop_().add_timer(move |_| {
        if cancel_timer.is_cancelled() || gen_timer.load(Ordering::Acquire) != active_gen {
            ml_timer.quit();
            return;
        }
        if mixer_timer.has_any_tracks() {
            *idle_since.borrow_mut() = None;
        } else {
            let mut slot = idle_since.borrow_mut();
            let start = *slot.get_or_insert_with(Instant::now);
            if start.elapsed() >= Duration::from_secs(2) {
                debug!("PipeWire playback idle with no active tracks; releasing stream");
                ml_timer.quit();
            }
        }
    });
    let _ = timer
        .update_timer(
            Some(Duration::from_millis(50)),
            Some(Duration::from_millis(50)),
        )
        .into_result();

    mainloop.run();
    let _ = stream.disconnect();
    Ok(())
}

/// Runs a native 48 kHz mono `F32LE` `PipeWire` microphone capture stream targeting `target_node`
/// (`Audio/Source` `node.name`) when present or OS default otherwise. Exits cleanly on
/// cancellation, device hot-swap, or stream error.
///
/// # Errors
/// Returns [`MediaError::AudioCapture`] if the `PipeWire` daemon or microphone stream cannot be
/// opened.
pub fn run_pipewire_mic_stream<F>(
    target_node: Option<&str>,
    mut on_samples: F,
    device_generation: &Arc<AtomicU64>,
    active_gen: u64,
    cancel: &CancellationToken,
) -> Result<(), MediaError>
where
    F: FnMut(Vec<f32>) + 'static,
{
    pw::init();

    let mainloop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire MainLoop init failed: {e}")))?;
    let context = pw::context::ContextBox::new(mainloop.loop_(), None)
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire Context init failed: {e}")))?;
    let core = context
        .connect(None)
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire daemon connect failed: {e}")))?;

    let effective_target = target_node.filter(|name| {
        let present = pipewire_node_exists(&core, &mainloop, name, true);
        if !present {
            info!(
                device = name,
                "Preferred PipeWire microphone is unavailable; falling back to system default"
            );
        }
        present
    });

    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::NODE_LATENCY => "960/48000",
    };
    if let Some(target) = effective_target {
        props.insert("target.object", target);
    }

    let stream = pw::stream::StreamBox::new(&core, "Screen Share Mic", props)
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire mic Stream::new failed: {e}")))?;

    let ml_state = mainloop.clone();
    let _stream_listener = stream
        .add_local_listener()
        .state_changed(move |_, (), _, new_state| {
            if let pw::stream::StreamState::Error(msg) = new_state {
                warn!("PipeWire microphone stream error: {msg}");
                ml_state.quit();
            }
        })
        .process(move |stream, ()| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let data = &mut datas[0];
            let chunk_size = data.chunk().size() as usize;
            let chunk_offset = data.chunk().offset() as usize;
            if let Some(raw_bytes) = data.data() {
                let end = (chunk_offset + chunk_size).min(raw_bytes.len());
                if chunk_offset < end {
                    let valid_slice = &raw_bytes[chunk_offset..end];
                    let samples: Vec<f32> = valid_slice
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|&b| f32::from_le_bytes(b))
                        .collect();
                    if !samples.is_empty() {
                        on_samples(samples);
                    }
                }
            }
        })
        .register()
        .map_err(|e| MediaError::AudioCapture(format!("PipeWire mic listener failed: {e}")))?;

    let mut audio_info = spa::param::audio::AudioInfoRaw::new();
    audio_info.set_format(spa::param::audio::AudioFormat::F32LE);
    audio_info.set_rate(RawAudioFrame::SAMPLE_RATE);
    audio_info.set_channels(1);

    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: pw::spa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };
    let pod_bytes: Vec<u8> = pw::spa::pod::serialize::PodSerializer::serialize(
        Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(obj),
    )
    .map_err(|e| MediaError::AudioCapture(format!("SPA Pod serialize failed: {e:?}")))?
    .0
    .into_inner();
    let pod = Pod::from_bytes(&pod_bytes)
        .ok_or_else(|| MediaError::AudioCapture("Invalid SPA Pod bytes".to_string()))?;
    let mut params = [pod];

    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
        .map_err(|e| {
            MediaError::AudioCapture(format!("PipeWire mic stream.connect failed: {e}"))
        })?;

    info!(
        target = effective_target.unwrap_or("<system default>"),
        "Opened native PipeWire microphone input stream"
    );

    let ml_timer = mainloop.clone();
    let cancel_timer = cancel.clone();
    let gen_timer = Arc::clone(device_generation);
    let timer = mainloop.loop_().add_timer(move |_| {
        if cancel_timer.is_cancelled() || gen_timer.load(Ordering::Acquire) != active_gen {
            ml_timer.quit();
        }
    });
    let _ = timer
        .update_timer(
            Some(Duration::from_millis(50)),
            Some(Duration::from_millis(50)),
        )
        .into_result();

    mainloop.run();
    let _ = stream.disconnect();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_collect_process_tree_pids_current_process() {
        let current_pid = std::process::id();
        let pids = collect_process_tree_pids(current_pid);
        assert!(pids.contains(&current_pid));
    }

    #[test]
    fn hides_unplugged_pipewire_ports_when_all_routes_are_unavailable() {
        let mut avail = RouteAvailabilityMap::new();
        // Unplugged HDMI port (device 48, card.profile.device 2): 1 route, 0 usable.
        avail.insert((48, 2), (1, 0));
        // Speaker/Headphones shared port (device 48, card.profile.device 3): 2 routes, 1 usable.
        avail.insert((48, 3), (2, 1));

        assert!(
            is_pipewire_port_unavailable(&avail, Some(48), Some(2)),
            "port whose routes are all unavailable must be hidden"
        );
        assert!(
            !is_pipewire_port_unavailable(&avail, Some(48), Some(3)),
            "port with at least one available/unknown route must remain visible"
        );
        assert!(
            !is_pipewire_port_unavailable(&avail, None, None),
            "virtual/Bluetooth nodes without device route metadata must remain visible"
        );
    }

    #[test]
    fn parses_spa_enum_route_pod_availability() {
        let make_route_pod = |direction: u32, available: u32, devs: Vec<i32>| -> Vec<u8> {
            let obj = pw::spa::pod::Object {
                type_: pw::spa::utils::SpaTypes::ObjectParamRoute.as_raw(),
                id: pw::spa::param::ParamType::EnumRoute.as_raw(),
                properties: vec![
                    pw::spa::pod::Property {
                        key: SPA_PARAM_ROUTE_DIRECTION,
                        flags: pw::spa::pod::PropertyFlags::empty(),
                        value: Value::Id(pw::spa::utils::Id(direction)),
                    },
                    pw::spa::pod::Property {
                        key: SPA_PARAM_ROUTE_AVAILABLE,
                        flags: pw::spa::pod::PropertyFlags::empty(),
                        value: Value::Id(pw::spa::utils::Id(available)),
                    },
                    pw::spa::pod::Property {
                        key: SPA_PARAM_ROUTE_DEVICES,
                        flags: pw::spa::pod::PropertyFlags::empty(),
                        value: Value::ValueArray(ValueArray::Int(devs)),
                    },
                ],
            };
            pw::spa::pod::serialize::PodSerializer::serialize(
                Cursor::new(Vec::new()),
                &Value::Object(obj),
            )
            .expect("serialize EnumRoute SPA pod")
            .0
            .into_inner()
        };

        let mut avail = RouteAvailabilityMap::new();
        let unplugged_hdmi =
            make_route_pod(SPA_DIRECTION_OUTPUT, SPA_PARAM_AVAILABILITY_NO, vec![2]);
        let speaker_unknown = make_route_pod(SPA_DIRECTION_OUTPUT, 0, vec![3]);
        let input_ignored = make_route_pod(SPA_DIRECTION_INPUT, SPA_PARAM_AVAILABILITY_NO, vec![3]);

        record_enum_route_availability(
            Pod::from_bytes(&unplugged_hdmi).expect("valid pod"),
            48,
            SPA_DIRECTION_OUTPUT,
            &mut avail,
        );
        record_enum_route_availability(
            Pod::from_bytes(&speaker_unknown).expect("valid pod"),
            48,
            SPA_DIRECTION_OUTPUT,
            &mut avail,
        );
        record_enum_route_availability(
            Pod::from_bytes(&input_ignored).expect("valid pod"),
            48,
            SPA_DIRECTION_OUTPUT,
            &mut avail,
        );

        assert!(
            is_pipewire_port_unavailable(&avail, Some(48), Some(2)),
            "output route with available=no must mark port unavailable"
        );
        assert!(
            !is_pipewire_port_unavailable(&avail, Some(48), Some(3)),
            "output route with available=unknown must stay visible regardless of input routes"
        );
    }

    #[test]
    fn lists_human_readable_pipewire_devices_without_alsa_plugins() {
        for (kind, devices) in [
            ("input", crate::media::voice::list_input_devices()),
            ("output", PeerAudioMixer::list_output_devices()),
        ] {
            for dev in &devices {
                let lower = dev.label.to_ascii_lowercase();
                assert!(
                    !lower.starts_with("dsnoop:")
                        && !lower.starts_with("dmix:")
                        && !lower.starts_with("plughw:")
                        && !lower.starts_with("hw:")
                        && !lower.starts_with("sysdefault"),
                    "{kind} device label '{}' must be human-readable, not raw ALSA plugin",
                    dev.label
                );
            }
        }
    }
}
