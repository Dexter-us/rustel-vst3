use crate::live_midi::{LiveMidiBridge, LiveMidiEvent};
use crate::vst_catalog::{VstCatalog, VstSort};
use crate::{
    compiler,
    compiler::{LiveVstiCommand, LiveVstiProcessor, PreparedPlan, RustelMidiSynth},
    params::RustelParams,
};
use crossbeam_queue::ArrayQueue;
use nih_plug::prelude::*;
use parking_lot::Mutex;
use rustel_engine::{
    QUERY_WORKER_STACK_BYTES,
    audio::{
        AudioBackend, CompactKabelControls, Envelope, InsertSlot, OnsetEvent, OrbitInsert,
        ScalarBackend, SynthSource, Waveform, zzfx::ZzfxParams,
    },
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    process::Child,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

static NEXT_PREVIEW_CHAIN: AtomicU64 = AtomicU64::new(u64::MAX);
const PREVIEW_HOST_CALLER: u64 = u64::MAX;

struct VstPreviewInstance {
    _copy: Box<dyn OrbitInsert>,
    chain: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MidiInputEvent {
    NoteOn {
        timing: u32,
        channel: u8,
        note: u8,
        velocity: f32,
    },
    NoteOff {
        timing: u32,
        channel: u8,
        note: u8,
    },
}

impl MidiInputEvent {
    fn timing(self) -> u32 {
        match self {
            Self::NoteOn { timing, .. } | Self::NoteOff { timing, .. } => timing,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct HostTransport {
    pub playing: bool,
    pub tempo: Option<f64>,
    pub position_beats: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct VstPluginEntry {
    pub key: String,
    pub name: String,
    pub bundle: PathBuf,
    pub vendor: String,
    pub categories: String,
    pub instrument: bool,
    pub display_label: String,
    pub midi_source: bool,
    pub order: u64,
    pub scan_ready: bool,
    pub scan_succeeded: bool,
    pub scan_error: Option<String>,
}

#[derive(Default)]
struct VstRepairStats {
    missing: usize,
    duplicates: usize,
}

fn reconcile_vst_entries(entries: Vec<VstPluginEntry>) -> (Vec<VstPluginEntry>, VstRepairStats) {
    let mut unique = Vec::<VstPluginEntry>::with_capacity(entries.len());
    let mut by_key = HashMap::<String, usize>::with_capacity(entries.len());
    let mut stats = VstRepairStats::default();

    for entry in entries {
        if !entry.bundle.exists() {
            stats.missing += 1;
            continue;
        }
        if let Some(index) = by_key.get(&entry.key).copied() {
            stats.duplicates += 1;
            let current = &unique[index];
            let candidate_rank = (
                entry.scan_ready,
                entry.scan_error.is_none(),
                entry.bundle.to_string_lossy().to_ascii_lowercase(),
            );
            let current_rank = (
                current.scan_ready,
                current.scan_error.is_none(),
                current.bundle.to_string_lossy().to_ascii_lowercase(),
            );
            if candidate_rank > current_rank {
                unique[index] = entry;
            }
        } else {
            by_key.insert(entry.key.clone(), unique.len());
            unique.push(entry);
        }
    }
    (unique, stats)
}

#[derive(Clone, Debug)]
pub struct VstParameterChoice {
    pub key: String,
    pub name: String,
    pub group: String,
    pub default_value: f64,
    pub default_shown: String,
}

#[derive(Clone, Debug, Default)]
pub struct VstParameterState {
    pub plugin: String,
    pub loading: bool,
    pub ready: bool,
    pub parameters: Vec<VstParameterChoice>,
    pub error: Option<String>,
}

#[derive(serde::Deserialize)]
struct MidiHostStartupStatus {
    ok: bool,
    message: String,
}

pub struct Shared {
    pub status: Mutex<String>,
    pub vst_plugins: Mutex<Vec<VstPluginEntry>>,
    pub vst_blacklisted_bundles: Mutex<Vec<PathBuf>>,
    pub vst_plugins_message: Mutex<String>,
    pub vst_bundle_rescan_request: Mutex<Option<PathBuf>>,
    pub vst_sort: Mutex<VstSort>,
    pub vst_parameter_request: Mutex<Option<String>>,
    pub vst_parameter_state: Mutex<VstParameterState>,
    pub vst_editors: Mutex<Vec<rustel_vst_host::PluginEditor>>,
    vst_editor_result: Mutex<Option<std::sync::mpsc::Receiver<Result<(), String>>>>,
    vst_preview_requests: Mutex<VecDeque<VstPluginEntry>>,
    vst_preview_pending: Mutex<HashSet<String>>,
    vst_preview_close_requests: Mutex<Vec<String>>,
    vst_preview_editors: Mutex<HashMap<String, rustel_vst_host::PluginEditor>>,
    vst_preview_instances: Mutex<HashMap<String, VstPreviewInstance>>,
    vst_preview_editor_result: Mutex<Option<std::sync::mpsc::Receiver<Result<(), String>>>>,
    pub vst_preview_message: Mutex<String>,
    pub live_midi: Option<LiveMidiBridge>,
    pub live_midi_error: Option<String>,
    live_midi_plugin: Mutex<Option<String>>,
    midi_host_plugin: Mutex<Option<String>>,
    midi_host_started: Mutex<Option<Instant>>,
    // Gate events if the open helper and active Patch refer to different sources.
    live_midi_route_matches: AtomicBool,
    midi_host_child: Mutex<Option<Child>>,
    midi_host_config: Mutex<Option<PathBuf>>,
    midi_host_status: Mutex<Option<PathBuf>>,
    pub peak: AtomicF32,
    pub bpm: AtomicU64,
    pub beat: AtomicU64,
    pub refused: AtomicU64,
    pub requested: AtomicU64,
    pub sample_rate: AtomicU32,
    pub scan_vst_plugins: AtomicBool,
    pub repair_vst_plugins: AtomicBool,
    shutdown: AtomicBool,
    ready: ArrayQueue<Box<PreparedPlan>>,
    retired: ArrayQueue<Box<PreparedPlan>>,
}

impl Shared {
    fn new() -> Self {
        let (live_midi, live_midi_error) = match LiveMidiBridge::new() {
            Ok(bridge) => (Some(bridge), None),
            Err(error) => (None, Some(error)),
        };
        let blacklisted_bundles = VstCatalog::load()
            .map(|catalog| catalog.blacklisted_bundles())
            .unwrap_or_default();
        Self {
            status: Mutex::new("Waiting for the DAW to initialize audio.".into()),
            vst_plugins: Mutex::new(Vec::new()),
            vst_blacklisted_bundles: Mutex::new(blacklisted_bundles),
            vst_plugins_message: Mutex::new("Loading saved VST3 scan results on startup…".into()),
            vst_bundle_rescan_request: Mutex::new(None),
            vst_sort: Mutex::new(VstSort::Name),
            vst_parameter_request: Mutex::new(None),
            vst_parameter_state: Mutex::new(VstParameterState::default()),
            vst_editors: Mutex::new(Vec::new()),
            vst_editor_result: Mutex::new(None),
            vst_preview_requests: Mutex::new(VecDeque::new()),
            vst_preview_pending: Mutex::new(HashSet::new()),
            vst_preview_close_requests: Mutex::new(Vec::new()),
            vst_preview_editors: Mutex::new(HashMap::new()),
            vst_preview_instances: Mutex::new(HashMap::new()),
            vst_preview_editor_result: Mutex::new(None),
            vst_preview_message: Mutex::new(String::new()),
            live_midi,
            live_midi_error,
            live_midi_plugin: Mutex::new(None),
            midi_host_plugin: Mutex::new(None),
            midi_host_started: Mutex::new(None),
            live_midi_route_matches: AtomicBool::new(false),
            midi_host_child: Mutex::new(None),
            midi_host_config: Mutex::new(None),
            midi_host_status: Mutex::new(None),
            peak: AtomicF32::new(0.0),
            bpm: AtomicU64::new(120.0_f64.to_bits()),
            beat: AtomicU64::new(0.0_f64.to_bits()),
            refused: AtomicU64::new(0),
            requested: AtomicU64::new(0),
            sample_rate: AtomicU32::new(0),
            // Restore the saved scan cache and refresh changed bundles as soon
            // as the plugin worker starts; users should not need to rescan
            // manually every time the DAW loads Rustel.
            scan_vst_plugins: AtomicBool::new(true),
            repair_vst_plugins: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            ready: ArrayQueue::new(1),
            retired: ArrayQueue::new(8),
        }
    }

    pub fn request_vst_repair(&self) {
        self.repair_vst_plugins.store(true, Ordering::Release);
        self.scan_vst_plugins.store(true, Ordering::Release);
        *self.vst_plugins_message.lock() =
            "Refreshing plugin folders; successful scans will be reused…".into();
    }

    pub fn request_vst_bundle_rescan(&self, plugin: &VstPluginEntry) {
        *self.vst_bundle_rescan_request.lock() = Some(plugin.bundle.clone());
        self.repair_vst_plugins.store(false, Ordering::Release);
        self.scan_vst_plugins.store(true, Ordering::Release);
        *self.vst_plugins_message.lock() =
            format!("Preparing a fresh scan for {} only…", plugin.name);
    }

    pub fn request_vst_parameters(&self, plugin: &str) {
        let mut state = self.vst_parameter_state.lock();
        if state.plugin == plugin && (state.loading || state.ready) {
            return;
        }
        *state = VstParameterState {
            plugin: plugin.to_owned(),
            loading: true,
            ..VstParameterState::default()
        };
        *self.vst_parameter_request.lock() = Some(plugin.to_owned());
    }

    pub fn request_vst_preview(&self, plugin: &VstPluginEntry) {
        let editor = self.vst_preview_editors.lock().get(&plugin.key).cloned();
        if let Some(editor) = editor {
            *self.vst_preview_editor_result.lock() = Some(editor.open());
            *self.vst_preview_message.lock() =
                format!("Opening a separate preview copy of {}…", plugin.name);
            return;
        }

        let mut pending = self.vst_preview_pending.lock();
        if pending.insert(plugin.key.clone()) {
            self.vst_preview_requests.lock().push_back(plugin.clone());
            *self.vst_preview_message.lock() =
                format!("Preparing a separate preview copy of {}…", plugin.name);
        }
    }

    pub fn has_vst_preview(&self, plugin_key: &str) -> bool {
        self.vst_preview_pending.lock().contains(plugin_key)
            || self.vst_preview_editors.lock().contains_key(plugin_key)
    }

    pub fn close_vst_preview(&self, plugin_key: &str) {
        self.vst_preview_close_requests
            .lock()
            .push(plugin_key.to_owned());
    }

    pub fn open_live_midi_editor(&self, plugin: &VstPluginEntry) -> Result<(), String> {
        let bridge = self.live_midi.as_ref().ok_or_else(|| {
            self.live_midi_error
                .clone()
                .unwrap_or_else(|| "Rustel's live MIDI receiver is unavailable.".into())
        })?;
        let mut running = self.midi_host_child.lock();
        if let Some(child) = running.as_mut() {
            match child.try_wait() {
                Ok(None) => {
                    return Err(
                        "The MIDI source is still streaming. Restore its minimized window from the taskbar, or stop it in Rustel before opening another source."
                            .into(),
                    );
                }
                Ok(Some(_)) => {
                    running.take();
                    self.set_midi_host_plugin(None);
                    self.cleanup_midi_host_files();
                }
                Err(error) => {
                    return Err(format!("Could not check the MIDI VST editor: {error}"));
                }
            }
        }
        let (child, config_path, status_path) = crate::midi_host::launch(
            &plugin.bundle,
            &plugin.name,
            bridge.port(),
            &bridge.token_hex(),
        )?;
        *self.midi_host_config.lock() = Some(config_path);
        *self.midi_host_status.lock() = Some(status_path);
        *self.midi_host_started.lock() = Some(Instant::now());
        self.set_midi_host_plugin(Some(plugin.name.clone()));
        *running = Some(child);
        Ok(())
    }

    pub fn live_midi_host_running(&self) -> bool {
        let mut running = self.midi_host_child.lock();
        let Some(child) = running.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) | Err(_) => true,
            Ok(Some(_)) => {
                running.take();
                drop(running);
                self.set_midi_host_plugin(None);
                self.cleanup_midi_host_files();
                false
            }
        }
    }

    pub fn stop_live_midi_host(&self) -> Result<(), String> {
        let mut running = self.midi_host_child.lock();
        if let Some(child) = running.as_mut() {
            match child.try_wait() {
                Ok(None) => {
                    child
                        .kill()
                        .map_err(|error| format!("Could not stop the MIDI VST host: {error}"))?;
                    child.wait().map_err(|error| {
                        format!("Could not finish stopping the MIDI VST host: {error}")
                    })?;
                }
                Ok(Some(_)) => {}
                Err(error) => {
                    return Err(format!("Could not check the MIDI VST host: {error}"));
                }
            }
            running.take();
        }
        drop(running);
        self.set_midi_host_plugin(None);
        self.cleanup_midi_host_files();
        Ok(())
    }

    fn cleanup_midi_host_files(&self) {
        if let Some(path) = self.midi_host_config.lock().take() {
            let _ = std::fs::remove_file(path);
        }
        if let Some(path) = self.midi_host_status.lock().take() {
            let _ = std::fs::remove_file(path);
        }
        self.midi_host_started.lock().take();
    }

    pub fn poll_live_midi_editor_startup(&self) -> Option<Result<bool, String>> {
        let status_path = self.midi_host_status.lock().clone()?;
        if let Ok(contents) = std::fs::read_to_string(&status_path)
            && let Ok(status) = serde_json::from_str::<MidiHostStartupStatus>(&contents)
        {
            if status.ok {
                self.midi_host_status.lock().take();
                self.midi_host_started.lock().take();
                let _ = std::fs::remove_file(status_path);
                return Some(Ok(self.live_midi_route_matches.load(Ordering::Acquire)));
            }

            if let Some(mut child) = self.midi_host_child.lock().take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            self.set_midi_host_plugin(None);
            self.cleanup_midi_host_files();
            return Some(Err(status.message));
        }

        let mut running = self.midi_host_child.lock();
        let child = running.as_mut()?;
        match child.try_wait() {
            Ok(None) => {
                let timed_out = self
                    .midi_host_started
                    .lock()
                    .as_ref()
                    .is_some_and(|started| started.elapsed() >= Duration::from_secs(30));
                if !timed_out {
                    return None;
                }
                let _ = child.kill();
                let _ = child.wait();
                running.take();
                self.set_midi_host_plugin(None);
                self.cleanup_midi_host_files();
                Some(Err(
                    "The MIDI host did not report its plugin window within 30 seconds. The plugin may have failed to load."
                        .into(),
                ))
            }
            Ok(Some(exit)) => {
                running.take();
                self.set_midi_host_plugin(None);
                self.cleanup_midi_host_files();
                Some(Err(format!(
                    "The MIDI host exited before opening the plugin window (exit code: {:?}).",
                    exit.code()
                )))
            }
            Err(error) => Some(Err(format!(
                "Could not check whether the MIDI VST window opened: {error}"
            ))),
        }
    }

    fn set_active_live_midi_plugin(&self, plugin: Option<String>) {
        *self.live_midi_plugin.lock() = plugin.clone();
        let host_plugin = self.midi_host_plugin.lock();
        self.live_midi_route_matches.store(
            live_midi_source_matches(plugin.as_deref(), host_plugin.as_deref()),
            Ordering::Release,
        );
    }

    fn set_midi_host_plugin(&self, plugin: Option<String>) {
        *self.midi_host_plugin.lock() = plugin.clone();
        let active_plugin = self.live_midi_plugin.lock();
        self.live_midi_route_matches.store(
            live_midi_source_matches(active_plugin.as_deref(), plugin.as_deref()),
            Ordering::Release,
        );
    }

    pub fn open_vst_plugin_editor(&self, editor: &rustel_vst_host::PluginEditor) {
        *self.vst_editor_result.lock() = Some(editor.open());
    }

    pub fn poll_vst_editor_result(&self) -> Option<Result<(), String>> {
        let mut pending = self.vst_editor_result.lock();
        match pending.as_ref()?.try_recv() {
            Ok(result) => {
                *pending = None;
                Some(result)
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                *pending = None;
                Some(Err(
                    "The plugin host stopped before opening its editor.".into()
                ))
            }
        }
    }

    pub fn poll_vst_preview_editor_result(&self) -> Option<Result<(), String>> {
        let mut pending = self.vst_preview_editor_result.lock();
        match pending.as_ref()?.try_recv() {
            Ok(result) => {
                *pending = None;
                Some(result)
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                *pending = None;
                Some(Err(
                    "The plugin host stopped before opening the preview editor.".into(),
                ))
            }
        }
    }
}

fn live_midi_source_matches(active: Option<&str>, hosted: Option<&str>) -> bool {
    matches!((active, hosted), (Some(active), Some(hosted)) if active == hosted)
}

fn service_vst_preview_requests(shared: &Shared) {
    let close_requests = std::mem::take(&mut *shared.vst_preview_close_requests.lock());
    for key in close_requests {
        shared
            .vst_preview_requests
            .lock()
            .retain(|plugin| plugin.key != key);
        let mut closed = false;
        if let Some(editor) = shared.vst_preview_editors.lock().remove(&key) {
            let _ = editor.dispose().recv_timeout(Duration::from_secs(2));
            closed = true;
        }
        if let Some(instance) = shared.vst_preview_instances.lock().remove(&key) {
            keep_vst_preview_chains(shared, vec![instance.chain]);
            drop(instance);
            closed = true;
        }
        if shared.vst_preview_pending.lock().remove(&key) {
            closed = true;
        }
        if closed {
            *shared.vst_preview_message.lock() = "Preview copy closed.".into();
        }
    }

    let Some(plugin) = shared.vst_preview_requests.lock().pop_front() else {
        return;
    };
    if shared.shutdown.load(Ordering::Acquire) {
        shared.vst_preview_pending.lock().remove(&plugin.key);
        return;
    }

    *shared.vst_preview_message.lock() =
        format!("Preparing a separate preview copy of {}…", plugin.name);
    match build_vst_preview(shared, &plugin) {
        Ok((instance, editor)) => {
            *shared.vst_preview_editor_result.lock() = Some(editor.open());
            shared
                .vst_preview_editors
                .lock()
                .insert(plugin.key.clone(), editor);
            shared
                .vst_preview_instances
                .lock()
                .insert(plugin.key.clone(), instance);
            keep_vst_preview_chains(shared, Vec::new());
            *shared.vst_preview_message.lock() = format!(
                "Opening a separate preview copy of {}. Changes here do not change Patch playback.",
                plugin.name
            );
        }
        Err(error) => {
            *shared.vst_preview_message.lock() =
                format!("Could not open a preview copy of {}: {error}", plugin.name);
        }
    }
    shared.vst_preview_pending.lock().remove(&plugin.key);
}

fn build_vst_preview(
    shared: &Shared,
    plugin: &VstPluginEntry,
) -> Result<(VstPreviewInstance, rustel_vst_host::PluginEditor), String> {
    if !plugin.bundle.exists() {
        return Err(format!(
            "The selected bundle is missing: {}",
            plugin.bundle.display()
        ));
    }

    let host = rustel_runtime::vst::host();
    let deadline = Instant::now() + Duration::from_secs(120);
    let (key, _) = loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return Err("Rustel is closing.".into());
        }
        match host.key(&plugin.name, None, plugin.instrument)? {
            Some(resolved) => break resolved,
            None if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            None => {
                return Err("The plugin did not finish loading within two minutes.".into());
            }
        }
    };

    let sample_rate = shared.sample_rate.load(Ordering::Acquire);
    let sample_rate = if (8_000..=192_000).contains(&sample_rate) {
        sample_rate
    } else {
        48_000
    };
    let chain = NEXT_PREVIEW_CHAIN.fetch_sub(1, Ordering::Relaxed);
    let slot = if plugin.instrument {
        InsertSlot::instrument(chain)
    } else {
        InsertSlot::effect(chain, 0)
    };
    let instance = host
        .insert_interactive(key, sample_rate, slot)
        .ok_or_else(|| {
            format!(
                "Rustel could not create a preview instance of {}.",
                plugin.name
            )
        })?;
    let editor = host.editor_for(key, sample_rate, slot).ok_or_else(|| {
        format!(
            "Rustel created a preview instance of {} but could not find its editor.",
            plugin.name
        )
    })?;
    Ok((
        VstPreviewInstance {
            _copy: instance,
            chain,
        },
        editor,
    ))
}

fn keep_vst_preview_chains(shared: &Shared, ended: Vec<u64>) {
    let named = shared
        .vst_preview_instances
        .lock()
        .values()
        .map(|instance| instance.chain)
        .collect::<Vec<_>>();
    rustel_runtime::vst::host().keep(PREVIEW_HOST_CALLER, Vec::new(), named, Vec::new(), ended);
}

#[cfg(test)]
mod live_midi_route_tests {
    use super::{Shared, VstPluginEntry, live_midi_source_matches, service_vst_preview_requests};
    use std::path::PathBuf;

    #[test]
    fn live_midi_routes_only_when_the_active_and_open_source_match() {
        assert!(live_midi_source_matches(
            Some("Logo MIDI"),
            Some("Logo MIDI")
        ));
        assert!(!live_midi_source_matches(
            Some("Logo MIDI"),
            Some("Other MIDI")
        ));
        assert!(!live_midi_source_matches(Some("Logo MIDI"), None));
        assert!(!live_midi_source_matches(None, Some("Logo MIDI")));
    }

    #[test]
    fn stopping_without_a_running_midi_host_is_safe() {
        let shared = Shared::new();
        assert!(!shared.live_midi_host_running());
        shared
            .stop_live_midi_host()
            .expect("stopping an absent MIDI host is harmless");
        assert!(!shared.live_midi_host_running());
    }

    #[test]
    fn preview_requests_are_deduplicated_until_the_worker_handles_them() {
        let shared = Shared::new();
        let plugin = VstPluginEntry {
            key: "preview-class-id".into(),
            name: "Preview Synth".into(),
            bundle: PathBuf::from("Preview.vst3"),
            vendor: "Example".into(),
            categories: "Instrument".into(),
            instrument: true,
            display_label: String::new(),
            midi_source: false,
            order: 0,
            scan_ready: true,
            scan_succeeded: true,
            scan_error: None,
        };

        shared.request_vst_preview(&plugin);
        shared.request_vst_preview(&plugin);

        assert_eq!(shared.vst_preview_requests.lock().len(), 1);
        assert!(shared.has_vst_preview("preview-class-id"));
    }

    #[test]
    fn closing_a_queued_preview_cancels_its_load_request() {
        let shared = Shared::new();
        let plugin = VstPluginEntry {
            key: "preview-class-id".into(),
            name: "Preview Synth".into(),
            bundle: PathBuf::from("Preview.vst3"),
            vendor: "Example".into(),
            categories: "Instrument".into(),
            instrument: true,
            display_label: String::new(),
            midi_source: false,
            order: 0,
            scan_ready: true,
            scan_succeeded: true,
            scan_error: None,
        };

        shared.request_vst_preview(&plugin);
        shared.close_vst_preview(&plugin.key);
        service_vst_preview_requests(&shared);

        assert!(shared.vst_preview_requests.lock().is_empty());
        assert!(!shared.has_vst_preview(&plugin.key));
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let preview_chains = self
            .vst_preview_instances
            .get_mut()
            .values()
            .map(|instance| instance.chain)
            .collect::<Vec<_>>();
        if !preview_chains.is_empty() {
            rustel_runtime::vst::host().keep(
                PREVIEW_HOST_CALLER,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                preview_chains,
            );
        }
        for (_, editor) in self.vst_preview_editors.get_mut().drain() {
            let _ = editor.dispose().recv_timeout(Duration::from_secs(2));
        }
        self.vst_preview_instances.get_mut().clear();
        for editor in self.vst_editors.get_mut().drain(..) {
            let _ = editor.dispose().recv_timeout(Duration::from_secs(2));
        }
        if let Some(mut child) = self.midi_host_child.get_mut().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(config) = self.midi_host_config.get_mut().take() {
            let _ = std::fs::remove_file(config);
        }
        if let Some(status) = self.midi_host_status.get_mut().take() {
            let _ = std::fs::remove_file(status);
        }
    }
}

pub struct Engine {
    pub shared: Arc<Shared>,
    params: Arc<RustelParams>,
    worker: Option<JoinHandle<()>>,
    plan: Option<Box<PreparedPlan>>,
    midi_backend: Option<ScalarBackend>,
    hosted_midi_backend: Option<ScalarBackend>,
    deferred_retirement: Option<Box<PreparedPlan>>,
    frame: u64,
    sample_rate: f64,
    expected_beat: Option<f64>,
    free_beat: f64,
    was_playing: bool,
    last_midi_source_frame: Option<usize>,
    live_midi_connected: bool,
    live_midi_notes: [[bool; 128]; 16],
    host_midi_notes: [[bool; 128]; 16],
    gate: f32,
    midi_gate: f32,
    was_enabled: bool,
}

impl Engine {
    pub fn new(params: Arc<RustelParams>) -> Self {
        Self {
            shared: Arc::new(Shared::new()),
            params,
            worker: None,
            plan: None,
            midi_backend: None,
            hosted_midi_backend: None,
            deferred_retirement: None,
            frame: 0,
            sample_rate: 48_000.0,
            expected_beat: None,
            free_beat: 0.0,
            was_playing: false,
            last_midi_source_frame: None,
            live_midi_connected: false,
            live_midi_notes: [[false; 128]; 16],
            host_midi_notes: [[false; 128]; 16],
            gate: 0.0,
            midi_gate: 0.0,
            was_enabled: true,
        }
    }

    pub fn initialize(&mut self, sample_rate: f32) -> bool {
        if !sample_rate.is_finite() || !(8_000.0..=192_000.0).contains(&sample_rate) {
            *self.shared.status.lock() = "Supported sample rates: 8–192 kHz.".into();
            return false;
        }
        self.sample_rate = f64::from(sample_rate);
        match ScalarBackend::prepared(sample_rate.round() as u32, 64) {
            Ok(backend) => {
                self.midi_backend = Some(backend);
                self.hosted_midi_backend =
                    match prepare_hosted_midi_backend(sample_rate.round() as u32) {
                        Ok(backend) => Some(backend),
                        Err(error) => {
                            *self.shared.status.lock() =
                                format!("Could not prepare hosted MIDI instrument: {error}");
                            return false;
                        }
                    };
            }
            Err(error) => {
                *self.shared.status.lock() = format!("Could not prepare MIDI instrument: {error}");
                return false;
            }
        }
        self.shared
            .sample_rate
            .store(sample_rate.round() as u32, Ordering::Release);
        if self
            .plan
            .as_ref()
            .is_some_and(|plan| plan.sample_rate == sample_rate.round() as u32)
        {
            self.reset();
            return true;
        }
        *self.shared.status.lock() = "Preparing score…".into();
        if self.worker.is_none() {
            let shared = self.shared.clone();
            let params = self.params.clone();
            match thread::Builder::new()
                .name("rustel-score".into())
                .stack_size(QUERY_WORKER_STACK_BYTES)
                .spawn(move || worker(shared, params))
            {
                Ok(worker) => self.worker = Some(worker),
                Err(error) => {
                    *self.shared.status.lock() = format!("Could not start score worker: {error}");
                    return false;
                }
            }
        }
        // Initialization is not the real-time callback. Prime the first score
        // here so a DAW's immediate offline bounce need not race a worker.
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Some(plan) = self.shared.ready.pop() {
                if plan.sample_rate == sample_rate.round() as u32 {
                    self.shared
                        .set_active_live_midi_plugin(plan.live_midi_plugin.clone());
                    self.plan = Some(plan);
                    self.reset();
                    return true;
                }
            }
            if self.shared.status.lock().starts_with("Score refused.") {
                return true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        // Keep the editor accessible for correcting a refused saved score.
        *self.shared.status.lock() =
            "No prepared score. Open the editor, correct the score, and press Evaluate.".into();
        true
    }

    pub fn reset(&mut self) {
        if let Some(plan) = &mut self.plan {
            plan.backend.reset_at(0);
            if let Some(live_vsti) = plan.live_vsti.as_mut() {
                live_vsti(LiveVstiCommand::Reset);
            }
            if let Some(live_csound) = plan.live_csound.as_mut() {
                live_csound(compiler::LiveCsoundCommand::Reset);
            }
        }
        self.frame = 0;
        self.expected_beat = None;
        self.free_beat = 0.0;
        self.was_playing = false;
        self.last_midi_source_frame = None;
        self.live_midi_connected = false;
        self.live_midi_notes = [[false; 128]; 16];
        self.host_midi_notes = [[false; 128]; 16];
        self.gate = 0.0;
        self.midi_gate = 0.0;
        self.was_enabled = self.params.enabled.value();
        if let Some(backend) = &mut self.midi_backend {
            backend.reset_at(0);
        }
        if let Some(backend) = &mut self.hosted_midi_backend {
            backend.reset_at(0);
        }
        if let Some(backend) = self
            .plan
            .as_mut()
            .and_then(|plan| plan.host_midi_backend.as_mut())
        {
            backend.reset_at(0);
        }
    }

    fn receive_plan(&mut self) {
        if let Some(retired) = self.deferred_retirement.take() {
            if let Err(retired) = self.shared.retired.push(retired) {
                self.deferred_retirement = Some(retired);
                return;
            }
        }
        if let Some(mut plan) = self.shared.ready.pop() {
            self.shared
                .set_active_live_midi_plugin(plan.live_midi_plugin.clone());
            plan.backend.reset_at(self.frame);
            if let Some(backend) = &mut plan.host_midi_backend {
                backend.reset_at(self.frame);
            }
            if let Some(old) = self.plan.as_mut()
                && let Some(live_vsti) = old.live_vsti.as_mut()
            {
                live_vsti(LiveVstiCommand::Reset);
            }
            if let Some(old) = self.plan.as_mut()
                && let Some(live_csound) = old.live_csound.as_mut()
            {
                live_csound(compiler::LiveCsoundCommand::Reset);
            }
            if let Some(backend) = &mut self.hosted_midi_backend {
                backend.reset_at(self.frame);
            }
            if let Some(old) = self.plan.replace(plan) {
                if let Err(old) = self.shared.retired.push(old) {
                    self.deferred_retirement = Some(old);
                }
            }
            self.gate = 0.0;
            self.last_midi_source_frame = None;
            self.live_midi_connected = false;
            self.live_midi_notes = [[false; 128]; 16];
            self.host_midi_notes = [[false; 128]; 16];
        }
    }

    pub fn process(
        &mut self,
        buffer: &mut Buffer,
        transport: &HostTransport,
        next_midi_event: &mut impl FnMut() -> Option<MidiInputEvent>,
    ) {
        self.receive_plan();
        let bpm = transport
            .tempo
            .filter(|value| value.is_finite() && (1.0..=999.0).contains(value))
            .unwrap_or(120.0);
        self.shared.bpm.store(bpm.to_bits(), Ordering::Relaxed);
        let beats_per_frame = bpm / (60.0 * self.sample_rate);
        let enabled = self.params.enabled.value();
        let follow = self.params.follow_host.value();
        let playing = enabled && (!follow || transport.playing);
        if !enabled && self.was_enabled {
            if let Some(backend) = &mut self.midi_backend {
                backend.reset_at(self.frame);
            }
            let (live_vsti, live_csound) = if let Some(plan) = self.plan.as_mut() {
                (plan.live_vsti.as_mut(), plan.live_csound.as_mut())
            } else {
                (None, None)
            };
            release_live_midi_notes(
                &mut self.live_midi_notes,
                &mut self.hosted_midi_backend,
                live_vsti,
                live_csound,
                self.frame,
                &self.shared.refused,
            );
            if let Some(plan) = self.plan.as_mut() {
                let host_backend = if plan.host_midi_backend.is_some() {
                    &mut plan.host_midi_backend
                } else {
                    &mut self.hosted_midi_backend
                };
                release_live_midi_notes(
                    &mut self.host_midi_notes,
                    host_backend,
                    plan.live_vsti.as_mut(),
                    plan.live_csound.as_mut(),
                    self.frame,
                    &self.shared.refused,
                );
                if let Some(backend) = &mut plan.host_midi_backend {
                    backend.reset_at(self.frame);
                }
            }
            if let Some(live_csound) = self
                .plan
                .as_mut()
                .and_then(|plan| plan.live_csound.as_mut())
            {
                live_csound(compiler::LiveCsoundCommand::Reset);
            }
        }
        self.was_enabled = enabled;
        let start_beat = if follow {
            transport
                .position_beats
                .filter(|value| value.is_finite())
                .unwrap_or(self.free_beat)
        } else {
            self.free_beat
        };
        self.shared
            .beat
            .store(start_beat.to_bits(), Ordering::Relaxed);
        let seek = self
            .expected_beat
            .is_some_and(|expected| (start_beat - expected).abs() > beats_per_frame * 2.0);
        if playing && (!self.was_playing || seek) {
            if let Some(plan) = &mut self.plan {
                plan.backend.reset_at(self.frame);
            }
            if let Some(backend) = &mut self.hosted_midi_backend {
                backend.reset_at(self.frame);
            }
            self.last_midi_source_frame = None;
            self.gate = 0.0;
        }
        if !playing && self.was_playing {
            if let Some(backend) = &mut self.hosted_midi_backend {
                backend.reset_at(self.frame);
            }
        }
        let count = buffer.samples();
        let channels = buffer.as_slice();
        let mut peak = 0.0_f32;
        let mut offset = 0;
        let mut next_event = next_midi_event();
        let midi_style = self
            .plan
            .as_ref()
            .and_then(|plan| {
                plan.notes.iter().find(|note| {
                    note.event.sample.is_none()
                        && note.event.wavetable.is_none()
                        && note.event.synth.is_none()
                        && note.event.controls.kabel.is_none()
                })
            })
            .map(|note| (note.event.controls.waveform, note.event.controls.envelope))
            .unwrap_or((Waveform::Sine, Envelope::default()));
        let hosted_midi_synth = self
            .plan
            .as_ref()
            .map(|plan| plan.hosted_midi_synth)
            .unwrap_or_default();
        let live_midi_enabled = self.plan.as_ref().is_some_and(|plan| {
            plan.live_midi_plugin.is_some()
                && self.shared.live_midi_route_matches.load(Ordering::Acquire)
        });
        if let Some(bridge) = &self.shared.live_midi {
            bridge.set_transport_playing(playing && live_midi_enabled);
        }
        let live_vsti_enabled = self
            .plan
            .as_ref()
            .is_some_and(|plan| plan.live_vsti.is_some());
        let live_csound_enabled = self
            .plan
            .as_ref()
            .is_some_and(|plan| plan.live_csound.is_some())
            && self.params.allow_csound.value();
        let live_midi_connected = self
            .shared
            .live_midi
            .as_ref()
            .is_some_and(LiveMidiBridge::is_connected)
            && live_midi_enabled;
        if self.live_midi_connected && !live_midi_connected {
            let (live_vsti, live_csound) = if let Some(plan) = self.plan.as_mut() {
                (plan.live_vsti.as_mut(), plan.live_csound.as_mut())
            } else {
                (None, None)
            };
            release_live_midi_notes(
                &mut self.live_midi_notes,
                &mut self.hosted_midi_backend,
                live_vsti,
                live_csound,
                self.frame,
                &self.shared.refused,
            );
            if let Some(live_csound) = self
                .plan
                .as_mut()
                .and_then(|plan| plan.live_csound.as_mut())
            {
                live_csound(compiler::LiveCsoundCommand::Reset);
            }
        }
        self.live_midi_connected = live_midi_connected;
        while offset < count {
            let frames = (count - offset).min(64);
            let mut pcm = [0.0_f32; 128];
            let mut midi_pcm = [0.0_f32; 128];
            let mut hosted_midi_pcm = [0.0_f32; 128];
            let mut host_midi_pcm = [0.0_f32; 128];
            let mut live_vsti_pcm = [0.0_f32; 128];
            let mut live_csound_pcm = [0.0_f32; 128];
            let mut live_vsti_left = [0.0_f32; 64];
            let mut live_vsti_right = [0.0_f32; 64];
            let mut live_csound_left = [0.0_f32; 64];
            let mut live_csound_right = [0.0_f32; 64];
            let block_end = offset + frames;
            let mut source_midi_sample_offset = 0u32;
            if let Some(bridge) = &self.shared.live_midi {
                while let Some(event) = bridge.pop() {
                    if !live_midi_enabled {
                        continue;
                    }
                    let event_frame = self.frame + offset as u64;
                    let frame_offset =
                        source_midi_sample_offset.min(frames.saturating_sub(1) as u32);
                    source_midi_sample_offset = source_midi_sample_offset.saturating_add(1);
                    let (live_vsti, live_csound) = if let Some(plan) = self.plan.as_mut() {
                        (plan.live_vsti.as_mut(), plan.live_csound.as_mut())
                    } else {
                        (None, None)
                    };
                    let queued = route_live_midi_event(
                        event,
                        enabled,
                        event_frame,
                        frame_offset,
                        &mut self.hosted_midi_backend,
                        live_vsti,
                        live_csound,
                        midi_style,
                        hosted_midi_synth,
                        None,
                    );
                    if queued {
                        match event {
                            LiveMidiEvent::NoteOn {
                                channel,
                                note,
                                velocity,
                            } if enabled && velocity.is_finite() && velocity > 0.0 => {
                                self.live_midi_notes[channel as usize][note as usize] = true;
                            }
                            LiveMidiEvent::NoteOn { channel, note, .. }
                            | LiveMidiEvent::NoteOff { channel, note } => {
                                self.live_midi_notes[channel as usize][note as usize] = false;
                            }
                        }
                    }
                    if !queued {
                        self.shared.refused.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            while let Some(event) = next_event {
                let timing = event.timing() as usize;
                if timing >= block_end && block_end < count {
                    break;
                }
                if timing >= count {
                    break;
                }
                next_event = next_midi_event();
                let event_frame = self.frame + u64::from(event.timing());
                let frame_offset = event
                    .timing()
                    .saturating_sub(offset as u32)
                    .min(frames.saturating_sub(1) as u32);
                let host_midi_input = self.plan.as_ref().is_some_and(|plan| plan.host_midi_input);
                let queued = if host_midi_input {
                    let Some(plan) = self.plan.as_mut() else {
                        continue;
                    };
                    route_plan_host_midi_event(
                        plan,
                        &mut self.hosted_midi_backend,
                        event,
                        enabled,
                        event_frame,
                        frame_offset,
                        midi_style,
                    )
                } else {
                    match event {
                        MidiInputEvent::NoteOn {
                            channel,
                            note,
                            velocity,
                            ..
                        } if enabled => {
                            let velocity = if velocity.is_finite() {
                                velocity.clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            if velocity > 0.0 {
                                queue_midi_note(
                                    &mut self.midi_backend,
                                    channel,
                                    note,
                                    velocity,
                                    event_frame,
                                    midi_style,
                                    None,
                                )
                            } else {
                                queue_midi_release(
                                    &mut self.midi_backend,
                                    channel,
                                    note,
                                    event_frame,
                                )
                            }
                        }
                        MidiInputEvent::NoteOn { channel, note, .. }
                        | MidiInputEvent::NoteOff { channel, note, .. } => {
                            queue_midi_release(&mut self.midi_backend, channel, note, event_frame)
                        }
                    }
                };
                if host_midi_input && queued {
                    match event {
                        MidiInputEvent::NoteOn {
                            channel,
                            note,
                            velocity,
                            ..
                        } if enabled && velocity.is_finite() && velocity > 0.0 => {
                            self.host_midi_notes[channel as usize][note as usize] = true;
                        }
                        MidiInputEvent::NoteOn { channel, note, .. }
                        | MidiInputEvent::NoteOff { channel, note, .. } => {
                            self.host_midi_notes[channel as usize][note as usize] = false;
                        }
                    }
                }
                if !queued {
                    self.shared.refused.fetch_add(1, Ordering::Relaxed);
                }
            }
            let vsti_submitted = if live_vsti_enabled {
                self.plan
                    .as_mut()
                    .and_then(|plan| plan.live_vsti.as_mut())
                    .is_some_and(|processor| {
                        processor(LiveVstiCommand::Submit {
                            left: &mut live_vsti_left[..frames],
                            right: &mut live_vsti_right[..frames],
                            beats: start_beat + offset as f64 * beats_per_frame,
                            tempo: bpm as f32,
                        })
                    })
            } else {
                false
            };
            if live_vsti_enabled && !vsti_submitted {
                self.shared.refused.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(plan) = &mut self.plan {
                if plan.sample_rate == self.sample_rate.round() as u32 {
                    if let Some(phrase) = &plan.rendered_phrase {
                        // A rendered Csound phrase is never rate-shifted to
                        // follow a tempo change. The worker prepares a new
                        // phrase for the new tempo; until then this path is
                        // silent rather than changing the instrument's pitch.
                        let csound_allowed =
                            !plan.requires_csound || self.params.allow_csound.value();
                        let tempo_matches =
                            csound_allowed && (plan.rendered_bpm - bpm).abs() < 0.01;
                        if playing && tempo_matches && plan.period_beats > 0.0 {
                            let phrase_frames = phrase.len() / 2;
                            for index in 0..frames {
                                let beat = start_beat + (offset + index) as f64 * beats_per_frame;
                                let source_frame =
                                    rendered_frame_at(beat, plan.period_beats, phrase_frames);
                                pcm[index * 2] = phrase[source_frame * 2];
                                pcm[index * 2 + 1] = phrase[source_frame * 2 + 1];
                                if should_emit_midi_events(
                                    &mut self.last_midi_source_frame,
                                    source_frame,
                                ) {
                                    let output_frame = source_frame as i64;
                                    let first = plan
                                        .midi_output_events
                                        .partition_point(|event| event.frame < output_frame);
                                    for event in plan.midi_output_events[first..]
                                        .iter()
                                        .take_while(|event| event.frame == output_frame)
                                    {
                                        let at = self.frame + (offset + index) as u64;
                                        let queued = if event.is_note_on && event.velocity > 0.0 {
                                            queue_midi_note(
                                                &mut self.hosted_midi_backend,
                                                event.channel,
                                                event.note,
                                                event.velocity,
                                                at,
                                                midi_style,
                                                Some(hosted_midi_synth),
                                            )
                                        } else {
                                            queue_midi_release(
                                                &mut self.hosted_midi_backend,
                                                event.channel,
                                                event.note,
                                                at,
                                            )
                                        };
                                        if !queued {
                                            self.shared.refused.fetch_add(1, Ordering::Relaxed);
                                        }
                                    }
                                    self.last_midi_source_frame = Some(source_frame);
                                }
                            }
                        }
                    } else {
                        if playing {
                            let begin = start_beat + offset as f64 * beats_per_frame;
                            admit(
                                plan,
                                begin,
                                begin + frames as f64 * beats_per_frame,
                                beats_per_frame,
                                self.frame + offset as u64,
                                bpm,
                                &self.shared.refused,
                            );
                        }
                        plan.backend.process_block(&mut pcm[..frames * 2], frames);
                    }
                }
            }
            if let Some(backend) = &mut self.midi_backend {
                backend.process_block(&mut midi_pcm[..frames * 2], frames);
            }
            if let Some(backend) = &mut self.hosted_midi_backend {
                backend.process_block(&mut hosted_midi_pcm[..frames * 2], frames);
            }
            if let Some(backend) = self
                .plan
                .as_mut()
                .and_then(|plan| plan.host_midi_backend.as_mut())
            {
                backend.process_block(&mut host_midi_pcm[..frames * 2], frames);
            }
            if vsti_submitted {
                if let Some(processor) = self.plan.as_mut().and_then(|plan| plan.live_vsti.as_mut())
                    && processor(LiveVstiCommand::Collect {
                        left: &mut live_vsti_left[..frames],
                        right: &mut live_vsti_right[..frames],
                    })
                {
                    for index in 0..frames {
                        live_vsti_pcm[index * 2] = live_vsti_left[index];
                        live_vsti_pcm[index * 2 + 1] = live_vsti_right[index];
                    }
                } else {
                    self.shared.refused.fetch_add(1, Ordering::Relaxed);
                }
            }
            let csound_submitted = live_csound_enabled
                && self
                    .plan
                    .as_mut()
                    .and_then(|plan| plan.live_csound.as_mut())
                    .is_some_and(|processor| {
                        processor(compiler::LiveCsoundCommand::Render {
                            left: &mut live_csound_left[..frames],
                            right: &mut live_csound_right[..frames],
                        })
                    });
            if csound_submitted {
                for index in 0..frames {
                    live_csound_pcm[index * 2] = live_csound_left[index];
                    live_csound_pcm[index * 2 + 1] = live_csound_right[index];
                }
            }
            let midi_effect_target = self.plan.as_ref().and_then(|plan| {
                if plan.live_vsti.is_some() {
                    Some(0)
                } else if plan.live_csound.is_some() && live_csound_enabled {
                    Some(1)
                } else if plan.host_midi_backend.is_some() {
                    Some(2)
                } else if plan.host_midi_input
                    || plan.live_midi_plugin.is_some()
                    || !plan.midi_output_events.is_empty()
                {
                    Some(3)
                } else {
                    None
                }
            });
            if let Some(target) = midi_effect_target
                && let Some(plan) = self.plan.as_mut()
                && let Some(effects) = plan.live_audio_effects.as_mut()
            {
                let target_pcm = match target {
                    0 => &mut live_vsti_pcm,
                    1 => &mut live_csound_pcm,
                    2 => &mut host_midi_pcm,
                    _ => &mut hosted_midi_pcm,
                };
                let (left, right) = match target {
                    0 => (&mut live_vsti_left, &mut live_vsti_right),
                    1 => (&mut live_csound_left, &mut live_csound_right),
                    _ => (&mut live_vsti_left, &mut live_vsti_right),
                };
                for index in 0..frames {
                    left[index] = target_pcm[index * 2];
                    right[index] = target_pcm[index * 2 + 1];
                }
                effects.process(&mut left[..frames], &mut right[..frames]);
                for index in 0..frames {
                    target_pcm[index * 2] = left[index];
                    target_pcm[index * 2 + 1] = right[index];
                }
            }
            for index in 0..frames {
                let target = if playing { 1.0 } else { 0.0 };
                let step = (self.sample_rate * 0.005).recip() as f32;
                self.gate += (target - self.gate).clamp(-step, step);
                let midi_target = if enabled { 1.0 } else { 0.0 };
                self.midi_gate += (midi_target - self.midi_gate).clamp(-step, step);
                let gain = self.params.gain.smoothed.next();
                for channel in 0..channels.len() {
                    let value = pcm[index * 2 + channel.min(1)] * (gain * self.gate)
                        + midi_pcm[index * 2 + channel.min(1)] * (gain * self.midi_gate);
                    let value = value
                        + host_midi_pcm[index * 2 + channel.min(1)] * (gain * self.midi_gate)
                        + hosted_midi_pcm[index * 2 + channel.min(1)] * (gain * self.midi_gate)
                        + live_vsti_pcm[index * 2 + channel.min(1)] * (gain * self.midi_gate)
                        + live_csound_pcm[index * 2 + channel.min(1)] * (gain * self.midi_gate);
                    // Contain a failed DSP voice instead of passing NaN to a DAW.
                    let value = if value.is_finite() { value } else { 0.0 };
                    channels[channel][offset + index] = value;
                    peak = peak.max(value.abs());
                }
            }
            offset += frames;
        }
        let end = start_beat + count as f64 * beats_per_frame;
        self.free_beat = if playing { end } else { start_beat };
        self.expected_beat = playing.then_some(end);
        self.was_playing = playing;
        self.frame = self.frame.saturating_add(count as u64);
        self.shared.peak.store(peak, Ordering::Relaxed);
    }
}

fn route_live_midi_event(
    event: LiveMidiEvent,
    enabled: bool,
    frame: u64,
    frame_offset: u32,
    backend: &mut Option<ScalarBackend>,
    live_vsti: Option<&mut LiveVstiProcessor>,
    live_csound: Option<&mut compiler::LiveCsoundProcessor>,
    midi_style: (Waveform, Envelope),
    synth: RustelMidiSynth,
    template: Option<OnsetEvent<CompactKabelControls>>,
) -> bool {
    let mut live_csound = live_csound;
    match event {
        LiveMidiEvent::NoteOn {
            channel,
            note,
            velocity,
        } if enabled && velocity.is_finite() && velocity > 0.0 => {
            if let Some(processor) = live_vsti {
                processor(LiveVstiCommand::NoteOn {
                    channel,
                    note,
                    velocity: velocity.clamp(0.0, 1.0),
                    frame_offset,
                })
            } else if let Some(processor) = live_csound.as_deref_mut() {
                processor(compiler::LiveCsoundCommand::NoteOn {
                    event: LiveMidiEvent::NoteOn {
                        channel,
                        note,
                        velocity: velocity.clamp(0.0, 1.0),
                    },
                    frame_offset,
                })
            } else {
                if let Some(template) = template {
                    queue_midi_note_from_template(
                        backend,
                        channel,
                        note,
                        velocity.clamp(0.0, 1.0),
                        frame,
                        template,
                    )
                } else {
                    queue_midi_note(
                        backend,
                        channel,
                        note,
                        velocity.clamp(0.0, 1.0),
                        frame,
                        midi_style,
                        Some(synth),
                    )
                }
            }
        }
        LiveMidiEvent::NoteOn { channel, note, .. } | LiveMidiEvent::NoteOff { channel, note } => {
            if let Some(processor) = live_vsti {
                processor(LiveVstiCommand::NoteOff {
                    channel,
                    note,
                    frame_offset,
                })
            } else if let Some(processor) = live_csound {
                processor(compiler::LiveCsoundCommand::NoteOff {
                    event: LiveMidiEvent::NoteOff { channel, note },
                    frame_offset,
                })
            } else {
                queue_midi_release(backend, channel, note, frame)
            }
        }
    }
}

fn route_plan_host_midi_event(
    plan: &mut PreparedPlan,
    hosted_backend: &mut Option<ScalarBackend>,
    event: MidiInputEvent,
    enabled: bool,
    frame: u64,
    frame_offset: u32,
    midi_style: (Waveform, Envelope),
) -> bool {
    let template = match event {
        MidiInputEvent::NoteOn { note, velocity, .. } if enabled && velocity > 0.0 => plan
            .host_midi_templates
            .as_ref()
            .and_then(|templates| templates.get(usize::from(note)))
            .copied()
            .flatten(),
        _ => None,
    };
    if plan.host_midi_backend.is_some()
        && enabled
        && let MidiInputEvent::NoteOn { velocity, .. } = event
        && velocity > 0.0
        && template.is_none()
    {
        return true;
    }
    let event = match event {
        MidiInputEvent::NoteOn {
            channel,
            note,
            velocity,
            ..
        } => LiveMidiEvent::NoteOn {
            channel,
            note,
            velocity,
        },
        MidiInputEvent::NoteOff { channel, note, .. } => LiveMidiEvent::NoteOff { channel, note },
    };
    let synth = plan.hosted_midi_synth;
    if plan.host_midi_backend.is_some() {
        route_live_midi_event(
            event,
            enabled,
            frame,
            frame_offset,
            &mut plan.host_midi_backend,
            plan.live_vsti.as_mut(),
            plan.live_csound.as_mut(),
            midi_style,
            synth,
            template,
        )
    } else {
        route_live_midi_event(
            event,
            enabled,
            frame,
            frame_offset,
            hosted_backend,
            plan.live_vsti.as_mut(),
            plan.live_csound.as_mut(),
            midi_style,
            synth,
            template,
        )
    }
}

fn release_live_midi_notes(
    notes: &mut [[bool; 128]; 16],
    backend: &mut Option<ScalarBackend>,
    live_vsti: Option<&mut LiveVstiProcessor>,
    live_csound: Option<&mut compiler::LiveCsoundProcessor>,
    frame: u64,
    refused: &AtomicU64,
) {
    let mut live_vsti = live_vsti;
    let mut live_csound = live_csound;
    for (channel, active_notes) in notes.iter_mut().enumerate() {
        for (note, active) in active_notes.iter_mut().enumerate() {
            if *active {
                let queued = if let Some(processor) = live_vsti.as_deref_mut() {
                    processor(LiveVstiCommand::NoteOff {
                        channel: channel as u8,
                        note: note as u8,
                        frame_offset: 0,
                    })
                } else if let Some(processor) = live_csound.as_deref_mut() {
                    processor(compiler::LiveCsoundCommand::NoteOff {
                        event: LiveMidiEvent::NoteOff {
                            channel: channel as u8,
                            note: note as u8,
                        },
                        frame_offset: 0,
                    })
                } else {
                    queue_midi_release(backend, channel as u8, note as u8, frame)
                };
                if !queued {
                    refused.fetch_add(1, Ordering::Relaxed);
                }
                *active = false;
            }
        }
    }
}

fn midi_group(channel: u8, note: u8) -> f32 {
    f32::from(u16::from(channel) * 128 + u16::from(note) + 1)
}

fn prepare_hosted_midi_backend(sample_rate: u32) -> Result<ScalarBackend, String> {
    let synths = [
        compiler::RustelMidiSynth::Sine,
        compiler::RustelMidiSynth::Triangle,
        compiler::RustelMidiSynth::Square,
        compiler::RustelMidiSynth::Sawtooth,
        compiler::RustelMidiSynth::Supersaw,
        compiler::RustelMidiSynth::Pulse,
        compiler::RustelMidiSynth::Sbd,
        compiler::RustelMidiSynth::WhiteNoise,
        compiler::RustelMidiSynth::PinkNoise,
        compiler::RustelMidiSynth::BrownNoise,
        compiler::RustelMidiSynth::Crackle,
        compiler::RustelMidiSynth::ByteBeat,
        compiler::RustelMidiSynth::ZzFx,
        compiler::RustelMidiSynth::One,
    ];
    let mut templates = Vec::with_capacity(64);
    for index in 0..64 {
        let synth = synths[index % synths.len()];
        let mut event = OnsetEvent::new(0, 440.0, 0.4, 1.0);
        apply_rustel_midi_synth(&mut event, synth);
        templates.push(event);
    }
    let mut backend = ScalarBackend::prepared(sample_rate, 64)?;
    backend.prepare_finite_playback(&templates)?;
    Ok(backend)
}

fn apply_rustel_midi_synth(event: &mut OnsetEvent, synth: compiler::RustelMidiSynth) {
    match synth {
        compiler::RustelMidiSynth::Sine => event.controls.waveform = Waveform::Sine,
        compiler::RustelMidiSynth::Triangle => event.controls.waveform = Waveform::Triangle,
        compiler::RustelMidiSynth::Square => event.controls.waveform = Waveform::Square,
        compiler::RustelMidiSynth::Sawtooth => event.controls.waveform = Waveform::Sawtooth,
        compiler::RustelMidiSynth::Supersaw => {
            event.synth = Some(SynthSource::Supersaw {
                voices: 7.0,
                freqspread: 0.18,
                panspread: 0.6,
            });
        }
        compiler::RustelMidiSynth::Pulse => {
            event.synth = Some(SynthSource::Pulse {
                pulsewidth: 0.5,
                width_lfo: None,
            });
        }
        compiler::RustelMidiSynth::Sbd => {
            event.synth = Some(SynthSource::Sbd {
                decay_secs: 0.5,
                pdecay_secs: 0.5,
                penv_semitones: 36.0,
                stop_secs: 0.5,
            });
        }
        compiler::RustelMidiSynth::WhiteNoise => {
            event.synth = Some(SynthSource::Noise {
                kind: 0,
                density: 0.02,
            });
        }
        compiler::RustelMidiSynth::PinkNoise => {
            event.synth = Some(SynthSource::Noise {
                kind: 1,
                density: 0.02,
            });
        }
        compiler::RustelMidiSynth::BrownNoise => {
            event.synth = Some(SynthSource::Noise {
                kind: 2,
                density: 0.02,
            });
        }
        compiler::RustelMidiSynth::Crackle => {
            event.synth = Some(SynthSource::Noise {
                kind: 3,
                density: 0.02,
            });
        }
        compiler::RustelMidiSynth::ByteBeat => {
            event.synth = Some(SynthSource::ByteBeat {
                expression: 0,
                program: None,
                start_offset: None,
            });
        }
        compiler::RustelMidiSynth::ZzFx => {
            event.synth = Some(SynthSource::ZzFx {
                params: ZzfxParams::default(),
            });
        }
        compiler::RustelMidiSynth::One => event.synth = Some(SynthSource::One),
    }
}

fn queue_midi_note(
    backend: &mut Option<ScalarBackend>,
    channel: u8,
    note: u8,
    velocity: f32,
    frame: u64,
    style: (Waveform, Envelope),
    synth: Option<compiler::RustelMidiSynth>,
) -> bool {
    let Some(backend) = backend else {
        return false;
    };
    let frequency = 440.0 * 2.0_f32.powf((f32::from(note) - 69.0) / 12.0);
    let mut event = OnsetEvent::new(frame, frequency, velocity * 0.4, f32::INFINITY)
        .with_cut(Some(midi_group(channel, note)));
    event.controls.envelope = style.1;
    match synth {
        Some(synth) => apply_rustel_midi_synth(&mut event, synth),
        None => event.controls.waveform = style.0,
    }
    let event = event.into_prepared();
    backend.try_note_prepared(event)
}

fn queue_midi_note_from_template(
    backend: &mut Option<ScalarBackend>,
    channel: u8,
    note: u8,
    velocity: f32,
    frame: u64,
    mut template: OnsetEvent<CompactKabelControls>,
) -> bool {
    let Some(backend) = backend else {
        return false;
    };
    template.onset_frame = frame;
    template.freq_hz = 440.0 * 2.0_f32.powf((f32::from(note) - 69.0) / 12.0);
    template.gain = velocity * 0.4;
    template.duration_secs = f32::INFINITY;
    template.cut = Some(midi_group(channel, note));
    if let Some(graph) = &mut template.controls.kabel {
        graph.start_secs = 0.0;
        graph.gate_end_secs = f64::INFINITY;
        graph.end_secs = f64::INFINITY;
    }
    backend.try_note_prepared(template)
}

fn queue_midi_release(
    backend: &mut Option<ScalarBackend>,
    channel: u8,
    note: u8,
    frame: u64,
) -> bool {
    let Some(backend) = backend else {
        return false;
    };
    let mut event =
        OnsetEvent::new(frame, 0.0, 0.0, 0.01).with_cut(Some(midi_group(channel, note)));
    event.controls.choke_only = true;
    backend.try_note_prepared(event.into_prepared())
}

#[cfg(test)]
mod midi_tests {
    use super::*;

    #[test]
    fn midi_note_on_sounds_and_note_off_releases_the_matching_note() {
        let mut backend = Some(ScalarBackend::prepared(48_000, 64).expect("prepared backend"));
        assert!(queue_midi_note(
            &mut backend,
            0,
            69,
            1.0,
            0,
            (Waveform::Sine, Envelope::default()),
            None,
        ));

        let mut pcm = [0.0_f32; 128];
        backend
            .as_mut()
            .expect("MIDI backend")
            .process_block(&mut pcm, 64);
        let held_peak = pcm
            .iter()
            .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
        assert!(held_peak > 0.001, "MIDI note-on should produce audio");

        assert!(queue_midi_release(&mut backend, 0, 69, 64));
        let mut released_peak = held_peak;
        for _ in 0..12 {
            backend
                .as_mut()
                .expect("MIDI backend")
                .process_block(&mut pcm, 64);
            released_peak = pcm
                .iter()
                .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
        }
        assert!(
            released_peak < held_peak * 0.01,
            "MIDI note-off should release the Rustel voice"
        );
    }

    #[test]
    fn host_input_template_plays_and_releases_a_rustel_voice() {
        let mut backend = Some(ScalarBackend::prepared(48_000, 64).expect("prepared backend"));
        let template = OnsetEvent::new(0, 440.0, 0.4, 1.0);
        backend
            .as_mut()
            .expect("MIDI backend")
            .prepare_finite_playback(&[template.clone()])
            .expect("prepare host MIDI template");
        let template = template.into_prepared();
        assert!(queue_midi_note_from_template(
            &mut backend,
            2,
            60,
            1.0,
            0,
            template,
        ));
        let mut pcm = [0.0_f32; 128];
        backend
            .as_mut()
            .expect("MIDI backend")
            .process_block(&mut pcm, 64);
        let peak = pcm
            .iter()
            .fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
        assert!(peak > 0.001, "host MIDI note should produce audio");
        assert!(queue_midi_release(&mut backend, 2, 60, 64));
    }

    #[test]
    fn midi_note_groups_are_unique_per_channel_and_key() {
        assert_ne!(midi_group(0, 60), midi_group(0, 61));
        assert_ne!(midi_group(0, 60), midi_group(1, 60));
    }

    #[test]
    fn midi_note_on_keeps_its_sample_offset() {
        let mut backend = Some(ScalarBackend::prepared(48_000, 64).expect("prepared backend"));
        assert!(queue_midi_note(
            &mut backend,
            0,
            69,
            1.0,
            32,
            (Waveform::Sine, Envelope::default()),
            None,
        ));
        let mut pcm = [0.0_f32; 128];
        backend
            .as_mut()
            .expect("MIDI backend")
            .process_block(&mut pcm, 64);
        assert!(pcm[..64].iter().all(|sample| *sample == 0.0));
        assert!(pcm[64..].iter().any(|sample| sample.abs() > 0.001));
    }

    #[test]
    fn hosted_midi_can_drive_builtin_rustel_synth_sources() {
        for synth in [
            compiler::RustelMidiSynth::Triangle,
            compiler::RustelMidiSynth::Square,
            compiler::RustelMidiSynth::Sawtooth,
            compiler::RustelMidiSynth::Supersaw,
            compiler::RustelMidiSynth::Pulse,
            compiler::RustelMidiSynth::Sbd,
            compiler::RustelMidiSynth::WhiteNoise,
            compiler::RustelMidiSynth::PinkNoise,
            compiler::RustelMidiSynth::BrownNoise,
            compiler::RustelMidiSynth::ByteBeat,
            compiler::RustelMidiSynth::ZzFx,
            compiler::RustelMidiSynth::One,
        ] {
            let mut backend =
                Some(prepare_hosted_midi_backend(48_000).expect("prepared hosted backend"));
            assert!(
                queue_midi_note(
                    &mut backend,
                    0,
                    60,
                    0.8,
                    0,
                    (Waveform::Sine, Envelope::default()),
                    Some(synth),
                ),
                "{synth:?} should accept MIDI notes"
            );
            let mut pcm = [0.0_f32; 128];
            let mut peak = 0.0_f32;
            for _ in 0..8 {
                backend
                    .as_mut()
                    .expect("MIDI backend")
                    .process_block(&mut pcm, 64);
                peak = pcm.iter().fold(peak, |peak, sample| peak.max(sample.abs()));
            }
            assert!(
                pcm.iter().all(|sample| sample.is_finite()),
                "{synth:?} should produce finite audio"
            );
            assert!(
                peak > 0.000001,
                "{synth:?} should produce audio, peak={peak}"
            );
        }
    }

    #[test]
    fn releasing_one_midi_key_does_not_stop_another() {
        let mut backend = Some(ScalarBackend::prepared(48_000, 64).expect("prepared backend"));
        let style = (Waveform::Sine, Envelope::default());
        assert!(queue_midi_note(&mut backend, 0, 60, 1.0, 0, style, None));
        assert!(queue_midi_note(&mut backend, 0, 67, 1.0, 0, style, None));

        let mut pcm = [0.0_f32; 128];
        backend
            .as_mut()
            .expect("MIDI backend")
            .process_block(&mut pcm, 64);
        assert!(queue_midi_release(&mut backend, 0, 60, 64));
        for _ in 0..12 {
            backend
                .as_mut()
                .expect("MIDI backend")
                .process_block(&mut pcm, 64);
        }
        assert!(
            pcm.iter().any(|sample| sample.abs() > 0.001),
            "the second note should remain held"
        );
    }

    #[test]
    fn free_running_midi_routes_note_on_and_off_to_a_hosted_vsti() {
        let received = Arc::new(Mutex::new(Vec::new()));
        let capture = Arc::clone(&received);
        let mut processor: LiveVstiProcessor = Box::new(move |command| {
            match command {
                LiveVstiCommand::NoteOn {
                    channel,
                    note,
                    velocity,
                    frame_offset,
                } => capture
                    .lock()
                    .push((true, channel, note, velocity, frame_offset)),
                LiveVstiCommand::NoteOff {
                    channel,
                    note,
                    frame_offset,
                } => capture
                    .lock()
                    .push((false, channel, note, 0.0, frame_offset)),
                _ => {}
            }
            true
        });
        let mut backend = None;
        let style = (Waveform::Sine, Envelope::default());

        assert!(route_live_midi_event(
            LiveMidiEvent::NoteOn {
                channel: 2,
                note: 64,
                velocity: 0.75,
            },
            true,
            0,
            3,
            &mut backend,
            Some(&mut processor),
            None,
            style,
            RustelMidiSynth::Sine,
            None,
        ));
        assert!(route_live_midi_event(
            LiveMidiEvent::NoteOff {
                channel: 2,
                note: 64,
            },
            true,
            64,
            4,
            &mut backend,
            Some(&mut processor),
            None,
            style,
            RustelMidiSynth::Sine,
            None,
        ));
        assert_eq!(
            *received.lock(),
            vec![(true, 2, 64, 0.75, 3), (false, 2, 64, 0.0, 4)]
        );
    }
}

fn rendered_frame_at(beat: f64, period_beats: f64, phrase_frames: usize) -> usize {
    let local_beat = beat.rem_euclid(period_beats);
    (((local_beat / period_beats) * phrase_frames as f64).floor() as usize)
        .min(phrase_frames.saturating_sub(1))
}

fn should_emit_midi_events(last_frame: &mut Option<usize>, source_frame: usize) -> bool {
    if *last_frame == Some(source_frame) {
        return false;
    }
    *last_frame = Some(source_frame);
    true
}

fn admit(
    plan: &mut PreparedPlan,
    begin: f64,
    end: f64,
    beats_per_frame: f64,
    frame: u64,
    bpm: f64,
    refused: &AtomicU64,
) {
    let period = plan.period_beats;
    let mut base = (begin / period).floor() * period;
    while base < end {
        let local_begin = (begin - base).max(0.0);
        let index = plan.notes.partition_point(|note| note.beat < local_begin);
        for note in &plan.notes[index..] {
            let beat = base + note.beat;
            if beat >= end {
                break;
            }
            if beat < begin || beat < 0.0 {
                continue;
            }
            let mut event = note.event;
            event.onset_frame = frame + ((beat - begin) / beats_per_frame).ceil() as u64;
            event.onset_lead = 0.0;
            event.duration_secs = (note.duration_beats * 60.0 / bpm) as f32;
            if !plan.backend.try_note_prepared(event) {
                refused.fetch_add(1, Ordering::Relaxed);
            }
        }
        base += period;
    }
}

#[cfg(test)]
mod rendered_phrase_tests {
    use super::{rendered_frame_at, should_emit_midi_events};

    #[test]
    fn rendered_phrase_wraps_at_cycle_boundary_and_handles_seek() {
        assert_eq!(rendered_frame_at(0.0, 4.0, 400), 0);
        assert_eq!(rendered_frame_at(2.0, 4.0, 400), 200);
        assert_eq!(rendered_frame_at(4.0, 4.0, 400), 0);
        assert_eq!(rendered_frame_at(5.0, 4.0, 400), 100);
        assert_eq!(rendered_frame_at(-1.0, 4.0, 400), 300);
    }

    #[test]
    fn hosted_midi_events_only_fire_once_per_source_frame_and_repeat_after_wrap() {
        let mut last_frame = None;
        assert!(should_emit_midi_events(&mut last_frame, 10));
        assert!(!should_emit_midi_events(&mut last_frame, 10));
        assert!(should_emit_midi_events(&mut last_frame, 11));
        assert!(should_emit_midi_events(&mut last_frame, 0));
    }
}

#[cfg(test)]
mod startup_scan_tests {
    use super::{Shared, VstPluginEntry};
    use std::{path::PathBuf, sync::atomic::Ordering};

    #[test]
    fn plugin_startup_requests_a_vst_scan() {
        let shared = Shared::new();
        assert!(shared.scan_vst_plugins.load(Ordering::Acquire));
        assert!(
            shared
                .vst_plugins_message
                .lock()
                .contains("Loading saved VST3 scan results")
        );
    }

    #[test]
    fn explicit_repair_requests_a_fresh_vst_scan() {
        let shared = Shared::new();
        shared.scan_vst_plugins.store(false, Ordering::Release);
        shared.request_vst_repair();

        assert!(shared.scan_vst_plugins.load(Ordering::Acquire));
        assert!(shared.repair_vst_plugins.load(Ordering::Acquire));
        assert!(
            shared
                .vst_plugins_message
                .lock()
                .contains("successful scans will be reused")
        );
    }

    #[test]
    fn targeted_rescan_queues_only_the_selected_bundle() {
        let shared = Shared::new();
        shared.scan_vst_plugins.store(false, Ordering::Release);
        let plugin = VstPluginEntry {
            key: "fixture".into(),
            name: "Fixture Instrument".into(),
            bundle: PathBuf::from("plugins/fixture.vst3"),
            vendor: "Fixture".into(),
            categories: "Instrument|Synth".into(),
            instrument: true,
            display_label: String::new(),
            midi_source: false,
            order: 0,
            scan_ready: true,
            scan_succeeded: true,
            scan_error: None,
        };

        shared.request_vst_bundle_rescan(&plugin);

        assert!(shared.scan_vst_plugins.load(Ordering::Acquire));
        assert!(!shared.repair_vst_plugins.load(Ordering::Acquire));
        assert_eq!(
            *shared.vst_bundle_rescan_request.lock(),
            Some(plugin.bundle)
        );
        assert!(shared.vst_plugins_message.lock().contains("only"));
    }
}

#[cfg(test)]
mod vst_entry_repair_tests {
    use super::{VstPluginEntry, reconcile_vst_entries};
    use crate::vst_catalog::VstCatalog;
    use std::{fs, path::PathBuf};

    #[test]
    fn repair_drops_missing_paths_and_prefers_the_loaded_duplicate() {
        let root =
            std::env::temp_dir().join(format!("rustel-vst-index-repair-{}", std::process::id()));
        let broken = root.join("old-copy.vst3");
        let working = root.join("current-copy.vst3");
        let missing = root.join("deleted-copy.vst3");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&broken).expect("create old bundle");
        fs::create_dir_all(&working).expect("create current bundle");

        let entry =
            |bundle: PathBuf, scan_ready: bool, scan_error: Option<String>| VstPluginEntry {
                key: "same-class-id".into(),
                name: "Logo MIDI".into(),
                bundle,
                vendor: "Dexter U.S.".into(),
                categories: "Fx|MIDI".into(),
                instrument: false,
                display_label: String::new(),
                midi_source: true,
                order: 0,
                scan_ready,
                scan_succeeded: scan_error.is_none(),
                scan_error,
            };
        let (repaired, stats) = reconcile_vst_entries(vec![
            entry(broken, false, Some("stale copy".into())),
            entry(working.clone(), true, None),
            entry(missing, false, Some("bundle missing".into())),
        ]);

        assert_eq!(stats.duplicates, 1);
        assert_eq!(stats.missing, 1);
        assert_eq!(repaired.len(), 1);
        assert_eq!(repaired[0].bundle, working);
        assert!(repaired[0].midi_source);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn same_class_id_in_distinct_bundles_keeps_two_index_entries() {
        let root =
            std::env::temp_dir().join(format!("rustel-vst-duplicate-id-{}", std::process::id()));
        let first_bundle = root.join("first-copy.vst3");
        let second_bundle = root.join("second-copy.vst3");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&first_bundle).expect("create first bundle");
        fs::create_dir_all(&second_bundle).expect("create second bundle");
        let entry = |bundle: PathBuf| {
            let key = VstCatalog::plugin_identity_key("same-class-id", &bundle);
            VstPluginEntry {
                key,
                name: "Duplicate Name".into(),
                bundle,
                vendor: "Vendor".into(),
                categories: "Instrument|Synth".into(),
                instrument: true,
                display_label: String::new(),
                midi_source: false,
                order: 0,
                scan_ready: true,
                scan_succeeded: true,
                scan_error: None,
            }
        };

        let (plugins, stats) = reconcile_vst_entries(vec![
            entry(first_bundle.clone()),
            entry(second_bundle.clone()),
        ]);

        assert_eq!(stats.duplicates, 0);
        assert_eq!(plugins.len(), 2);
        assert_ne!(plugins[0].key, plugins[1].key);
        assert_ne!(plugins[0].bundle, plugins[1].bundle);
        let _ = fs::remove_dir_all(root);
    }
}

fn worker(shared: Arc<Shared>, params: Arc<RustelParams>) {
    let mut last_request = u64::MAX;
    let mut last_key = (
        0,
        0,
        0,
        0_u64,
        false,
        String::new(),
        String::new(),
        String::new(),
    );
    let mut last_applied = String::new();
    let mut parameter_lookup = None;
    while !shared.shutdown.load(Ordering::Acquire) {
        while shared.retired.pop().is_some() {}
        if shared.scan_vst_plugins.swap(false, Ordering::AcqRel) {
            let rescan_bundle = shared.vst_bundle_rescan_request.lock().take();
            let repair = if rescan_bundle.is_some() {
                shared.repair_vst_plugins.store(false, Ordering::Release);
                false
            } else {
                shared.repair_vst_plugins.swap(false, Ordering::AcqRel)
            };
            let missing_before = if repair {
                shared
                    .vst_plugins
                    .lock()
                    .iter()
                    .filter(|plugin| !plugin.bundle.exists())
                    .count()
            } else {
                0
            };
            *shared.status.lock() = if repair {
                "Refreshing plugin folders and retrying only new or failed bundles…".into()
            } else if let Some(bundle) = &rescan_bundle {
                format!(
                    "Rescanning {} only…",
                    bundle.file_stem().unwrap_or_default().to_string_lossy()
                )
            } else {
                "Scanning standard VST3 folders and any added folders…".into()
            };
            let folders = params.vst3_folders.lock().clone();
            let scan = if let Some(bundle) = &rescan_bundle {
                crate::portable_vst::rescan_bundle(&folders, bundle, &shared.shutdown)
            } else if repair {
                crate::portable_vst::repair_scan(&folders, &shared.shutdown)
            } else {
                crate::portable_vst::configure(&folders, &shared.shutdown)
            };
            match scan {
                Ok(()) => {
                    let (catalog, catalog_warning) = match VstCatalog::load() {
                        Ok(catalog) => (catalog, None),
                        Err(error) => (VstCatalog::default(), Some(error)),
                    };
                    *shared.vst_blacklisted_bundles.lock() = catalog.blacklisted_bundles();
                    let mut identity_mappings = Vec::new();
                    let entries = rustel_runtime::vst::host()
                        .plugins()
                        .into_iter()
                        .enumerate()
                        .map(|(index, plugin)| {
                            let (scan_ready, scan_error) = match &plugin.status {
                                rustel_vst_host::Status::Ready => (true, None),
                                rustel_vst_host::Status::Failed(error) => {
                                    (false, Some(error.clone()))
                                }
                                rustel_vst_host::Status::Found
                                | rustel_vst_host::Status::Loading => (false, None),
                            };
                            let scan_succeeded = match &plugin.status {
                                rustel_vst_host::Status::Ready => true,
                                rustel_vst_host::Status::Failed(_) => false,
                                rustel_vst_host::Status::Found
                                | rustel_vst_host::Status::Loading => !plugin.class_id.is_empty(),
                            };
                            let legacy_key = VstCatalog::legacy_plugin_key(
                                &plugin.class_id,
                                &plugin.vendor,
                                &plugin.name,
                                &plugin.categories,
                            );
                            let key = VstCatalog::plugin_identity_key(&legacy_key, &plugin.bundle);
                            identity_mappings.push((legacy_key.clone(), key.clone()));
                            let preference = catalog.preference_for_plugin(
                                &key,
                                &legacy_key,
                                index as u64 * 1024,
                            );
                            VstPluginEntry {
                                key,
                                name: plugin.name,
                                bundle: plugin.bundle,
                                vendor: plugin.vendor,
                                categories: plugin.categories,
                                instrument: plugin.instrument,
                                display_label: preference.label,
                                midi_source: preference.midi_source,
                                order: preference.order,
                                scan_ready,
                                scan_succeeded,
                                scan_error,
                            }
                        })
                        .collect::<Vec<_>>();
                    let index_migration_warning =
                        VstCatalog::migrate_user_index_memberships(&identity_mappings).err();
                    let (plugins, repair_stats) = reconcile_vst_entries(entries);
                    *shared.vst_sort.lock() = catalog.sort;
                    let mut messages = Vec::new();
                    if let Some(bundle) = &rescan_bundle {
                        messages.push(format!(
                            "Fresh scan complete for {}. Other plugin scan results were reused.",
                            bundle.file_stem().unwrap_or_default().to_string_lossy()
                        ));
                    } else if repair {
                        let hidden_missing = missing_before + repair_stats.missing;
                        messages.push(if repair_stats.duplicates == 0 && hidden_missing == 0 {
                            "Repair complete: refreshed plugin folders and retried only new or failed bundles. Successful scan results and MIDI tags were preserved.".into()
                        } else {
                            format!(
                                "Repair complete: hid {hidden_missing} missing bundle path(s), removed {} duplicate scan entries, retried only new or failed bundles, and preserved successful scan results, MIDI tags, and files.",
                                repair_stats.duplicates
                            )
                        });
                    } else if repair_stats.duplicates > 0 || repair_stats.missing > 0 {
                        messages.push(format!(
                            "Plugin list cleanup: hid {} missing bundle path(s) and removed {} duplicate scan entries.",
                            repair_stats.missing, repair_stats.duplicates
                        ));
                    }
                    if let Some(warning) = catalog_warning {
                        messages.push(warning);
                    }
                    if let Some(warning) = index_migration_warning {
                        messages.push(format!(
                            "Could not migrate saved plugin index entries: {warning}"
                        ));
                    }
                    if plugins.is_empty() {
                        messages.push(
                            "No VST3 plugins found in the standard or selected folders.".into(),
                        );
                    }
                    *shared.vst_plugins_message.lock() = messages.join(" ");
                    *shared.vst_plugins.lock() = plugins;
                    *shared.status.lock() = if repair {
                        "VST3 plugin index repair finished.".into()
                    } else if rescan_bundle.is_some() {
                        "VST3 plugin rescan finished.".into()
                    } else {
                        "VST3 plugin scan finished.".into()
                    };
                }
                Err(error) => {
                    *shared.vst_plugins_message.lock() = error.clone();
                    *shared.status.lock() = error;
                }
            }
        }
        refresh_vst_parameter_lookup(&shared, &mut parameter_lookup);
        service_vst_preview_requests(&shared);
        let request = shared.requested.load(Ordering::Acquire);
        let sample_rate = shared.sample_rate.load(Ordering::Acquire);
        let bpm = f64::from_bits(shared.bpm.load(Ordering::Relaxed));
        let cycles = params.cycles.value();
        let beats = params.beats_per_cycle.value();
        let allow_csound = params.allow_csound.value();
        let orchestra_root = params.csound_orchestra_root.lock().clone();
        let vst3_folders = params.vst3_folders.lock().clone();
        let selected_language =
            crate::score_files::ScoreLanguage::from_id(&params.score_language.lock());
        let applied_language =
            crate::score_files::ScoreLanguage::from_id(&params.applied_language.lock());
        let mut key = (
            sample_rate,
            cycles,
            beats,
            (bpm * 100.0).round() as u64,
            allow_csound,
            orchestra_root.clone(),
            vst3_folders.clone(),
            applied_language.id().to_owned(),
        );
        let applied = params.applied.lock().clone();
        if sample_rate != 0
            && (request != last_request || key != last_key || applied != last_applied)
        {
            let explicit = request != last_request && last_request != u64::MAX;
            let source = if explicit {
                params.draft.lock().clone()
            } else {
                applied.clone()
            };
            let language = if explicit {
                selected_language
            } else {
                applied_language
            };
            *shared.status.lock() = if allow_csound {
                "Preparing score and rendering trusted Csound phrase…".into()
            } else {
                "Preparing score…".into()
            };
            let result = compiler::compile_with_language(
                &source,
                language.runtime_language(),
                sample_rate,
                bpm,
                cycles,
                beats,
                allow_csound,
                &orchestra_root,
                &vst3_folders,
                &shared.shutdown,
            );
            match result {
                Ok(plan) => {
                    let count = plan.notes.len();
                    let diagnostics = plan.diagnostics.clone();
                    let rendered_source = plan.rendered_source;
                    let rendered_bpm = plan.rendered_bpm;
                    let vst_editors = plan.vst_editors.clone();
                    // Only the worker publishes plans. Removing an obsolete,
                    // unconsumed plan here frees it away from the audio thread.
                    let _ = shared.ready.pop();
                    match shared.ready.push(plan) {
                        Ok(()) => {
                            for old in
                                std::mem::replace(&mut *shared.vst_editors.lock(), vst_editors)
                            {
                                old.dispose();
                            }
                            *params.applied.lock() = source.clone();
                            if explicit {
                                *params.applied_language.lock() = language.id().to_owned();
                                key.7 = language.id().to_owned();
                            }
                            last_applied = source;
                            *shared.status.lock() = if let Some(rendered_source) = rendered_source
                                && diagnostics.is_empty()
                            {
                                format!(
                                    "Ready · {rendered_source} · {cycles}-cycle repeat · {:.1} BPM",
                                    rendered_bpm
                                )
                            } else if let Some(rendered_source) = rendered_source {
                                format!(
                                    "Ready · {rendered_source} · {cycles}-cycle repeat\n{diagnostics}"
                                )
                            } else if diagnostics.is_empty() {
                                format!("Ready · {count} notes · {cycles}-cycle repeating phrase")
                            } else {
                                format!("Ready · {count} notes\n{diagnostics}")
                            };
                        }
                        Err(_) => {
                            *shared.status.lock() = "Could not publish the prepared score.".into();
                        }
                    }
                }
                Err(error) => {
                    last_applied = applied;
                    *shared.status.lock() =
                        format!("Score refused. Last good phrase kept.\n{error}");
                }
            }
            last_request = request;
            last_key = key;
        }
        thread::sleep(Duration::from_millis(20));
    }
    while shared.retired.pop().is_some() {}
}

fn refresh_vst_parameter_lookup(shared: &Shared, active_plugin: &mut Option<String>) {
    if let Some(plugin) = shared.vst_parameter_request.lock().take() {
        *active_plugin = Some(plugin);
    }
    let Some(name) = active_plugin.clone() else {
        return;
    };

    match rustel_runtime::vst::host().resolve(&name, false) {
        rustel_runtime::vst::Resolved::Ready(_, plugin) => {
            let parameters = plugin
                .params()
                .iter()
                .map(|parameter| VstParameterChoice {
                    key: parameter.key.clone(),
                    name: parameter.name.clone(),
                    group: parameter.group.clone(),
                    default_value: if parameter.default.is_finite() {
                        parameter.default.clamp(0.0, 1.0)
                    } else {
                        0.5
                    },
                    default_shown: parameter.default_shown(),
                })
                .collect();
            *shared.vst_parameter_state.lock() = VstParameterState {
                plugin: name,
                loading: false,
                ready: true,
                parameters,
                error: None,
            };
            *active_plugin = None;
        }
        rustel_runtime::vst::Resolved::Pending => {}
        rustel_runtime::vst::Resolved::Missing => {
            set_vst_parameter_error(shared, &name, "Plugin was not found in the VST3 scan.");
            *active_plugin = None;
        }
        rustel_runtime::vst::Resolved::Failed(error) => {
            set_vst_parameter_error(
                shared,
                &name,
                &format!("Could not inspect the plugin: {error}"),
            );
            *active_plugin = None;
        }
    }
}

fn set_vst_parameter_error(shared: &Shared, plugin: &str, error: &str) {
    *shared.vst_parameter_state.lock() = VstParameterState {
        plugin: plugin.to_owned(),
        loading: false,
        ready: true,
        parameters: Vec::new(),
        error: Some(error.to_owned()),
    };
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
