//! Compile an explicit repeating phrase away from the audio callback.
use rustel_engine::{
    ScoreImportAccess, Session, SessionConfig,
    audio::{
        CompactKabelControls, EFFECT_CHAIN, InsertNote, InsertParam, InsertSlot, OnsetEvent,
        OrbitInsert, ScalarBackend,
    },
};
use rustel_runtime::Language;
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

pub const MAX_EVENTS: usize = 16_384;

pub struct PreparedNote {
    pub beat: f64,
    pub duration_beats: f64,
    pub event: OnsetEvent<CompactKabelControls>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreparedMidiEvent {
    pub frame: i64,
    pub channel: u8,
    pub note: u8,
    pub velocity: f32,
    pub is_note_on: bool,
}

pub enum LiveVstiCommand<'a> {
    NoteOn {
        channel: u8,
        note: u8,
        velocity: f32,
        frame_offset: u32,
    },
    NoteOff {
        channel: u8,
        note: u8,
        frame_offset: u32,
    },
    Submit {
        left: &'a mut [f32],
        right: &'a mut [f32],
        beats: f64,
        tempo: f32,
    },
    Collect {
        left: &'a mut [f32],
        right: &'a mut [f32],
    },
    Reset,
}

pub type LiveVstiProcessor = Box<dyn for<'a> FnMut(LiveVstiCommand<'a>) -> bool + Send>;

pub enum LiveCsoundCommand<'a> {
    NoteOn {
        event: crate::live_midi::LiveMidiEvent,
        frame_offset: u32,
    },
    NoteOff {
        event: crate::live_midi::LiveMidiEvent,
        frame_offset: u32,
    },
    Render {
        left: &'a mut [f32],
        right: &'a mut [f32],
    },
    Reset,
}

pub type LiveCsoundProcessor = Box<dyn for<'a> FnMut(LiveCsoundCommand<'a>) -> bool + Send>;

pub struct PreparedPlan {
    pub backend: ScalarBackend,
    pub notes: Vec<PreparedNote>,
    pub rendered_phrase: Option<Vec<f32>>,
    pub midi_output_events: Vec<PreparedMidiEvent>,
    pub hosted_midi_synth: RustelMidiSynth,
    pub host_midi_input: bool,
    pub host_midi_backend: Option<ScalarBackend>,
    pub host_midi_templates: Option<Vec<Option<OnsetEvent<CompactKabelControls>>>>,
    pub requires_csound: bool,
    pub rendered_source: Option<&'static str>,
    pub live_midi_plugin: Option<String>,
    pub live_vsti: Option<LiveVstiProcessor>,
    pub live_csound: Option<LiveCsoundProcessor>,
    pub live_audio_effects: Option<LiveAudioEffects>,
    pub vst_editors: Vec<rustel_vst_host::PluginEditor>,
    pub period_beats: f64,
    pub rendered_bpm: f64,
    pub sample_rate: u32,
    pub diagnostics: String,
}

const MAX_RENDERED_PHRASE_BYTES: usize = 128 * 1024 * 1024;
static MIDI_TARGET_CHAIN: AtomicU64 = AtomicU64::new(u64::MAX / 2);

pub struct LiveAudioEffects {
    chain: u64,
    inserts: Vec<Box<dyn OrbitInsert>>,
}

impl LiveAudioEffects {
    pub fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        for insert in &mut self.inserts {
            insert.process(left, right);
        }
    }
}

impl Drop for LiveAudioEffects {
    fn drop(&mut self) {
        rustel_runtime::vst::host().keep(
            self.chain,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            vec![self.chain],
        );
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct MidiTargetEffect {
    plugin: String,
    #[serde(default)]
    parameters: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RustelMidiSynth {
    #[default]
    Sine,
    Triangle,
    Square,
    Sawtooth,
    Supersaw,
    Pulse,
    Sbd,
    WhiteNoise,
    PinkNoise,
    BrownNoise,
    Crackle,
    ByteBeat,
    ZzFx,
    One,
}

impl RustelMidiSynth {
    fn parse(name: &str) -> Result<Self, String> {
        match name.trim().to_ascii_lowercase().as_str() {
            "sine" => Ok(Self::Sine),
            "triangle" => Ok(Self::Triangle),
            "square" => Ok(Self::Square),
            "saw" | "sawtooth" => Ok(Self::Sawtooth),
            "supersaw" => Ok(Self::Supersaw),
            "pulse" => Ok(Self::Pulse),
            "sbd" => Ok(Self::Sbd),
            "white" | "whitenoise" => Ok(Self::WhiteNoise),
            "pink" | "pinknoise" => Ok(Self::PinkNoise),
            "brown" | "brownnoise" => Ok(Self::BrownNoise),
            "crackle" => Ok(Self::Crackle),
            "bytebeat" => Ok(Self::ByteBeat),
            "zzfx" => Ok(Self::ZzFx),
            "one" => Ok(Self::One),
            _ => Err(format!(
                "Unknown Rustel MIDI synth '{name}'. Use sine, triangle, square, sawtooth, supersaw, pulse, sbd, white, pink, brown, crackle, bytebeat, zzfx, or one."
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HostedMidiTarget {
    Rustel(RustelMidiSynth),
    Vsti(String),
    Csound(String),
    Sample(String),
    Wavetable(String),
    Graph(String),
}

struct MidiTargetNote {
    start: usize,
    length: u32,
    pitch: u8,
    velocity: f32,
}

fn midi_target(source: &str) -> Result<Option<HostedMidiTarget>, String> {
    let mut target = None;
    for line in source.lines() {
        let Some(value) = line.trim().strip_prefix("// MIDI target: ") else {
            continue;
        };
        let (kind, payload) = value
            .trim()
            .split_once(char::is_whitespace)
            .ok_or_else(|| "MIDI target needs a type and a name.".to_owned())?;
        let payload = payload.trim();
        let kind = kind.to_ascii_lowercase();
        let payload = unquote_target_payload(payload);
        if payload.is_empty() {
            return Err("MIDI target is missing its name.".into());
        }
        if payload.chars().any(char::is_control) {
            return Err("MIDI target values cannot contain control characters.".into());
        }
        let parsed = match kind.as_str() {
            "vsti" => HostedMidiTarget::Vsti(payload.to_owned()),
            "csound" => HostedMidiTarget::Csound(payload.to_owned()),
            "rustel" => HostedMidiTarget::Rustel(RustelMidiSynth::parse(payload)?),
            "sample" => HostedMidiTarget::Sample(payload.to_owned()),
            "wavetable" => HostedMidiTarget::Wavetable(payload.to_owned()),
            "graph" if payload.len() <= 16 * 1024 => HostedMidiTarget::Graph(payload.to_owned()),
            "graph" => {
                return Err("KabelSalat MIDI target expressions are limited to 16 KiB.".into());
            }
            _ => {
                return Err(format!(
                    "Unknown MIDI target type '{kind}'. Use rustel, vsti, csound, sample, wavetable, or graph."
                ));
            }
        };
        if target.replace(parsed).is_some() {
            return Err("Score may specify only one MIDI target.".into());
        }
    }
    Ok(target)
}

fn midi_target_effects(source: &str) -> Result<Vec<MidiTargetEffect>, String> {
    let mut effects = Vec::new();
    for line in source.lines() {
        let Some(value) = line.trim().strip_prefix("// MIDI effect: ") else {
            continue;
        };
        let effect = serde_json::from_str::<MidiTargetEffect>(value)
            .map_err(|error| format!("Could not read a MIDI target effect: {error}"))?;
        if effect.plugin.trim().is_empty() || effect.plugin.chars().any(char::is_control) {
            return Err("MIDI target effects need a valid plugin name.".into());
        }
        effects.push(effect);
    }
    if effects.len() > EFFECT_CHAIN {
        return Err(format!(
            "A MIDI target can have at most {EFFECT_CHAIN} VST3 effects."
        ));
    }
    Ok(effects)
}

fn effect_parameter_assignments(source: &str) -> Result<Vec<(String, f32)>, String> {
    let source = source.trim();
    if source.is_empty() {
        return Ok(Vec::new());
    }
    let source = source
        .strip_prefix('{')
        .and_then(|source| source.strip_suffix('}'))
        .ok_or_else(|| {
            "VST3 effect parameters must use an object such as { \"mix\": 0.5 }.".to_owned()
        })?;
    let mut assignments = Vec::new();
    for entry in source
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        let (name, value) = entry.split_once(':').ok_or_else(|| {
            "Each VST3 effect parameter needs a name and a normalized value.".to_owned()
        })?;
        let name = name.trim().trim_matches(['"', '\'']).trim();
        if name.is_empty() {
            return Err("VST3 effect parameter names cannot be empty.".into());
        }
        let value = value
            .trim()
            .parse::<f32>()
            .ok()
            .filter(|value| value.is_finite() && (0.0..=1.0).contains(value))
            .ok_or_else(|| {
                format!("The value for VST3 effect parameter '{name}' must be between 0 and 1.")
            })?;
        assignments.push((name.to_owned(), value));
    }
    Ok(assignments)
}

fn prepare_midi_target_effects(
    effects: &[MidiTargetEffect],
    sample_rate: u32,
    cancelled: &AtomicBool,
    expose_editors: bool,
) -> Result<(LiveAudioEffects, Vec<rustel_vst_host::PluginEditor>), String> {
    if effects.len() > EFFECT_CHAIN {
        return Err(format!(
            "A MIDI target can have at most {EFFECT_CHAIN} VST3 effects."
        ));
    }
    let chain = MIDI_TARGET_CHAIN.fetch_add(1, Ordering::Relaxed);
    let host = rustel_runtime::vst::host();
    let mut live_effects = LiveAudioEffects {
        chain,
        inserts: Vec::with_capacity(effects.len()),
    };
    let mut editors = Vec::new();
    for (stage, effect) in effects.iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return Err("Score evaluation was cancelled.".into());
        }
        let plugin = match host.resolve(&effect.plugin, true) {
            rustel_runtime::vst::Resolved::Ready(_, plugin) if !plugin.is_instrument() => plugin,
            rustel_runtime::vst::Resolved::Ready(_, _) => {
                return Err(format!(
                    "{} is an instrument; a MIDI target effect must be a VST3 effect.",
                    effect.plugin
                ));
            }
            rustel_runtime::vst::Resolved::Pending => {
                return Err(format!(
                    "{} is still loading; evaluate again.",
                    effect.plugin
                ));
            }
            rustel_runtime::vst::Resolved::Missing => {
                return Err(format!(
                    "No scanned VST3 effect has the name '{}'.",
                    effect.plugin
                ));
            }
            rustel_runtime::vst::Resolved::Failed(reason) => {
                return Err(format!("{} did not load: {reason}", effect.plugin));
            }
        };
        let mut parameters = Vec::new();
        for (name, value) in effect_parameter_assignments(&effect.parameters)? {
            let parameter = plugin
                .params()
                .iter()
                .find(|parameter| {
                    parameter.key.eq_ignore_ascii_case(&name)
                        || parameter.name.eq_ignore_ascii_case(&name)
                })
                .ok_or_else(|| {
                    format!("{} has no VST3 parameter named '{name}'.", effect.plugin)
                })?;
            parameters.push(InsertParam {
                id: parameter.id,
                value,
            });
        }
        let key = host
            .key(&effect.plugin, None, true)
            .map_err(|error| error.to_string())?
            .map(|(key, _)| key)
            .ok_or_else(|| format!("{} is not ready as a VST3 effect.", effect.plugin))?;
        let slot = InsertSlot::effect(chain, stage);
        let mut insert = host
            .insert_interactive(key, sample_rate, slot)
            .ok_or_else(|| format!("Could not prepare VST3 effect {}.", effect.plugin))?;
        for parameter in parameters {
            insert.set_param_now(parameter);
        }
        if expose_editors {
            editors.push(
                host.editor_for(key, sample_rate, slot)
                    .ok_or_else(|| format!("Could not open the editor for {}.", effect.plugin))?,
            );
        }
        live_effects.inserts.push(insert);
    }
    Ok((live_effects, editors))
}

fn process_stereo_effects(audio: &mut [f32], effects: &mut LiveAudioEffects) {
    let mut offset = 0;
    while offset + 1 < audio.len() {
        let frames = ((audio.len() - offset) / 2).min(128);
        let mut left = [0.0; 128];
        let mut right = [0.0; 128];
        for frame in 0..frames {
            left[frame] = audio[offset + frame * 2];
            right[frame] = audio[offset + frame * 2 + 1];
        }
        effects.process(&mut left[..frames], &mut right[..frames]);
        for frame in 0..frames {
            audio[offset + frame * 2] = left[frame];
            audio[offset + frame * 2 + 1] = right[frame];
        }
        offset += frames * 2;
    }
}

fn csound_midi_routes(source: &str) -> Result<Vec<crate::live_csound::MidiTargetRoute>, String> {
    let mut routes = Vec::new();
    let mut channels = std::collections::HashSet::new();
    for line in source.lines() {
        let Some(value) = line.trim().strip_prefix("// MIDI route: ") else {
            continue;
        };
        let value = value.trim().strip_prefix("channel ").ok_or_else(|| {
            "Csound MIDI route must start with 'channel 1' through 'channel 16'.".to_owned()
        })?;
        let (channel, target) = value
            .split_once(char::is_whitespace)
            .ok_or_else(|| "Csound MIDI route needs a channel and instrument.".to_owned())?;
        let channel = channel
            .parse::<u8>()
            .ok()
            .filter(|channel| (1..=16).contains(channel))
            .ok_or_else(|| "Csound MIDI routes must use channels 1 through 16.".to_owned())?;
        let (kind, target) = target
            .trim()
            .split_once(char::is_whitespace)
            .ok_or_else(|| {
                "Csound MIDI route needs the type 'csound' and an instrument name.".to_owned()
            })?;
        if !kind.eq_ignore_ascii_case("csound") {
            return Err(
                "Channel-specific live MIDI routes currently support Csound instruments only."
                    .into(),
            );
        }
        let target = unquote_target_payload(target.trim());
        if target.is_empty()
            || target.chars().any(char::is_control)
            || !target
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(
                "Csound MIDI route names must use letters, digits, and underscores.".into(),
            );
        }
        if !channels.insert(channel) {
            return Err(format!(
                "MIDI channel {channel} has more than one Csound target."
            ));
        }
        routes.push(crate::live_csound::MidiTargetRoute {
            channel: Some(channel),
            target: target.to_owned(),
        });
    }
    Ok(routes)
}

fn live_midi_source(source: &str) -> Result<Option<String>, String> {
    let mut selected = None;
    for line in source.lines() {
        let Some(value) = line.trim().strip_prefix("// LIVE MIDI SOURCE: ") else {
            continue;
        };
        let name = serde_json::from_str::<String>(value.trim())
            .map_err(|_| "The live MIDI source name is invalid.".to_owned())?;
        if name.trim().is_empty() || name.chars().any(char::is_control) {
            return Err("The live MIDI source name is invalid.".into());
        }
        if selected.replace(name).is_some() {
            return Err("A score can contain only one live MIDI source.".into());
        }
    }
    Ok(selected)
}

fn has_host_midi_input(source: &str) -> Result<bool, String> {
    let count = source
        .lines()
        .filter(|line| line.trim() == "// HOST MIDI INPUT")
        .count();
    match count {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err("A score can contain only one DAW MIDI input.".into()),
    }
}

fn unquote_target_payload(payload: &str) -> &str {
    let Some(quote @ ('"' | '\'')) = payload.chars().next() else {
        return payload;
    };
    if payload.ends_with(quote) && payload.len() >= quote.len_utf8() * 2 {
        &payload[quote.len_utf8()..payload.len() - quote.len_utf8()]
    } else {
        payload
    }
}

fn source_uses_csound(source: &str) -> bool {
    let source = source.to_ascii_lowercase();
    [".csound", "loadcsound", "loadorc"]
        .iter()
        .any(|needle| source.contains(needle))
}

fn pair_midi_notes(events: &[PreparedMidiEvent], phrase_frames: usize) -> Vec<MidiTargetNote> {
    let mut open: HashMap<(u8, u8), VecDeque<(i64, f32)>> = HashMap::new();
    let mut notes = Vec::new();
    for event in events {
        let key = (event.channel, event.note);
        if event.is_note_on && event.velocity > 0.0 {
            open.entry(key)
                .or_default()
                .push_back((event.frame.max(0), event.velocity));
        } else if let Some((start, velocity)) = open.get_mut(&key).and_then(VecDeque::pop_front) {
            let start = start.min(phrase_frames as i64) as usize;
            let end = event.frame.max(0).min(phrase_frames as i64) as usize;
            if end > start {
                notes.push(MidiTargetNote {
                    start,
                    length: (end - start).min(u32::MAX as usize) as u32,
                    pitch: event.note,
                    velocity,
                });
            }
        }
    }
    for ((_, pitch), pending) in open {
        for (start, velocity) in pending {
            let start = start.max(0).min(phrase_frames as i64) as usize;
            if start < phrase_frames {
                notes.push(MidiTargetNote {
                    start,
                    length: (phrase_frames - start).min(u32::MAX as usize) as u32,
                    pitch,
                    velocity,
                });
            }
        }
    }
    notes.sort_by_key(|note| note.start);
    notes
}

fn csound_midi_source(
    target_name: &str,
    notes: &[MidiTargetNote],
    phrase_cycles: i32,
    phrase_frames: usize,
) -> Result<String, String> {
    if phrase_cycles < 1 || phrase_frames == 0 {
        return Err("Csound MIDI routing needs a nonempty phrase.".into());
    }
    if notes.is_empty() {
        return Err("The hosted MIDI VST emitted no notes for the Csound target.".into());
    }
    if notes.len() > 1_024 {
        return Err("Csound MIDI routing is limited to 1,024 notes per prepared phrase.".into());
    }
    if target_name.chars().any(char::is_control) {
        return Err("Csound instrument names cannot contain control characters.".into());
    }
    let target_literal = format!(
        "\"{}\"",
        target_name.replace('\\', "\\\\").replace('"', "\\\"")
    );
    let mut patterns = Vec::with_capacity(notes.len());
    for note in notes {
        let start_cycles = note.start as f64 / phrase_frames as f64 * f64::from(phrase_cycles);
        let gate_ratio = note.length as f64 / phrase_frames as f64;
        patterns.push(format!(
            "note({}).csoundm({target_literal}).gain({:.8}).slow({phrase_cycles}).late({start_cycles:.12}).legato({gate_ratio:.12})",
            note.pitch, note.velocity
        ));
    }
    let source = format!("$: stack({})\n", patterns.join(",\n"));
    if source.len() > 128 * 1024 {
        return Err("Generated Csound MIDI score exceeds the 128 KiB limit.".into());
    }
    Ok(source)
}

fn render_midi_to_csound(
    session: &mut Session,
    target_name: &str,
    events: &[PreparedMidiEvent],
    sample_rate: u32,
    bpm: f64,
    phrase_cycles: i32,
    phrase_frames: usize,
    duration_secs: f64,
    cancelled: &AtomicBool,
) -> Result<Vec<f32>, String> {
    let notes = pair_midi_notes(events, phrase_frames);
    let source = csound_midi_source(target_name, &notes, phrase_cycles, phrase_frames)?;
    session
        .evaluate_cancellable(&source, Language::Strudel, cancelled)
        .map_err(|error| format!("Could not prepare Csound MIDI target: {error}"))?;
    let cps = f64::from(phrase_cycles) / duration_secs;
    session.retime(0.0, cps, 0.0);
    let audio = session
        .render_pcm(duration_secs)
        .map_err(|error| format!("Could not render the Csound MIDI target: {error}"))?;
    if audio.is_empty() || audio.len() % 2 != 0 {
        return Err("Csound MIDI target returned invalid stereo audio.".into());
    }
    if audio.len() != phrase_frames.saturating_mul(2) {
        return Err(format!(
            "Csound MIDI target rendered {} frames; expected {phrase_frames} at {sample_rate} Hz and {bpm:.2} BPM.",
            audio.len() / 2
        ));
    }
    Ok(audio)
}

fn rustel_midi_source(
    target: &HostedMidiTarget,
    notes: &[MidiTargetNote],
    phrase_cycles: i32,
    phrase_frames: usize,
) -> Result<String, String> {
    if phrase_cycles < 1 || phrase_frames == 0 {
        return Err("Rustel MIDI routing needs a nonempty phrase.".into());
    }
    if notes.is_empty() {
        return Err("The hosted MIDI VST emitted no notes for the Rustel target.".into());
    }
    if notes.len() > 1_024 {
        return Err("Rustel MIDI routing is limited to 1,024 notes per prepared phrase.".into());
    }

    let mut patterns = Vec::with_capacity(notes.len());
    for note in notes {
        let start_cycles = note.start as f64 / phrase_frames as f64 * f64::from(phrase_cycles);
        let gate_ratio = note.length as f64 / phrase_frames as f64;
        let event = match target {
            HostedMidiTarget::Sample(name) | HostedMidiTarget::Wavetable(name) => {
                format!("note({}).s({})", note.pitch, js_string_literal(name))
            }
            HostedMidiTarget::Graph(expression) => {
                format!("K({expression}).note({})", note.pitch)
            }
            _ => return Err("This MIDI target is not a Rustel sound.".into()),
        };
        patterns.push(format!(
            "{event}.gain({:.8}).slow({phrase_cycles}).late({start_cycles:.12}).legato({gate_ratio:.12})",
            note.velocity
        ));
    }
    let source = format!("$: stack({})\n", patterns.join(",\n"));
    if source.len() > 128 * 1024 {
        return Err("Generated Rustel MIDI score exceeds the 128 KiB limit.".into());
    }
    Ok(source)
}

fn prepare_host_midi_sound(
    target: &HostedMidiTarget,
    sample_rate: u32,
    cancelled: &AtomicBool,
) -> Result<(ScalarBackend, Vec<Option<OnsetEvent<CompactKabelControls>>>), String> {
    let duration_secs = 1.0;
    let sample_pitch_map = matches!(target, HostedMidiTarget::Sample(_));
    let sample_pitch_spacing = (sample_rate as usize / 256).max(1);
    let pitches = if sample_pitch_map {
        (0..=127).collect::<Vec<_>>()
    } else {
        vec![60]
    };
    let target_notes = pitches
        .iter()
        .map(|pitch| MidiTargetNote {
            // Sample events intentionally use freq_hz = 0. Stagger their
            // onsets so the scheduled frame identifies the source MIDI pitch;
            // this also preserves soundfont zones that cannot be inferred
            // from a sample's playback rate.
            start: if sample_pitch_map {
                usize::from(*pitch) * sample_pitch_spacing
            } else {
                0
            },
            length: sample_rate,
            pitch: *pitch,
            velocity: 1.0,
        })
        .collect::<Vec<_>>();
    let source = rustel_midi_source(target, &target_notes, 1, sample_rate as usize)?;
    let mut session = Session::with_config(
        SessionConfig::default()
            .with_sample_rate(sample_rate)
            .with_cps(1.0)
            .with_max_polyphony(pitches.len())
            .with_horizon(duration_secs),
    )
    .map_err(|error| error.to_string())?;
    session.enable_default_samples_on_demand();
    if let HostedMidiTarget::Sample(name) | HostedMidiTarget::Wavetable(name) = target
        && name != "bd"
    {
        session
            .enable_default_samples()
            .map_err(|error| error.to_string())?;
        session
            .prefetch_sounds_checked(std::slice::from_ref(name))
            .map_err(|error| format!("Could not load Rustel MIDI target '{name}': {error}"))?;
        let (_, timed_out) = session.wait_for_sample_loads_until(Duration::from_secs(30), || {
            cancelled.load(Ordering::Relaxed)
        });
        if cancelled.load(Ordering::Relaxed) {
            return Err("Score evaluation was cancelled.".into());
        }
        if timed_out {
            return Err(format!(
                "Timed out loading Rustel MIDI target '{name}'. Check the sample name and network connection."
            ));
        }
    }
    session
        .evaluate_cancellable(&source, Language::Strudel, cancelled)
        .map_err(|error| format!("Could not prepare the Rustel MIDI target: {error}"))?;
    session.retime(0.0, 1.0, 0.0);
    let events = session
        .schedule_audio_through(0.0, duration_secs, sample_rate)
        .map_err(|error| format!("Could not schedule the Rustel MIDI target: {error}"))?;
    if events.is_empty() {
        return Err("Rustel MIDI target did not produce an instrument event.".into());
    }
    let mut prepared_events = Vec::with_capacity(events.len());
    for event in events {
        let pitch = if sample_pitch_map {
            let midi_pitch = (event.target_frame as f64 / sample_pitch_spacing as f64).round();
            if !midi_pitch.is_finite() || !(0.0..=127.0).contains(&midi_pitch) {
                continue;
            }
            midi_pitch.round() as u8
        } else {
            60
        };
        let mut template = OnsetEvent::new(0, event.freq_hz, event.gain, f32::INFINITY)
            .with_controls(event.controls.clone());
        template.onset_lead = event.onset_lead;
        template.sample = event.sample;
        template.wavetable = event.wavetable;
        template.synth = event.synth;
        template.cut = event.cut;
        prepared_events.push((pitch, template));
    }
    if prepared_events.is_empty() {
        return Err("Rustel MIDI target did not produce any playable note templates.".into());
    }
    let onsets = prepared_events
        .iter()
        .map(|(_, event)| event.clone())
        .collect::<Vec<_>>();
    let mut backend = ScalarBackend::prepared(sample_rate, 64)?;
    backend.prepare_finite_playback(&onsets)?;
    let mut templates = vec![None; 128];
    if sample_pitch_map {
        for (pitch, event) in prepared_events {
            templates[usize::from(pitch)] = Some(event.into_prepared());
        }
    } else {
        let template = prepared_events
            .into_iter()
            .next()
            .expect("at least one template")
            .1
            .into_prepared();
        templates.fill(Some(template));
    }
    Ok((backend, templates))
}

fn js_string_literal(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

fn render_midi_to_rustel(
    session: &mut Session,
    target: &HostedMidiTarget,
    events: &[PreparedMidiEvent],
    phrase_cycles: i32,
    phrase_frames: usize,
    sample_rate: u32,
    bpm: f64,
    duration_secs: f64,
    cancelled: &AtomicBool,
) -> Result<Vec<f32>, String> {
    let notes = pair_midi_notes(events, phrase_frames);
    let source = rustel_midi_source(target, &notes, phrase_cycles, phrase_frames)?;
    if let HostedMidiTarget::Sample(name) | HostedMidiTarget::Wavetable(name) = target
        && name != "bd"
    {
        session
            .enable_default_samples()
            .map_err(|error| format!("Could not enable Rustel's sample library: {error}"))?;
        session
            .prefetch_sounds_checked(std::slice::from_ref(name))
            .map_err(|error| format!("Could not load Rustel MIDI target '{name}': {error}"))?;
        let (_, timed_out) = session.wait_for_sample_loads_until(Duration::from_secs(30), || {
            cancelled.load(Ordering::Relaxed)
        });
        if cancelled.load(Ordering::Relaxed) {
            return Err("Score evaluation was cancelled.".into());
        }
        if timed_out {
            return Err(format!(
                "Timed out loading Rustel MIDI target '{name}'. Check the sample name and network connection."
            ));
        }
    }

    session
        .evaluate_cancellable(&source, Language::Strudel, cancelled)
        .map_err(|error| format!("Could not prepare the Rustel MIDI target: {error}"))?;
    session.retime(0.0, f64::from(phrase_cycles) / duration_secs, 0.0);
    let audio = session
        .render_pcm(duration_secs)
        .map_err(|error| format!("Could not render the Rustel MIDI target: {error}"))?;
    if audio.is_empty() || audio.len() % 2 != 0 {
        return Err("Rustel MIDI target returned invalid stereo audio.".into());
    }
    if audio.len() != phrase_frames.saturating_mul(2) {
        return Err(format!(
            "Rustel MIDI target rendered {} frames; expected {phrase_frames} at {sample_rate} Hz and {bpm:.2} BPM.",
            audio.len() / 2
        ));
    }
    Ok(audio)
}

fn close_midi_notes_at_phrase_end(events: &mut Vec<PreparedMidiEvent>, phrase_frames: usize) {
    if phrase_frames == 0 {
        events.clear();
        return;
    }
    let last_frame = phrase_frames.saturating_sub(1) as i64;
    events.retain_mut(|event| {
        if event.frame < 0 {
            return false;
        }
        if event.is_note_on && event.velocity > 0.0 {
            return event.frame < last_frame;
        }
        event.frame = event.frame.min(last_frame);
        true
    });
    events.sort_by_key(|event| (event.frame, event.is_note_on));

    let mut open: HashMap<(u8, u8), VecDeque<PreparedMidiEvent>> = HashMap::new();
    for event in events.iter() {
        let key = (event.channel, event.note);
        if event.is_note_on && event.velocity > 0.0 {
            open.entry(key).or_default().push_back(*event);
        } else if let Some(queue) = open.get_mut(&key) {
            queue.pop_front();
        }
    }
    for ((channel, note), pending) in open {
        for _ in pending {
            events.push(PreparedMidiEvent {
                frame: last_frame,
                channel,
                note,
                velocity: 0.0,
                is_note_on: false,
            });
        }
    }
    events.sort_by_key(|event| (event.frame, event.is_note_on));
}

fn prepare_live_vsti_target(
    target_name: &str,
    sample_rate: u32,
    cancelled: &AtomicBool,
) -> Result<(LiveVstiProcessor, rustel_vst_host::PluginEditor), String> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("Score evaluation was cancelled.".into());
    }
    let host = rustel_runtime::vst::host();
    match host.resolve(target_name, true) {
        rustel_runtime::vst::Resolved::Ready(_, plugin) if plugin.is_instrument() => {}
        rustel_runtime::vst::Resolved::Ready(_, _) => {
            return Err(format!(
                "{target_name} is an effect; live MIDI targets must be VSTi instruments."
            ));
        }
        rustel_runtime::vst::Resolved::Pending => {
            return Err(format!(
                "{target_name} is still loading; evaluate the score again."
            ));
        }
        rustel_runtime::vst::Resolved::Missing => {
            return Err(format!("No VST3 instrument has the name '{target_name}'."));
        }
        rustel_runtime::vst::Resolved::Failed(reason) => {
            return Err(format!("{target_name} did not load: {reason}"));
        }
    }

    let key = match host
        .key(target_name, None, true)
        .map_err(|error| error.to_string())?
    {
        Some((key, _)) => key,
        None => {
            host.wait_idle();
            host.key(target_name, None, true)
                .map_err(|error| error.to_string())?
                .map(|(key, _)| key)
                .ok_or_else(|| format!("{target_name} is not ready to receive live MIDI."))?
        }
    };
    if cancelled.load(Ordering::Relaxed) {
        return Err("Score evaluation was cancelled.".into());
    }
    let slot = InsertSlot::instrument(MIDI_TARGET_CHAIN.fetch_add(1, Ordering::Relaxed));
    let mut instrument = host
        .insert_live_midi(key, sample_rate, slot)
        .ok_or_else(|| format!("Could not prepare live VSTi target {target_name}."))?;

    let editor = host
        .editor_for(key, sample_rate, slot)
        .ok_or_else(|| format!("Could not attach the editor to {target_name}."))?;
    Ok((
        Box::new(move |command| match command {
            LiveVstiCommand::NoteOn {
                channel,
                note,
                velocity,
                frame_offset,
            } => instrument.note_on(channel, note, velocity, frame_offset),
            LiveVstiCommand::NoteOff {
                channel,
                note,
                frame_offset,
            } => instrument.note_off(channel, note, frame_offset),
            LiveVstiCommand::Submit {
                left,
                right,
                beats,
                tempo,
            } => {
                instrument.sync(beats, tempo, 0);
                instrument.submit(left, right);
                true
            }
            LiveVstiCommand::Collect { left, right } => {
                instrument.collect(left, right);
                true
            }
            LiveVstiCommand::Reset => {
                instrument.reset();
                true
            }
        }),
        editor,
    ))
}

fn score_vst_names(source: &str, language: Language) -> Vec<String> {
    let mut names = rustel_runtime::vst::names_in_source(source);
    if language == Language::Mondo {
        for name in mondo_vst_names(source) {
            if !names.iter().any(|known| known == &name) {
                names.push(name);
            }
        }
    }
    names
}

fn mondo_vst_names(source: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = source;
    while let Some(pipe) = rest.find('#') {
        rest = &rest[pipe + 1..];
        let call = rest.trim_start();
        let call_end = call
            .find(|character: char| !character.is_ascii_alphanumeric() && character != '_')
            .unwrap_or(call.len());
        let call_name = &call[..call_end];
        if !matches!(call_name, "vst" | "vsti") {
            continue;
        }

        let argument = call[call_end..].trim_start();
        let Some(first) = argument.chars().next() else {
            continue;
        };
        let name = if matches!(first, '"' | '\'' | '`') {
            let quote = first;
            let mut escaped = false;
            let mut value = String::new();
            let mut closed = false;
            for character in argument.chars().skip(1) {
                if escaped {
                    value.push(character);
                    escaped = false;
                } else if character == '\\' {
                    escaped = true;
                } else if character == quote {
                    closed = true;
                    break;
                } else {
                    value.push(character);
                }
            }
            closed.then_some(value)
        } else {
            let end = argument
                .find(|character: char| {
                    character.is_whitespace() || matches!(character, '#' | ',' | '|' | '}')
                })
                .unwrap_or(argument.len());
            (end > 0).then(|| argument[..end].to_owned())
        };
        if let Some(name) = name
            && !name.is_empty()
            && !names.iter().any(|known| known == &name)
        {
            names.push(name);
        }
    }
    names
}

fn prepare_score_plugins(
    source: &str,
    language: Language,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let host = rustel_runtime::vst::host();
    let names = score_vst_names(source, language);
    for name in &names {
        host.resolve(name, false);
    }
    if !host.wait_idle_within(std::time::Duration::from_secs(120), || {
        cancelled.load(Ordering::Acquire)
    }) {
        return Err(
            "VST3 loading was cancelled or timed out; the previous phrase was kept.".into(),
        );
    }
    for name in names {
        match host.resolve(&name, false) {
            rustel_runtime::vst::Resolved::Ready(..) => {}
            rustel_runtime::vst::Resolved::Missing => {
                return Err(format!("No scanned VST3 has the name '{name}'."));
            }
            rustel_runtime::vst::Resolved::Failed(error) => {
                return Err(format!("{name} did not load: {error}"));
            }
            rustel_runtime::vst::Resolved::Pending => {
                return Err(format!("{name} is still loading. Try Evaluate again."));
            }
        }
    }
    Ok(())
}

fn source_uses_indexed_midi(source: &str, language: Language) -> Result<bool, String> {
    let host = rustel_runtime::vst::host();
    let names = score_vst_names(source, language)
        .into_iter()
        .filter_map(|name| host.loaded(&name).map(|plugin| plugin.name().to_owned()))
        .collect::<Vec<_>>();
    let catalog = crate::vst_catalog::VstCatalog::load()?;
    Ok(host.plugins().iter().any(|plugin| {
        if !names.iter().any(|name| name == &plugin.name) {
            return false;
        }
        let legacy_key = crate::vst_catalog::VstCatalog::legacy_plugin_key(
            &plugin.class_id,
            &plugin.vendor,
            &plugin.name,
            &plugin.categories,
        );
        let key = crate::vst_catalog::VstCatalog::plugin_identity_key(&legacy_key, &plugin.bundle);
        catalog
            .preference_for_plugin(&key, &legacy_key, 0)
            .midi_source
            || plugin.categories.split('|').any(|category| {
                matches!(
                    category.to_ascii_lowercase().as_str(),
                    "midi" | "midieffect" | "midigenerator"
                )
            })
    }))
}

fn source_uses_phrase_reverb(source: &str) -> bool {
    // The built-in room bus is still prepared by the phrase renderer, not
    // by the bounded live backend. Prefer that path conservatively, even
    // when a room call appears in a comment, rather than regress playback.
    source.match_indices("room").any(|(at, name)| {
        !source[..at]
            .chars()
            .next_back()
            .is_some_and(|character| character.is_alphanumeric() || character == '_')
            && source[at + name.len()..].trim_start().starts_with('(')
    })
}

fn prepare_interactive_inserts(
    backend: &mut ScalarBackend,
    onsets: &mut [OnsetEvent],
    sample_rate: u32,
    cancelled: &AtomicBool,
) -> Result<Vec<rustel_vst_host::PluginEditor>, String> {
    let host = rustel_runtime::vst::host();
    let mut chains = HashMap::new();
    let mut inserts = std::collections::BTreeMap::new();
    for onset in onsets {
        if onset.controls.instrument.is_none() && onset.controls.effects.iter().all(Option::is_none)
        {
            continue;
        }
        // A pattern may alternate plugin names or presets. Prepare each
        // distinct combination ahead of time rather than loading a new
        // plugin when the callback reaches that note.
        let signature = (
            onset.controls.insert_chain(),
            onset.controls.instrument.map(|control| control.key),
            onset
                .controls
                .effects
                .map(|control| control.map(|control| control.key)),
        );
        let chain = *chains
            .entry(signature)
            .or_insert_with(|| MIDI_TARGET_CHAIN.fetch_add(1, Ordering::Relaxed));
        onset.controls.insert_chain = Some(chain);
        let requested = onset
            .controls
            .instrument
            .map(|control| (InsertSlot::instrument(chain), control))
            .into_iter()
            .chain(
                onset
                    .controls
                    .effects
                    .iter()
                    .enumerate()
                    .filter_map(|(place, control)| {
                        let control = (*control)?;
                        Some((InsertSlot::effect(chain, control.stage(place)), control))
                    }),
            );
        for (slot, control) in requested {
            if let Some(previous) = inserts.insert(slot, control)
                && previous.key != control.key
            {
                return Err("A live VST chain cannot switch plugin types within a phrase. Put each plugin on a separate Patch branch.".into());
            }
        }
    }
    if chains.len() > 64 {
        return Err("A live Patch supports at most 64 VST chains.".into());
    }
    let named = chains.values().copied().collect::<Vec<_>>();
    backend.set_named_insert_chains(1, &named);
    let mut editors = Vec::new();
    for (slot, control) in inserts {
        if cancelled.load(Ordering::Acquire) {
            return Err("Score evaluation was cancelled.".into());
        }
        let mut insert = host
            .insert_interactive(control.key, sample_rate, slot)
            .ok_or(
                "Could not prepare a live VST3 instance. Check the scan and try Evaluate again.",
            )?;
        for parameter in control.params() {
            insert.set_param_now(*parameter);
        }
        let editor = host
            .editor_for(control.key, sample_rate, slot)
            .ok_or("Could not connect the editor to the playing VST3 instance.")?;
        if backend.install_insert(slot, insert).is_some() {
            return Err("Could not install a VST3 instance in the prepared Patch.".into());
        }
        editors.push(editor);
    }
    Ok(editors)
}

fn render_midi_to_vsti(
    target_name: &str,
    events: &[PreparedMidiEvent],
    sample_rate: u32,
    bpm: f64,
    phrase_frames: usize,
    cancelled: &AtomicBool,
) -> Result<Vec<f32>, String> {
    let notes = pair_midi_notes(events, phrase_frames);
    if notes.is_empty() {
        return Err(
            "The hosted MIDI VST emitted no complete notes for the requested VSTi target.".into(),
        );
    }

    let host = rustel_runtime::vst::host();
    match host.resolve(target_name, true) {
        rustel_runtime::vst::Resolved::Ready(_, plugin) if plugin.is_instrument() => {}
        rustel_runtime::vst::Resolved::Ready(_, _) => {
            return Err(format!(
                "{target_name} is an effect; MIDI targets must be VSTi instruments."
            ));
        }
        rustel_runtime::vst::Resolved::Pending => {
            return Err(format!(
                "{target_name} is still loading; evaluate the score again."
            ));
        }
        rustel_runtime::vst::Resolved::Missing => {
            return Err(format!("No VST3 instrument has the name '{target_name}'."));
        }
        rustel_runtime::vst::Resolved::Failed(reason) => {
            return Err(format!("{target_name} did not load: {reason}"));
        }
    }
    let key = match host
        .key(target_name, None, true)
        .map_err(|error| error.to_string())?
    {
        Some((key, _)) => key,
        None => {
            host.wait_idle();
            host.key(target_name, None, true)
                .map_err(|error| error.to_string())?
                .map(|(key, _)| key)
                .ok_or_else(|| format!("{target_name} is not ready to render MIDI."))?
        }
    };

    let chain = MIDI_TARGET_CHAIN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let slot = InsertSlot::instrument(chain);
    let rendered = (|| {
        let ready = host
            .prepare_render(key, sample_rate, slot, &[], true)
            .map_err(|error| format!("Could not prepare {target_name}: {error:?}"))?;
        match ready.recv_timeout(Duration::from_secs(120)) {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => return Err(format!("{target_name} did not start: {error}")),
            Err(error) => return Err(format!("Timed out waiting for {target_name}: {error}")),
        }
        let stop = || cancelled.load(Ordering::Relaxed);
        let mut instrument = host
            .insert_render(key, sample_rate, slot, Some(&stop))
            .ok_or_else(|| format!("Could not start rendering {target_name}."))?;
        let mut audio = vec![0.0; phrase_frames.saturating_mul(2)];
        let mut cursor = 0;
        let mut note_index = 0;
        while cursor < phrase_frames {
            if cancelled.load(Ordering::Relaxed) {
                return Err("Score evaluation was cancelled.".into());
            }
            let frames = (phrase_frames - cursor).min(128);
            instrument.sync(
                cursor as f64 * bpm / 60.0 / f64::from(sample_rate),
                bpm as f32,
                0,
            );
            while let Some(note) = notes.get(note_index)
                && note.start < cursor + frames
            {
                if note.start >= cursor {
                    instrument.note(
                        InsertNote {
                            pitch: f32::from(note.pitch),
                            velocity: note.velocity,
                            frames: note.length,
                        },
                        (note.start - cursor) as u32,
                    );
                }
                note_index += 1;
            }
            let mut left = [0.0f32; 128];
            let mut right = [0.0f32; 128];
            instrument.process(&mut left[..frames], &mut right[..frames]);
            for index in 0..frames {
                audio[(cursor + index) * 2] = left[index];
                audio[(cursor + index) * 2 + 1] = right[index];
            }
            cursor += frames;
        }
        Ok(audio)
    })();
    let faults = host.take_render_faults(&[chain]);
    let errors = host.take_render_errors(&[chain]);
    host.keep(chain, Vec::new(), Vec::new(), Vec::new(), vec![chain]);
    let audio = rendered?;
    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }
    if !faults.refusals.is_empty() {
        return Err(faults.refusals.join("\n"));
    }
    if !faults.warnings.is_empty() {
        return Err(faults.warnings.join("\n"));
    }
    Ok(audio)
}

#[cfg(test)]
pub fn compile(
    source: &str,
    sample_rate: u32,
    bpm: f64,
    cycles: i32,
    beats_per_cycle: i32,
    allow_csound: bool,
    orchestra_root: &str,
    vst3_folders: &str,
    cancelled: &AtomicBool,
) -> Result<Box<PreparedPlan>, String> {
    compile_with_language(
        source,
        Language::Strudel,
        sample_rate,
        bpm,
        cycles,
        beats_per_cycle,
        allow_csound,
        orchestra_root,
        vst3_folders,
        cancelled,
    )
}

pub fn compile_with_language(
    source: &str,
    language: Language,
    sample_rate: u32,
    bpm: f64,
    cycles: i32,
    beats_per_cycle: i32,
    allow_csound: bool,
    orchestra_root: &str,
    vst3_folders: &str,
    cancelled: &AtomicBool,
) -> Result<Box<PreparedPlan>, String> {
    if source.len() > 128 * 1024 {
        return Err("Score exceeds the 128 KiB limit.".into());
    }
    let live_source = live_midi_source(source)?;
    let host_midi_input = has_host_midi_input(source)?;
    let midi_target = midi_target(source)?;
    let midi_effects = midi_target_effects(source)?;
    let csound_routes = csound_midi_routes(source)?;
    if !midi_effects.is_empty() && midi_target.is_none() && csound_routes.is_empty() {
        return Err("VST3 MIDI target effects need a MIDI target or Csound channel routes.".into());
    }
    if host_midi_input && live_source.is_some() {
        return Err(
            "A Patch can use either DAW MIDI input or a live MIDI VST source, not both.".into(),
        );
    }
    if !csound_routes.is_empty() && midi_target.is_some() {
        return Err(
            "Use either one 'MIDI target' or multiple 'MIDI route' lines, not both.".into(),
        );
    }
    if !csound_routes.is_empty() && live_source.is_none() && !host_midi_input {
        return Err("Csound channel routes need a live MIDI VST3 source or DAW MIDI input.".into());
    }
    let uses_vst = !score_vst_names(source, language).is_empty() || !midi_effects.is_empty();
    if (midi_target.is_some() || !csound_routes.is_empty())
        && !uses_vst
        && live_source.is_none()
        && !host_midi_input
    {
        return Err("A MIDI target needs a hosted VST3 MIDI source or DAW MIDI input.".into());
    }
    if host_midi_input {
        let period_beats = f64::from(cycles * beats_per_cycle);
        if !period_beats.is_finite()
            || period_beats <= 0.0
            || !bpm.is_finite()
            || bpm <= 0.0
            || !(8_000..=192_000).contains(&sample_rate)
        {
            return Err(
                "DAW MIDI routing needs a valid tempo, phrase length, and sample rate.".into(),
            );
        }
        if csound_routes.is_empty() && midi_target.is_none() {
            return Err(
                "Connect the DAW MIDI input to a Patch instrument before generating.".into(),
            );
        }
        let mut vst_editors = Vec::new();
        let mut host_midi_backend = None;
        let mut host_midi_templates = None;
        let (synth, live_vsti, live_csound, rendered_source, diagnostics) = if !csound_routes
            .is_empty()
        {
            if !allow_csound {
                return Err("Enable Csound support before routing DAW MIDI to Csound.".into());
            }
            let live_csound = crate::live_csound::prepare_routes(
                &csound_routes,
                source,
                orchestra_root,
                sample_rate,
                cancelled,
            )?;
            let routes = csound_routes
                .iter()
                .map(|route| {
                    format!(
                        "ch {} → {}",
                        route.channel.unwrap_or_default(),
                        route.target
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            (
                RustelMidiSynth::Sine,
                None,
                Some(live_csound),
                "DAW MIDI → Csound",
                format!(
                    "DAW MIDI input is ready. Csound routes: {routes}. Unmapped channels are ignored."
                ),
            )
        } else {
            match midi_target.expect("validated host MIDI target") {
                HostedMidiTarget::Rustel(synth) => (
                    synth,
                    None,
                    None,
                    "DAW MIDI → Rustel synth",
                    "DAW MIDI input is ready. Send notes from your host.".into(),
                ),
                HostedMidiTarget::Vsti(target_name) => {
                    crate::portable_vst::configure(vst3_folders, cancelled)?;
                    let (live_vsti, editor) =
                        prepare_live_vsti_target(&target_name, sample_rate, cancelled)?;
                    vst_editors.push(editor);
                    (
                        RustelMidiSynth::Sine,
                        Some(live_vsti),
                        None,
                        "DAW MIDI → VST3 instrument",
                        format!("DAW MIDI input is ready for VST3 instrument {target_name}."),
                    )
                }
                HostedMidiTarget::Csound(target_name) => {
                    if !allow_csound {
                        return Err(
                            "Enable Csound support before routing DAW MIDI to Csound.".into()
                        );
                    }
                    let live_csound = crate::live_csound::prepare(
                        &target_name,
                        source,
                        orchestra_root,
                        sample_rate,
                        cancelled,
                    )?;
                    (
                        RustelMidiSynth::Sine,
                        None,
                        Some(live_csound),
                        "DAW MIDI → Csound",
                        format!("DAW MIDI input is ready for Csound instrument {target_name}."),
                    )
                }
                target @ (HostedMidiTarget::Sample(_)
                | HostedMidiTarget::Wavetable(_)
                | HostedMidiTarget::Graph(_)) => {
                    let (backend, templates) =
                        prepare_host_midi_sound(&target, sample_rate, cancelled)?;
                    host_midi_backend = Some(backend);
                    host_midi_templates = Some(templates);
                    let (rendered_source, description) = match target {
                        HostedMidiTarget::Sample(name) => (
                            "DAW MIDI → Rustel sample",
                            format!("DAW MIDI input is ready for Rustel sample {name}."),
                        ),
                        HostedMidiTarget::Wavetable(name) => (
                            "DAW MIDI → Rustel wavetable",
                            format!("DAW MIDI input is ready for Rustel wavetable {name}."),
                        ),
                        HostedMidiTarget::Graph(_) => (
                            "DAW MIDI → KabelSalat graph",
                            "DAW MIDI input is ready for the KabelSalat instrument.".into(),
                        ),
                        _ => unreachable!(),
                    };
                    (
                        RustelMidiSynth::Sine,
                        None,
                        None,
                        rendered_source,
                        description,
                    )
                }
            }
        };
        let live_audio_effects = if midi_effects.is_empty() {
            None
        } else {
            crate::portable_vst::configure(vst3_folders, cancelled)?;
            let (effects, editors) =
                prepare_midi_target_effects(&midi_effects, sample_rate, cancelled, true)?;
            vst_editors.extend(editors);
            Some(effects)
        };
        return Ok(Box::new(PreparedPlan {
            backend: ScalarBackend::prepared(sample_rate, 64)?,
            notes: Vec::new(),
            rendered_phrase: None,
            midi_output_events: Vec::new(),
            hosted_midi_synth: synth,
            host_midi_input: true,
            host_midi_backend,
            host_midi_templates,
            requires_csound: live_csound.is_some(),
            rendered_source: Some(rendered_source),
            live_midi_plugin: None,
            live_vsti,
            live_csound,
            live_audio_effects,
            vst_editors,
            period_beats,
            rendered_bpm: bpm,
            sample_rate,
            diagnostics,
        }));
    }
    if let Some(source_name) = live_source {
        let period_beats = f64::from(cycles * beats_per_cycle);
        if !period_beats.is_finite()
            || period_beats <= 0.0
            || !bpm.is_finite()
            || bpm <= 0.0
            || !(8_000..=192_000).contains(&sample_rate)
        {
            return Err(
                "Live MIDI playback needs a valid tempo, phrase length, and sample rate.".into(),
            );
        }
        let mut vst_editors = Vec::new();
        let (synth, live_vsti, live_csound) = if !csound_routes.is_empty() {
            if !allow_csound {
                return Err("Enable Csound support before routing live MIDI to Csound.".into());
            }
            let live_csound = crate::live_csound::prepare_routes(
                &csound_routes,
                source,
                orchestra_root,
                sample_rate,
                cancelled,
            )?;
            (RustelMidiSynth::Sine, None, Some(live_csound))
        } else {
            match midi_target {
                Some(HostedMidiTarget::Rustel(synth)) => (synth, None, None),
                Some(HostedMidiTarget::Vsti(target_name)) => {
                    crate::portable_vst::configure(vst3_folders, cancelled)?;
                    let (live_vsti, editor) =
                        prepare_live_vsti_target(&target_name, sample_rate, cancelled)?;
                    vst_editors.push(editor);
                    (RustelMidiSynth::Sine, Some(live_vsti), None)
                }
                Some(HostedMidiTarget::Csound(target_name)) => {
                    if !allow_csound {
                        return Err(
                            "Enable Csound support before routing live MIDI to Csound.".into()
                        );
                    }
                    let live_csound = crate::live_csound::prepare(
                        &target_name,
                        source,
                        orchestra_root,
                        sample_rate,
                        cancelled,
                    )?;
                    (RustelMidiSynth::Sine, None, Some(live_csound))
                }
                Some(_) => {
                    return Err(
                        "Free-running MIDI can target a Rustel synth, hosted VSTi, or Csound instrument. Connect one of those instrument types."
                            .into(),
                    );
                }
                None => {
                    return Err("Choose a Rustel synth, hosted VSTi, or Csound instrument as the live MIDI target.".into());
                }
            }
        };
        let live_audio_effects = if midi_effects.is_empty() {
            None
        } else {
            crate::portable_vst::configure(vst3_folders, cancelled)?;
            let (effects, editors) =
                prepare_midi_target_effects(&midi_effects, sample_rate, cancelled, true)?;
            vst_editors.extend(editors);
            Some(effects)
        };
        let diagnostics = if csound_routes.is_empty() {
            format!("Live MIDI source: {source_name}. Open its editor and start streaming.")
        } else {
            let routes = csound_routes
                .iter()
                .map(|route| {
                    format!(
                        "ch {} → {}",
                        route.channel.unwrap_or_default(),
                        route.target
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "Live MIDI source: {source_name}. Csound routes: {routes}. Unmapped channels are ignored."
            )
        };
        return Ok(Box::new(PreparedPlan {
            backend: ScalarBackend::prepared(sample_rate, 64)?,
            notes: Vec::new(),
            rendered_phrase: None,
            midi_output_events: Vec::new(),
            hosted_midi_synth: synth,
            host_midi_input: false,
            host_midi_backend: None,
            host_midi_templates: None,
            requires_csound: live_csound.is_some(),
            rendered_source: Some(if live_csound.is_some() {
                "Free-running MIDI VST3 + Csound"
            } else {
                "Free-running MIDI VST3"
            }),
            live_midi_plugin: Some(source_name.clone()),
            live_vsti,
            live_csound,
            live_audio_effects,
            vst_editors,
            period_beats,
            rendered_bpm: bpm,
            sample_rate,
            diagnostics,
        }));
    }
    if matches!(midi_target.as_ref(), Some(HostedMidiTarget::Csound(_))) && !allow_csound {
        return Err("Enable Csound support before routing hosted MIDI to Csound.".into());
    }
    let requires_csound = (allow_csound && source_uses_csound(source))
        || matches!(midi_target.as_ref(), Some(HostedMidiTarget::Csound(_)));
    let period_beats = f64::from(cycles * beats_per_cycle);
    let beats_per_second = bpm / 60.0;
    let cps = beats_per_second / f64::from(beats_per_cycle);
    let duration = period_beats / beats_per_second;
    if uses_vst {
        crate::portable_vst::configure(vst3_folders, cancelled)?;
    }
    let mut import_access = ScoreImportAccess::denied();
    if allow_csound {
        import_access.permit_csound();
        let root = orchestra_root.trim();
        if !root.is_empty() {
            import_access
                .permit_local_root(root)
                .map_err(|error| format!("Could not trust the Csound orchestra folder: {error}"))?;
        }
    }
    let mut session = Session::with_config(
        SessionConfig::default()
            .with_sample_rate(sample_rate)
            .with_cps(cps)
            .with_max_polyphony(64)
            .with_horizon(duration)
            .with_score_import_access(import_access),
    )
    .map_err(|error| error.to_string())?;
    if uses_vst {
        // The device-free scheduler otherwise uses BundledOnly, whose
        // default insert lookup cannot resolve VST requests. The runtime's
        // SampleLibrary provides the plugin lookup as well as samples.
        session
            .enable_default_samples()
            .map_err(|error| error.to_string())?;
    } else {
        // Strudel, Mondo, and standalone mini-notation may name samples.
        // Arm loading lazily so oscillator-only scores do not fetch sample
        // banks, while sample patterns can still render.
        session.enable_default_samples_on_demand();
    }
    session
        .set_query_hap_budget(MAX_EVENTS as u64)
        .map_err(|error| error.to_string())?;
    session
        .evaluate_cancellable(source, language, cancelled)
        .map_err(|error| error.to_string())?;
    // The DAW, not setcps/setcpm in a score, owns the clock.
    session.retime(0.0, cps, 0.0);
    let indexed_midi = if uses_vst && !requires_csound && midi_target.is_none() {
        // Resolving before conversion prevents the first evaluation from
        // silently losing the VST while its lazy load is still pending.
        prepare_score_plugins(source, language, cancelled)?;
        source_uses_indexed_midi(source, language)?
    } else {
        false
    };
    // Csound and captured MIDI still use the deterministic offline phrase
    // path. Ordinary VST chains are prepared below as live instances so
    // their own editor changes affect the sound immediately.
    if requires_csound
        || midi_target.is_some()
        || indexed_midi
        || (uses_vst && source_uses_phrase_reverb(source))
        || (allow_csound && !uses_vst)
    {
        let frame_count = (duration * f64::from(sample_rate)).round();
        let samples = frame_count as usize * 2;
        let bytes = samples
            .checked_mul(std::mem::size_of::<f32>())
            .ok_or("Rendered phrase is too large")?;
        if bytes > MAX_RENDERED_PHRASE_BYTES {
            return Err(
                "Rendered phrase exceeds the 128 MiB limit. Reduce phrase length or raise the tempo."
                    .into(),
            );
        }
        let vst_host = rustel_runtime::vst::host();
        if uses_vst {
            vst_host.begin_midi_output_capture();
        }
        let rendered_result = session.render_pcm(duration);
        if uses_vst {
            vst_host.end_midi_output_capture();
        }
        let mut midi_output_events = if uses_vst {
            vst_host
                .take_midi_output_events()
                .into_iter()
                .map(|event| PreparedMidiEvent {
                    frame: event.frame,
                    channel: event.channel,
                    note: event.note,
                    velocity: event.velocity,
                    is_note_on: event.is_note_on,
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut rendered_phrase = rendered_result.map_err(|error| {
            if uses_vst {
                format!("Could not render the score with VST3 plugins: {error}")
            } else {
                format!("Could not render the score with Csound: {error}")
            }
        })?;
        if rendered_phrase.is_empty() || rendered_phrase.len() % 2 != 0 {
            return Err("Phrase renderer returned invalid stereo audio.".into());
        }
        close_midi_notes_at_phrase_end(&mut midi_output_events, rendered_phrase.len() / 2);
        let phrase_frames = rendered_phrase.len() / 2;
        let mut notices = session.take_diagnostics();
        if uses_vst {
            let plugin_errors = notices
                .iter()
                .filter(|diagnostic| diagnostic.kind == "plugin")
                .map(|diagnostic| diagnostic.message.as_str())
                .collect::<Vec<_>>();
            if !plugin_errors.is_empty() {
                return Err(plugin_errors.join("\n"));
            }
        }
        let mut target_audio = match midi_target.as_ref() {
            Some(HostedMidiTarget::Vsti(target_name)) => Some(render_midi_to_vsti(
                target_name,
                &midi_output_events,
                sample_rate,
                bpm,
                phrase_frames,
                cancelled,
            )?),
            Some(HostedMidiTarget::Csound(target_name)) => Some(render_midi_to_csound(
                &mut session,
                target_name,
                &midi_output_events,
                sample_rate,
                bpm,
                cycles,
                phrase_frames,
                duration,
                cancelled,
            )?),
            Some(
                target @ (HostedMidiTarget::Sample(_)
                | HostedMidiTarget::Wavetable(_)
                | HostedMidiTarget::Graph(_)),
            ) => Some(render_midi_to_rustel(
                &mut session,
                target,
                &midi_output_events,
                cycles,
                phrase_frames,
                sample_rate,
                bpm,
                duration,
                cancelled,
            )?),
            Some(HostedMidiTarget::Rustel(_)) | None => None,
        };
        let mut midi_target_effect_editors = Vec::new();
        let live_audio_effects = if midi_effects.is_empty() {
            None
        } else if matches!(midi_target.as_ref(), Some(HostedMidiTarget::Rustel(_))) {
            crate::portable_vst::configure(vst3_folders, cancelled)?;
            let (effects, editors) =
                prepare_midi_target_effects(&midi_effects, sample_rate, cancelled, true)?;
            midi_target_effect_editors = editors;
            Some(effects)
        } else {
            if let Some(target_audio) = &mut target_audio {
                crate::portable_vst::configure(vst3_folders, cancelled)?;
                let (mut effects, _) =
                    prepare_midi_target_effects(&midi_effects, sample_rate, cancelled, false)?;
                process_stereo_effects(target_audio, &mut effects);
            }
            None
        };
        if let Some(target_audio) = target_audio {
            for (output, target) in rendered_phrase.iter_mut().zip(target_audio) {
                *output += target;
            }
        }
        notices.extend(session.take_diagnostics());
        if matches!(
            midi_target.as_ref(),
            Some(
                HostedMidiTarget::Sample(_)
                    | HostedMidiTarget::Wavetable(_)
                    | HostedMidiTarget::Graph(_)
            )
        ) && let Some(refused) = notices.iter().find(|diagnostic| {
            matches!(diagnostic.kind.as_str(), "voice-refused" | "sample-loading")
        }) {
            return Err(format!(
                "Rustel MIDI target could not be prepared: {}",
                refused.message
            ));
        }
        let diagnostics = notices
            .into_iter()
            .map(|diagnostic| diagnostic.message)
            .collect::<Vec<_>>()
            .join("\n");
        let backend = ScalarBackend::prepared(sample_rate, 64)?;
        return Ok(Box::new(PreparedPlan {
            backend,
            notes: Vec::new(),
            rendered_phrase: Some(rendered_phrase),
            midi_output_events: if matches!(
                midi_target.as_ref(),
                Some(
                    HostedMidiTarget::Vsti(_)
                        | HostedMidiTarget::Csound(_)
                        | HostedMidiTarget::Sample(_)
                        | HostedMidiTarget::Wavetable(_)
                        | HostedMidiTarget::Graph(_)
                )
            ) {
                Vec::new()
            } else {
                midi_output_events
            },
            hosted_midi_synth: match midi_target.as_ref() {
                Some(HostedMidiTarget::Rustel(synth)) => *synth,
                _ => RustelMidiSynth::Sine,
            },
            host_midi_input: false,
            host_midi_backend: None,
            host_midi_templates: None,
            requires_csound,
            rendered_source: Some(match midi_target.as_ref() {
                Some(HostedMidiTarget::Csound(_)) => "VST3 + Csound MIDI phrase",
                Some(HostedMidiTarget::Sample(_)) => "VST3 + Rustel sample MIDI phrase",
                Some(HostedMidiTarget::Wavetable(_)) => "VST3 + Rustel wavetable MIDI phrase",
                Some(HostedMidiTarget::Graph(_)) => "VST3 + KabelSalat MIDI phrase",
                _ if uses_vst => "VST3-rendered phrase",
                _ => "Csound-rendered phrase",
            }),
            live_midi_plugin: None,
            live_vsti: None,
            live_csound: None,
            live_audio_effects,
            vst_editors: midi_target_effect_editors,
            period_beats,
            rendered_bpm: bpm,
            sample_rate,
            diagnostics,
        }));
    }
    let audio_events = session
        .schedule_audio_through(0.0, duration, sample_rate)
        .map_err(|error| error.to_string())?;
    if audio_events.len() > MAX_EVENTS {
        return Err(format!("Phrase exceeds the {MAX_EVENTS}-event limit."));
    }
    let notices = session.take_diagnostics();
    if let Some(refused) = notices.iter().find(|notice| {
        matches!(
            notice.kind.as_str(),
            "voice-refused" | "sample-loading" | "plugin"
        )
    }) {
        return Err(refused.message.clone());
    }
    let diagnostics = notices
        .into_iter()
        .map(|diagnostic| diagnostic.message)
        .collect::<Vec<_>>()
        .join("\n");
    let mut onsets = Vec::with_capacity(audio_events.len());
    for event in audio_events {
        if event.controls.reverb.is_some() {
            return Err(
                "Room/reverb is not supported in this prototype. Remove .room() and use a DAW reverb."
                    .into(),
            );
        }
        let mut onset = OnsetEvent::new(
            event.target_frame,
            event.freq_hz,
            event.gain,
            event.duration_secs,
        )
        .with_controls(event.controls);
        onset.onset_lead = event.onset_lead;
        onset.sample = event.sample;
        onset.wavetable = event.wavetable;
        onset.synth = event.synth;
        onset.cut = event.cut;
        onsets.push(onset);
    }
    let mut backend = ScalarBackend::prepared(sample_rate, 64)?;
    let vst_editors = if uses_vst {
        prepare_interactive_inserts(&mut backend, &mut onsets, sample_rate, cancelled)?
    } else {
        Vec::new()
    };
    backend.prepare_finite_playback(&onsets)?;
    let mut notes = onsets
        .into_iter()
        .map(|event| PreparedNote {
            beat: (event.onset_frame as f64 - f64::from(event.onset_lead)) / f64::from(sample_rate)
                * beats_per_second,
            duration_beats: f64::from(event.duration_secs) * beats_per_second,
            event: event.into_prepared(),
        })
        .filter(|note| note.beat >= 0.0 && note.beat < period_beats)
        .collect::<Vec<_>>();
    notes.sort_by(|a, b| a.beat.total_cmp(&b.beat));
    Ok(Box::new(PreparedPlan {
        backend,
        notes,
        rendered_phrase: None,
        midi_output_events: Vec::new(),
        hosted_midi_synth: RustelMidiSynth::Sine,
        host_midi_input: false,
        host_midi_backend: None,
        host_midi_templates: None,
        requires_csound: false,
        rendered_source: None,
        live_midi_plugin: None,
        live_vsti: None,
        live_csound: None,
        live_audio_effects: None,
        vst_editors,
        period_beats,
        rendered_bpm: bpm,
        sample_rate,
        diagnostics,
    }))
}

#[cfg(test)]
mod editor_playback_tests {
    use super::*;
    use rustel_engine::audio::AudioBackend;

    #[test]
    fn room_scores_keep_the_existing_phrase_rendering_path() {
        assert!(source_uses_phrase_reverb("note('c4').room(0.5)"));
        assert!(source_uses_phrase_reverb("room \n (0.5)"));
        assert!(!source_uses_phrase_reverb("note('c4').roomsize(2)"));
        assert!(!source_uses_phrase_reverb("const bedroom = 1;"));
    }

    #[test]
    fn editor_enabled_vst_chain_plays_from_prepared_live_instances() {
        std::thread::Builder::new()
            .stack_size(rustel_engine::QUERY_WORKER_STACK_BYTES)
            .spawn(|| {
                let root = std::env::temp_dir()
                    .join(format!("rustel-editor-playback-{}", std::process::id()));
                std::fs::create_dir_all(&root).unwrap();
                crate::test_fixture::install(&root);
                let host = rustel_runtime::vst::host();
                host.scan(std::slice::from_ref(&root));
                host.wait_idle();
                let source = "note('c4').vsti('Rustel Fixture Tone', { Gain: 0.75 }).vst('Rustel Fixture', { gain: 0.25 })";
                prepare_score_plugins(source, Language::Strudel, &AtomicBool::new(false)).unwrap();
                let mut session = Session::with_config(
                    SessionConfig::default()
                        .with_sample_rate(48_000)
                        .with_cps(1.0)
                        .with_horizon(1.0),
                )
                .unwrap();
                session.enable_default_samples().unwrap();
                let cancelled = AtomicBool::new(false);
                session
                    .evaluate_cancellable(source, Language::Strudel, &cancelled)
                    .unwrap();
                host.wait_idle();
                let events = session.schedule_audio_through(0.0, 1.0, 48_000).unwrap();
                assert!(!events.is_empty(), "the VST score must schedule notes");
                let mut onsets = events
                    .into_iter()
                    .map(|event| {
                        let mut onset = OnsetEvent::new(
                            event.target_frame,
                            event.freq_hz,
                            event.gain,
                            event.duration_secs,
                        )
                        .with_controls(event.controls);
                        onset.onset_lead = event.onset_lead;
                        onset
                    })
                    .collect::<Vec<_>>();
                let original_chain = onsets[0].controls.insert_chain();
                let mut backend = ScalarBackend::prepared(48_000, 64).unwrap();
                let editors =
                    prepare_interactive_inserts(&mut backend, &mut onsets, 48_000, &cancelled)
                        .unwrap();
                assert_eq!(
                    editors.len(),
                    2,
                    "instrument and effect each have an editor"
                );
                assert_ne!(onsets[0].controls.insert_chain(), original_chain);
                assert_eq!(editors[0].slot.chain, editors[1].slot.chain);
                backend.prepare_finite_playback(&onsets).unwrap();
                for onset in onsets {
                    assert!(backend.try_note_prepared(onset.into_prepared()));
                }
                let mut peak = 0.0_f32;
                let mut pcm = [0.0; 128];
                for _ in 0..100 {
                    backend.process_block(&mut pcm, 64);
                    peak = pcm.iter().fold(peak, |peak, value| peak.max(value.abs()));
                }
                assert!(
                    peak > 0.001,
                    "the playing instances must produce audible audio"
                );
                assert_eq!(backend.missing_insert_events(), 0);
                backend.reset_at(48_000);
                assert_eq!(editors.len(), 2, "transport reset retains editor access");
                drop((backend, session, editors));
                host.wait_idle();
                let _ = std::fs::remove_dir_all(root);
            })
            .unwrap()
            .join()
            .unwrap();
    }
}

#[cfg(test)]
mod midi_routing_tests {
    use super::*;
    use rustel_engine::QUERY_WORKER_STACK_BYTES;

    fn compile_on_worker(source: &'static str) -> Result<Box<PreparedPlan>, String> {
        std::thread::Builder::new()
            .stack_size(QUERY_WORKER_STACK_BYTES)
            .spawn(move || {
                compile(
                    source,
                    48_000,
                    120.0,
                    2,
                    4,
                    false,
                    "",
                    "",
                    &AtomicBool::new(false),
                )
            })
            .expect("compiler test worker")
            .join()
            .expect("compiler test thread")
    }

    #[test]
    fn parses_explicit_midi_targets() {
        assert_eq!(
            midi_target("// MIDI target: vsti \"Serum 2\"\n$: note('c4').vst('Arp')")
                .expect("target parses"),
            Some(HostedMidiTarget::Vsti("Serum 2".into()))
        );
        assert_eq!(
            midi_target("// MIDI target: csound \"triangle organ\"").expect("target parses"),
            Some(HostedMidiTarget::Csound("triangle organ".into()))
        );
        assert_eq!(
            midi_target("// MIDI target: rustel \"supersaw\"").expect("target parses"),
            Some(HostedMidiTarget::Rustel(RustelMidiSynth::Supersaw))
        );
        assert_eq!(
            midi_target("// MIDI target: sample \"bd\"").expect("target parses"),
            Some(HostedMidiTarget::Sample("bd".into()))
        );
        assert_eq!(
            midi_target("// MIDI target: wavetable \"wt_x\"").expect("target parses"),
            Some(HostedMidiTarget::Wavetable("wt_x".into()))
        );
        assert_eq!(
            midi_target("// MIDI target: graph sine(sFreq).mul(0.2).out()").expect("target parses"),
            Some(HostedMidiTarget::Graph("sine(sFreq).mul(0.2).out()".into()))
        );
        assert!(midi_target("// MIDI target: vsti \"\"").is_err());
        assert!(midi_target("// MIDI target: rustel \"unknown\"").is_err());
        assert!(midi_target("// MIDI target: vsti \"one\"\n// MIDI target: vsti \"two\"").is_err());
    }

    #[test]
    fn parses_channel_specific_csound_midi_routes() {
        let routes = csound_midi_routes(
            "// MIDI route: channel 1 csound \"kick\"\n// MIDI route: channel 2 csound \"snare\"\n// MIDI route: channel 3 csound \"closed_hat\"",
        )
        .expect("drum routes parse");
        assert_eq!(
            routes,
            [
                crate::live_csound::MidiTargetRoute {
                    channel: Some(1),
                    target: "kick".into()
                },
                crate::live_csound::MidiTargetRoute {
                    channel: Some(2),
                    target: "snare".into()
                },
                crate::live_csound::MidiTargetRoute {
                    channel: Some(3),
                    target: "closed_hat".into()
                }
            ]
        );
        assert!(csound_midi_routes("// MIDI route: channel 0 csound \"kick\"").is_err());
        assert!(
            csound_midi_routes(
                "// MIDI route: channel 1 csound \"kick\"\n// MIDI route: channel 1 csound \"snare\""
            )
            .is_err()
        );
        assert!(csound_midi_routes("// MIDI route: channel 1 vsti \"Other synth\"").is_err());
    }

    #[test]
    fn parses_a_single_live_midi_source_marker() {
        assert_eq!(
            live_midi_source("// LIVE MIDI SOURCE: \"MIDI \\\"Generator\\\"\""),
            Ok(Some("MIDI \"Generator\"".into()))
        );
        assert!(
            live_midi_source(
                "// LIVE MIDI SOURCE: \"Generator A\"\n// LIVE MIDI SOURCE: \"Generator B\""
            )
            .is_err()
        );
        assert!(live_midi_source("// LIVE MIDI SOURCE: not-json").is_err());
    }

    #[test]
    fn parses_a_single_daw_midi_input_marker() {
        assert!(has_host_midi_input("// HOST MIDI INPUT").expect("marker parses"));
        assert!(
            has_host_midi_input("// HOST MIDI INPUT\n// HOST MIDI INPUT").is_err(),
            "duplicate host MIDI input markers should be rejected"
        );
        assert!(!has_host_midi_input("$: note('c4')").expect("no marker parses"));
    }

    #[test]
    fn daw_midi_input_builds_a_live_rustel_synth_plan() {
        let plan = compile_on_worker("// HOST MIDI INPUT\n// MIDI target: rustel \"triangle\"")
            .expect("DAW MIDI input plan");
        assert!(plan.host_midi_input);
        assert!(plan.rendered_phrase.is_none());
        assert_eq!(plan.hosted_midi_synth, RustelMidiSynth::Triangle);
        assert_eq!(plan.rendered_source, Some("DAW MIDI → Rustel synth"));
    }

    #[test]
    fn daw_midi_input_prepares_a_live_rustel_sample_template() {
        let plan = compile_on_worker("// HOST MIDI INPUT\n// MIDI target: sample \"bd\"")
            .expect("DAW MIDI sample plan");
        assert!(plan.host_midi_input);
        assert!(plan.host_midi_backend.is_some());
        let templates = plan
            .host_midi_templates
            .as_ref()
            .expect("MIDI sample templates");
        let low = templates[36].as_ref().expect("low sample note");
        let high = templates[60].as_ref().expect("high sample note");
        assert!(low.sample.is_some());
        assert!(high.sample.is_some());
        assert_ne!(
            low.sample.as_ref().map(|sample| sample.playback_rate),
            high.sample.as_ref().map(|sample| sample.playback_rate),
            "sample templates should preserve MIDI pitch"
        );
    }

    #[test]
    fn daw_midi_input_prepares_a_live_kabelsalat_template() {
        let plan = compile_on_worker(
            "// HOST MIDI INPUT\n// MIDI target: graph sine(sFreq).mul(0.2).out()",
        )
        .expect("DAW MIDI graph plan");
        assert!(plan.host_midi_input);
        assert!(plan.host_midi_backend.is_some());
        assert!(
            plan.host_midi_templates
                .as_ref()
                .and_then(|templates| templates.get(60))
                .is_some_and(|template| {
                    template
                        .as_ref()
                        .is_some_and(|template| template.controls.kabel.is_some())
                })
        );
    }

    #[test]
    fn free_running_midi_source_builds_a_live_rustel_synth_plan() {
        let plan = compile(
            "// LIVE MIDI SOURCE: \"MIDI Generator\"\n// MIDI target: rustel \"triangle\"",
            48_000,
            120.0,
            2,
            4,
            false,
            "",
            "",
            &AtomicBool::new(false),
        )
        .expect("live MIDI source plan");
        assert!(plan.rendered_phrase.is_none());
        assert_eq!(plan.hosted_midi_synth, RustelMidiSynth::Triangle);
        assert_eq!(plan.rendered_source, Some("Free-running MIDI VST3"));
    }

    #[test]
    fn live_midi_source_requires_a_supported_live_target() {
        let error = match compile(
            "// LIVE MIDI SOURCE: \"MIDI Generator\"\n// MIDI target: sample \"bd\"",
            48_000,
            120.0,
            2,
            4,
            false,
            "",
            "",
            &AtomicBool::new(false),
        ) {
            Err(error) => error,
            Ok(_) => panic!("live sample target should be rejected"),
        };
        assert!(error.contains("Rustel synth, hosted VSTi, or Csound"));
    }

    #[test]
    fn live_csound_target_requires_native_csound_permission() {
        let error = match compile(
            "// LIVE MIDI SOURCE: \"MIDI Generator\"\n// MIDI target: csound \"fm_voice\"",
            48_000,
            120.0,
            2,
            4,
            false,
            "",
            "",
            &AtomicBool::new(false),
        ) {
            Err(error) => error,
            Ok(_) => panic!("live Csound must require explicit permission"),
        };
        assert!(error.contains("Enable Csound support"));
    }

    #[test]
    fn live_csound_channel_routes_require_native_csound_permission() {
        let error = match compile(
            "// LIVE MIDI SOURCE: \"Logo MIDI\"\n// MIDI route: channel 1 csound \"kick\"\n// MIDI route: channel 2 csound \"snare\"",
            48_000,
            120.0,
            2,
            4,
            false,
            "",
            "",
            &AtomicBool::new(false),
        ) {
            Err(error) => error,
            Ok(_) => panic!("live channel routing must require explicit Csound permission"),
        };
        assert!(error.contains("Enable Csound support"));
    }

    #[test]
    fn live_csound_channel_routes_require_a_live_midi_source() {
        let error = match compile(
            "// MIDI route: channel 1 csound \"kick\"",
            48_000,
            120.0,
            2,
            4,
            true,
            "",
            "",
            &AtomicBool::new(false),
        ) {
            Err(error) => error,
            Ok(_) => panic!("channel routes without a live source should be rejected"),
        };
        assert!(error.contains("need a live MIDI VST3 source"));
    }

    #[test]
    fn pairs_generated_notes_by_channel_and_pitch() {
        let events = [
            PreparedMidiEvent {
                frame: 12,
                channel: 0,
                note: 60,
                velocity: 0.75,
                is_note_on: true,
            },
            PreparedMidiEvent {
                frame: 20,
                channel: 1,
                note: 60,
                velocity: 0.5,
                is_note_on: true,
            },
            PreparedMidiEvent {
                frame: 48,
                channel: 0,
                note: 60,
                velocity: 0.0,
                is_note_on: false,
            },
            PreparedMidiEvent {
                frame: 72,
                channel: 1,
                note: 60,
                velocity: 0.0,
                is_note_on: false,
            },
        ];
        let notes = pair_midi_notes(&events, 100);
        assert_eq!(notes.len(), 2);
        assert_eq!(notes[0].start, 12);
        assert_eq!(notes[0].length, 36);
        assert_eq!(notes[0].velocity, 0.75);
        assert_eq!(notes[1].start, 20);
        assert_eq!(notes[1].length, 52);
        assert_eq!(notes[1].velocity, 0.5);
    }

    #[test]
    fn closes_unreleased_generated_notes_before_the_phrase_wraps() {
        let mut events = vec![PreparedMidiEvent {
            frame: 30,
            channel: 0,
            note: 64,
            velocity: 0.8,
            is_note_on: true,
        }];
        close_midi_notes_at_phrase_end(&mut events, 100);
        assert_eq!(events.len(), 2);
        assert!(!events[1].is_note_on);
        assert_eq!(events[1].frame, 99);
        assert_eq!(pair_midi_notes(&events, 100)[0].length, 69);
    }

    #[test]
    fn creates_a_timed_csound_pattern_from_captured_midi() {
        let source = csound_midi_source(
            "triangle organ",
            &[MidiTargetNote {
                start: 25,
                length: 50,
                pitch: 60,
                velocity: 0.75,
            }],
            2,
            100,
        )
        .expect("target pattern");
        assert!(source.contains("note(60).csoundm(\"triangle organ\")"));
        assert!(
            source
                .contains(".gain(0.75000000).slow(2).late(0.500000000000).legato(0.500000000000)")
        );
    }

    #[test]
    fn creates_timed_sample_wavetable_and_graph_patterns_from_midi() {
        let note = MidiTargetNote {
            start: 25,
            length: 50,
            pitch: 60,
            velocity: 0.75,
        };
        let sample = rustel_midi_source(
            &HostedMidiTarget::Sample("bd".into()),
            std::slice::from_ref(&note),
            2,
            100,
        )
        .expect("sample target");
        assert!(sample.contains("note(60).s(\"bd\")"));
        assert!(sample.contains(".gain(0.75000000).slow(2).late(0.500000000000)"));

        let wavetable = rustel_midi_source(
            &HostedMidiTarget::Wavetable("wt_x".into()),
            std::slice::from_ref(&note),
            2,
            100,
        )
        .expect("wavetable target");
        assert!(wavetable.contains("note(60).s(\"wt_x\")"));

        let graph = rustel_midi_source(
            &HostedMidiTarget::Graph("sine(sFreq).mul(0.2).out()".into()),
            &[note],
            2,
            100,
        )
        .expect("graph target");
        assert!(graph.contains("K(sine(sFreq).mul(0.2).out()).note(60)"));
        assert!(graph.contains(".legato(0.500000000000)"));
    }

    #[test]
    fn bundled_sample_and_graph_midi_patterns_render() {
        std::thread::Builder::new()
            .stack_size(QUERY_WORKER_STACK_BYTES)
            .spawn(|| {
                let note = MidiTargetNote {
                    start: 0,
                    length: 24_000,
                    pitch: 60,
                    velocity: 0.8,
                };
                for target in [
                    HostedMidiTarget::Sample("bd".into()),
                    HostedMidiTarget::Graph("sine(sFreq).mul(0.2).out()".into()),
                ] {
                    let source =
                        rustel_midi_source(&target, std::slice::from_ref(&note), 1, 48_000)
                            .expect("Rustel target pattern");
                    let mut session = Session::with_config(
                        SessionConfig::default()
                            .with_sample_rate(48_000)
                            .with_cps(1.0)
                            .with_horizon(1.0),
                    )
                    .expect("session");
                    session
                        .evaluate_cancellable(&source, Language::Strudel, &AtomicBool::new(false))
                        .expect("target score evaluates");
                    session.retime(0.0, 1.0, 0.0);
                    let pcm = session.render_pcm(1.0).expect("target renders");
                    assert_eq!(pcm.len(), 96_000);
                    assert!(
                        pcm.iter().any(|sample| sample.abs() > 0.001),
                        "{target:?} MIDI target should produce audio"
                    );
                }
            })
            .expect("render test worker")
            .join()
            .expect("render test");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustel_engine::{QUERY_WORKER_STACK_BYTES, audio::AudioBackend};

    #[test]
    fn recognizes_mondo_vst_and_vsti_pipeline_names() {
        assert_eq!(
            mondo_vst_names(
                r#"note [c2 eb2] # vsti "Serum 2" # vst ott # vst "Valhalla Supermassive""#
            ),
            ["Serum 2", "ott", "Valhalla Supermassive"]
        );
        assert_eq!(
            score_vst_names(
                r#"note [c2 eb2] # vsti "Serum 2" # vst ott"#,
                Language::Mondo
            ),
            ["Serum 2", "ott"]
        );
    }

    #[test]
    fn reads_patch_midi_effect_metadata_and_normalized_parameters() {
        let source = r#"// MIDI target: vsti "Mercury-4"
// MIDI effect: {"plugin":"Room Verb","parameters":"{ \"mix\": 0.375 }"}
"#;
        let effects = midi_target_effects(source).expect("effect metadata parses");
        assert_eq!(
            effects,
            [MidiTargetEffect {
                plugin: "Room Verb".into(),
                parameters: r#"{ "mix": 0.375 }"#.into(),
            }]
        );
        assert_eq!(
            effect_parameter_assignments(&effects[0].parameters).expect("parameters parse"),
            [("mix".into(), 0.375)]
        );
    }

    #[test]
    fn rejects_invalid_patch_effect_parameters() {
        assert!(effect_parameter_assignments("{ mix: 1.5 }").is_err());
        assert!(effect_parameter_assignments("{ mix: NaN }").is_err());
        assert!(midi_target_effects("// MIDI effect: not-json").is_err());
    }

    #[test]
    fn prepares_mondo_and_mini_scores_with_the_selected_language() {
        std::thread::Builder::new()
            .stack_size(QUERY_WORKER_STACK_BYTES)
            .spawn(|| {
                let cancelled = AtomicBool::new(false);
                let mondo = compile_with_language(
                    "note [c4 e4 g4]",
                    Language::Mondo,
                    48_000,
                    120.0,
                    1,
                    4,
                    false,
                    "",
                    "",
                    &cancelled,
                )
                .expect("Mondo score should prepare");
                assert_eq!(mondo.notes.len(), 3);

                let mini = compile_with_language(
                    "bd [bd bd]",
                    Language::Mini,
                    48_000,
                    120.0,
                    1,
                    4,
                    false,
                    "",
                    "",
                    &cancelled,
                )
                .expect("Mini-notation score should prepare");
                assert!(!mini.notes.is_empty());
            })
            .expect("language compiler worker")
            .join()
            .expect("language compile test");
    }

    #[test]
    fn prepares_audible_synth_notes_and_refuses_invalid_javascript() {
        std::thread::Builder::new()
            .stack_size(QUERY_WORKER_STACK_BYTES)
            .spawn(|| {
                let cancelled = AtomicBool::new(false);
                assert!(
                    compile(
                        "not_a_function()",
                        48_000,
                        120.0,
                        1,
                        4,
                        false,
                        "",
                        "",
                        &cancelled
                    )
                    .is_err()
                );
                assert!(
                    compile(
                        r#"note("c3").csound("triangle")"#,
                        48_000,
                        120.0,
                        1,
                        4,
                        false,
                        "",
                        "",
                        &cancelled
                    )
                    .is_err(),
                    "native Csound scores must be refused unless the user opts in"
                );
                let mut plan = compile(
                    r#"note("c4 e4 g4 c5").s("sine").gain(0.2)"#,
                    48_000,
                    120.0,
                    1,
                    4,
                    false,
                    "",
                    "",
                    &cancelled,
                )
                .expect("valid score");
                assert_eq!(plan.notes.len(), 4);
                assert!((plan.notes[1].beat - 1.0).abs() < 0.001);
                let mut note = plan.notes[0].event;
                note.onset_frame = 0;
                assert!(plan.backend.try_note_prepared(note));
                let mut pcm = [0.0_f32; 128];
                let mut peak = 0.0_f32;
                for _ in 0..100 {
                    plan.backend.process_block(&mut pcm, 64);
                    assert!(pcm.iter().all(|value| value.is_finite()));
                    peak = pcm.iter().fold(peak, |peak, value| peak.max(value.abs()));
                }
                assert!(peak > 0.001, "prepared notes must produce audible PCM");
                assert!(plan.rendered_phrase.is_none());
            })
            .expect("compiler worker")
            .join()
            .expect("audio smoke check");
    }

    #[test]
    fn late_slow_and_legato_preserve_captured_midi_timing() {
        std::thread::Builder::new()
            .stack_size(QUERY_WORKER_STACK_BYTES)
            .spawn(|| {
                let cancelled = AtomicBool::new(false);
                let mut session = Session::with_config(
                    SessionConfig::default()
                        .with_sample_rate(48_000)
                        .with_cps(1.0)
                        .with_horizon(2.0),
                )
                .expect("test session");
                let source = csound_midi_source(
                    "tri",
                    &[MidiTargetNote {
                        start: 24_000,
                        length: 24_000,
                        pitch: 60,
                        velocity: 0.75,
                    }],
                    2,
                    96_000,
                )
                .expect("generated target source")
                .replace(".csoundm(\"tri\")", ".s(\"sine\")");
                session
                    .evaluate_cancellable(&source, Language::Strudel, &cancelled)
                    .expect("timed pattern");
                session.retime(0.0, 1.0, 0.0);
                let events = session
                    .schedule_audio_through(0.0, 2.0, 48_000)
                    .expect("scheduled pattern");
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].target_frame, 24_000);
                assert!((events[0].duration_secs - 0.5).abs() < 0.001);
            })
            .expect("compiler worker")
            .join()
            .expect("timing check");
    }

    #[test]
    fn csound_target_notes_keep_the_loaded_orchestra_across_edits() {
        std::thread::Builder::new()
            .stack_size(QUERY_WORKER_STACK_BYTES)
            .spawn(|| {
                let cancelled = AtomicBool::new(false);
                let mut access = ScoreImportAccess::denied();
                access.permit_csound();
                let mut session = Session::with_config(
                    SessionConfig::default()
                        .with_sample_rate(48_000)
                        .with_cps(1.0)
                        .with_horizon(2.0)
                        .with_score_import_access(access),
                )
                .expect("test session");
                let orchestra = session.evaluate_cancellable(
                    "loadCSound`instr tri\\na1 poscil p5, cpsmidinn(p4)\\nouts a1, a1\\nendin`",
                    Language::Strudel,
                    &cancelled,
                );
                if orchestra
                    .as_ref()
                    .is_err_and(|error| error.to_string().contains("Csound 6 is not available"))
                {
                    eprintln!("Skipping native Csound check: the Csound runtime is not installed.");
                    return;
                }
                orchestra.expect("orchestra definition");
                let source = csound_midi_source(
                    "tri",
                    &[MidiTargetNote {
                        start: 24_000,
                        length: 24_000,
                        pitch: 60,
                        velocity: 0.75,
                    }],
                    2,
                    96_000,
                )
                .expect("target source");
                session
                    .evaluate_cancellable(&source, Language::Strudel, &cancelled)
                    .expect("target score should reuse the orchestra");
                session.retime(0.0, 1.0, 0.0);
                let events = session
                    .schedule_audio_through(0.0, 2.0, 48_000)
                    .expect("scheduled Csound MIDI");
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].target_frame, 24_000);
                assert!((events[0].duration_secs - 0.5).abs() < 0.001);
            })
            .expect("compiler worker")
            .join()
            .expect("Csound snapshot check");
    }

    #[cfg(not(windows))]
    #[test]
    fn vsti_scores_report_the_missing_windows_host_helper() {
        std::thread::Builder::new()
            .stack_size(QUERY_WORKER_STACK_BYTES)
            .spawn(|| {
                let cancelled = AtomicBool::new(false);
                let error = compile(
                    r#"note("c2 e2 g2").vsti("Example instrument")"#,
                    48_000,
                    120.0,
                    1,
                    4,
                    false,
                    "",
                    "",
                    &cancelled,
                )
                .err()
                .expect("the Windows-hosted plugin bundle is unavailable on Linux");
                assert!(error.contains("Windows x64"));
            })
            .expect("compiler worker")
            .join()
            .expect("VST3 score check");
    }

    #[test]
    fn csound_permission_is_off_by_default() {
        assert!(!crate::params::RustelParams::default().allow_csound.value());
    }

    #[test]
    fn playback_free_runs_by_default() {
        assert!(!crate::params::RustelParams::default().follow_host.value());
    }

    #[test]
    fn csound_midi_target_requires_the_csound_opt_in() {
        let cancelled = AtomicBool::new(false);
        let error = match compile(
            "// MIDI target: csound \"triangle\"\nnote(\"c4\").vsti(\"MIDI generator\")",
            48_000,
            120.0,
            1,
            4,
            false,
            "",
            "",
            &cancelled,
        ) {
            Err(error) => error,
            Ok(_) => panic!("Csound target must require explicit permission"),
        };
        assert!(error.contains("Enable Csound support"));
    }
}
