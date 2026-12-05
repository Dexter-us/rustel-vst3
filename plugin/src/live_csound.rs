//! Free-running MIDI to a Csound instrument. Csound event preparation stays
//! on a worker; the audio callback only schedules prepared IDs and collects
//! the Csound worker's bounded audio ring.
use crate::{
    compiler::{LiveCsoundCommand, LiveCsoundProcessor},
    live_midi::LiveMidiEvent,
};
use crossbeam_queue::ArrayQueue;
use rustel_csound::{Event, Instrument, Program};
use rustel_engine::audio::OrbitInsert;
use std::{
    collections::VecDeque,
    fs,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

const VOICE_COUNT: usize = 64;
const MIDI_KEY_COUNT: usize = 16 * 128;
const VOICE_TAG_COUNT: u32 = 9_999;
const EVENT_QUEUE_CAPACITY: usize = 4096;
const PREPARE_LEAD_FRAMES: u64 = 1024;
const MAX_ORC_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MidiTargetRoute {
    /// MIDI channel 1–16, or `None` for every channel.
    pub channel: Option<u8>,
    pub target: String,
}

#[derive(Clone)]
struct RuntimeRoute {
    channel: Option<u8>,
    on_name: String,
    off_name: String,
}

#[derive(Clone, Copy)]
enum Incoming {
    Midi {
        event: LiveMidiEvent,
        frame: u64,
        generation: u64,
    },
}

#[derive(Clone, Copy)]
struct ReadyScore {
    id: u64,
    due_frame: u64,
    generation: u64,
}

/// Builds a Csound instance routing every MIDI channel to one named instrument.
pub(crate) fn prepare(
    target: &str,
    score_source: &str,
    orchestra_root: &str,
    sample_rate: u32,
    cancelled: &AtomicBool,
) -> Result<LiveCsoundProcessor, String> {
    prepare_routes(
        &[MidiTargetRoute {
            channel: None,
            target: target.to_owned(),
        }],
        score_source,
        orchestra_root,
        sample_rate,
        cancelled,
    )
}

/// Builds a Csound instance that routes individual incoming channels to instruments.
pub(crate) fn prepare_routes(
    routes: &[MidiTargetRoute],
    score_source: &str,
    orchestra_root: &str,
    sample_rate: u32,
    cancelled: &AtomicBool,
) -> Result<LiveCsoundProcessor, String> {
    if cancelled.load(Ordering::Acquire) {
        return Err("Score evaluation was cancelled.".into());
    }
    if routes.is_empty() {
        return Err("Add at least one Csound MIDI channel route.".into());
    }
    if routes.len() > 16 {
        return Err("Csound live MIDI can route at most one target per MIDI channel.".into());
    }
    let mut channels = std::collections::HashSet::with_capacity(routes.len());
    for route in routes {
        if route
            .channel
            .is_some_and(|channel| !(1..=16).contains(&channel))
        {
            return Err("Csound MIDI routes must use channels 1 through 16.".into());
        }
        if route.channel.is_none() && routes.len() > 1 {
            return Err(
                "A route for all MIDI channels cannot be combined with channel-specific routes."
                    .into(),
            );
        }
        if let Some(channel) = route.channel
            && !channels.insert(channel)
        {
            return Err(format!(
                "MIDI channel {channel} has more than one Csound target."
            ));
        }
        if !valid_instrument_name(&route.target) {
            return Err(
                "Live Csound targets must use instrument names with letters, digits, and underscores."
                    .into(),
            );
        }
    }

    let mut sources = read_loaded_orcs(score_source, orchestra_root)?;
    let mut runtime_routes = Vec::with_capacity(routes.len());
    for route in routes {
        let builtin = is_builtin(&route.target)
            && !sources
                .iter()
                .any(|source| declares_instrument(source, &route.target));
        if sources.is_empty() && !builtin {
            return Err(format!(
                "Live Csound instrument '{}' needs an ORC file loaded with await loadOrc(\"local:...\").",
                route.target
            ));
        }
        if !builtin
            && !sources
                .iter()
                .any(|source| declares_instrument(source, &route.target))
        {
            return Err(format!(
                "The loaded Csound ORC files do not declare an instrument named '{}'.",
                route.target
            ));
        }
        let (on_name, off_name) = helper_names(&sources);
        sources.push(helper_orchestra(
            &route.target,
            builtin,
            &on_name,
            &off_name,
        ));
        runtime_routes.push(RuntimeRoute {
            channel: route.channel,
            on_name,
            off_name,
        });
    }
    if sources.iter().any(|source| source.contains("#include")) {
        return Err(
            "Live Csound cannot resolve ORC #include paths safely. Put the included code in the selected ORC file."
                .into(),
        );
    }

    let program = Program::compile(&sources)
        .map_err(|error| format!("Could not compile the live Csound MIDI routes: {error}"))?;
    let insert = program
        .instance(sample_rate)
        .map_err(|error| format!("Could not start live Csound MIDI routes: {error}"))?;

    let incoming = Arc::new(ArrayQueue::new(EVENT_QUEUE_CAPACITY));
    let ready = Arc::new(ArrayQueue::new(EVENT_QUEUE_CAPACITY));
    let running = Arc::new(AtomicBool::new(true));
    let generation = Arc::new(AtomicU64::new(0));
    let worker_program = program.clone();
    let worker_incoming = Arc::clone(&incoming);
    let worker_ready = Arc::clone(&ready);
    let worker_running = Arc::clone(&running);
    let worker_generation = Arc::clone(&generation);
    let worker = thread::Builder::new()
        .name("rustel-csound-midi".into())
        .spawn(move || {
            prepare_events(
                worker_program,
                worker_incoming,
                worker_ready,
                worker_running,
                worker_generation,
                runtime_routes,
            )
        })
        .map_err(|error| format!("Could not start live Csound MIDI worker: {error}"))?;

    let mut state = LiveCsoundState {
        insert,
        incoming,
        ready,
        running,
        generation,
        worker: Some(worker),
        frame: 0,
    };
    Ok(Box::new(move |command| state.handle(command)))
}

struct LiveCsoundState {
    insert: Box<dyn OrbitInsert>,
    incoming: Arc<ArrayQueue<Incoming>>,
    ready: Arc<ArrayQueue<ReadyScore>>,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    worker: Option<JoinHandle<()>>,
    frame: u64,
}

impl LiveCsoundState {
    fn handle(&mut self, command: LiveCsoundCommand<'_>) -> bool {
        match command {
            LiveCsoundCommand::NoteOn {
                event,
                frame_offset,
            }
            | LiveCsoundCommand::NoteOff {
                event,
                frame_offset,
            } => self
                .incoming
                .push(Incoming::Midi {
                    event,
                    frame: self.frame.saturating_add(u64::from(frame_offset)),
                    generation: self.generation.load(Ordering::Acquire),
                })
                .is_ok(),
            LiveCsoundCommand::Render { left, right } => {
                let generation = self.generation.load(Ordering::Acquire);
                while let Some(score) = self.ready.pop() {
                    if score.generation != generation {
                        continue;
                    }
                    let frames = score
                        .due_frame
                        .saturating_sub(self.frame)
                        .min(u64::from(u32::MAX)) as u32;
                    self.insert.score(score.id, frames);
                }
                self.insert.submit(left, right);
                self.insert.collect(left, right);
                self.frame = self.frame.saturating_add(left.len() as u64);
                true
            }
            LiveCsoundCommand::Reset => {
                self.insert.reset();
                self.generation.fetch_add(1, Ordering::AcqRel);
                while self.ready.pop().is_some() {}
                true
            }
        }
    }
}

impl Drop for LiveCsoundState {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn prepare_events(
    program: Program,
    incoming: Arc<ArrayQueue<Incoming>>,
    ready: Arc<ArrayQueue<ReadyScore>>,
    running: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    routes: Vec<RuntimeRoute>,
) {
    let mut voices = VoiceMap::default();
    let mut current_generation = generation.load(Ordering::Acquire);
    while running.load(Ordering::Acquire) {
        let latest_generation = generation.load(Ordering::Acquire);
        if latest_generation != current_generation {
            voices = VoiceMap::default();
            program.clear_events();
            current_generation = latest_generation;
        }
        let Some(incoming_event) = incoming.pop() else {
            thread::sleep(Duration::from_millis(1));
            continue;
        };
        match incoming_event {
            Incoming::Midi {
                event,
                frame,
                generation: event_generation,
            } if event_generation == current_generation => match event {
                LiveMidiEvent::NoteOn {
                    channel,
                    note,
                    velocity,
                } if velocity.is_finite() && velocity > 0.0 => {
                    let Some(route_index) = route_for_channel(&routes, channel) else {
                        continue;
                    };
                    let started = voices.start(channel, note, route_index);
                    if let Some(stolen) = started.stolen {
                        prepare_note_off(
                            &program,
                            &ready,
                            &routes[stolen.route_index].off_name,
                            stolen,
                            frame,
                            current_generation,
                        );
                    }
                    let midi = format!("{}|{}", velocity.clamp(0.0, 1.0), u16::from(channel) + 1);
                    prepare_score(
                        &program,
                        &ready,
                        Event {
                            instrument: Instrument::Named(routes[route_index].on_name.clone()),
                            p4: f64::from(started.voice.tag),
                            p5: f64::from(note),
                            p6: midi,
                            duration: 0.001,
                        },
                        frame,
                        current_generation,
                    );
                }
                LiveMidiEvent::NoteOn { channel, note, .. }
                | LiveMidiEvent::NoteOff { channel, note } => {
                    if let Some(slot) = voices.stop(channel, note) {
                        prepare_note_off(
                            &program,
                            &ready,
                            &routes[slot.route_index].off_name,
                            slot,
                            frame,
                            current_generation,
                        );
                    }
                }
            },
            Incoming::Midi { .. } => {}
        }
    }
}

fn route_for_channel(routes: &[RuntimeRoute], channel: u8) -> Option<usize> {
    let midi_channel = u16::from(channel.min(15)) + 1;
    routes
        .iter()
        .position(|route| route.channel == Some(midi_channel as u8))
        .or_else(|| routes.iter().position(|route| route.channel.is_none()))
}

#[derive(Clone, Copy)]
struct VoiceSlot {
    slot: usize,
    tag: u32,
    order: u64,
    channel: u8,
    note: u8,
    route_index: usize,
}

struct StartedVoice {
    voice: VoiceSlot,
    stolen: Option<VoiceSlot>,
}

struct VoiceMap {
    slots: [Option<VoiceSlot>; VOICE_COUNT],
    by_key: Vec<VecDeque<usize>>,
    next_tag: u32,
    next_order: u64,
}

impl Default for VoiceMap {
    fn default() -> Self {
        Self {
            slots: [None; VOICE_COUNT],
            by_key: (0..MIDI_KEY_COUNT).map(|_| VecDeque::new()).collect(),
            next_tag: 0,
            next_order: 0,
        }
    }
}

impl VoiceMap {
    fn start(&mut self, channel: u8, note: u8, route_index: usize) -> StartedVoice {
        let index = self
            .slots
            .iter()
            .position(Option::is_none)
            .unwrap_or_else(|| {
                self.slots
                    .iter()
                    .enumerate()
                    .filter_map(|(index, voice)| voice.map(|voice| (index, voice.order)))
                    .min_by_key(|(_, order)| *order)
                    .map_or(0, |(index, _)| index)
            });
        let stolen = self.slots[index];
        if let Some(stolen) = stolen {
            let key = key_index(stolen.channel, stolen.note);
            self.by_key[key].retain(|slot| *slot != stolen.slot);
        }
        self.next_tag = self.next_tag % VOICE_TAG_COUNT + 1;
        self.next_order = self.next_order.saturating_add(1);
        let voice = VoiceSlot {
            slot: index,
            tag: self.next_tag,
            order: self.next_order,
            channel,
            note,
            route_index,
        };
        self.slots[index] = Some(voice);
        self.by_key[key_index(channel, note)].push_back(index);
        StartedVoice { voice, stolen }
    }

    fn stop(&mut self, channel: u8, note: u8) -> Option<VoiceSlot> {
        let index = self.by_key[key_index(channel, note)].pop_front()?;
        self.slots[index].take()
    }
}

fn key_index(channel: u8, note: u8) -> usize {
    usize::from(channel.min(15)) * 128 + usize::from(note.min(127))
}

fn prepare_note_off(
    program: &Program,
    ready: &ArrayQueue<ReadyScore>,
    off_name: &str,
    voice: VoiceSlot,
    frame: u64,
    generation: u64,
) {
    prepare_score(
        program,
        ready,
        Event {
            instrument: Instrument::Named(off_name.to_owned()),
            p4: f64::from(voice.tag),
            p5: 0.0,
            p6: String::new(),
            duration: 0.001,
        },
        frame,
        generation,
    );
}

fn prepare_score(
    program: &Program,
    ready: &ArrayQueue<ReadyScore>,
    event: Event,
    frame: u64,
    generation: u64,
) {
    let Ok(id) = program.prepare(event) else {
        return;
    };
    if ready
        .push(ReadyScore {
            id,
            due_frame: frame.saturating_add(PREPARE_LEAD_FRAMES),
            generation,
        })
        .is_err()
    {
        program.discard(id);
    }
}

fn helper_orchestra(target: &str, builtin: bool, on_name: &str, off_name: &str) -> String {
    let target_setup = if target.bytes().all(|byte| byte.is_ascii_digit()) {
        format!("iTarget = {target}")
    } else {
        format!("iTarget nstrnum \"{target}\"")
    };
    let mut on = format!(
        "instr {on_name}\n  {target_setup}\n  iVoice = iTarget + p4 / 10000\n  Smetadata = p6\n  imetadata = strindex(Smetadata, \"|\")\n  Svelocity = strsub(Smetadata, 0, imetadata)\n  Schannel = strsub(Smetadata, imetadata + 1, strlen(Smetadata))\n  iVelocity strtod Svelocity\n  iChannel strtod Schannel\n"
    );
    if builtin {
        on.push_str(
            "  iFrequency = cpsmidinn(p5)\n  event_i \"i\", iVoice, 0, -1, iFrequency, iVelocity * 0.2, iChannel\n",
        );
    } else {
        on.push_str("  event_i \"i\", iVoice, 0, -1, p5, iVelocity * 127, iChannel\n");
    }
    on.push_str("endin\n");
    on.push_str(&format!(
        "instr {off_name}\n  {target_setup}\n  kVoice = iTarget + p4 / 10000\n  turnoff2 kVoice, 4, 1\nendin\n"
    ));
    on
}

fn helper_names(sources: &[String]) -> (String, String) {
    for suffix in 0..1000 {
        let on = format!("RustelLiveMidiOn{suffix}");
        let off = format!("RustelLiveMidiOff{suffix}");
        if sources.iter().all(|source| {
            !source.contains(&format!("instr {on}")) && !source.contains(&format!("instr {off}"))
        }) {
            return (on, off);
        }
    }
    ("RustelLiveMidiOn".into(), "RustelLiveMidiOff".into())
}

fn valid_instrument_name(name: &str) -> bool {
    if !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit()) {
        return name
            .parse::<u32>()
            .is_ok_and(|number| number > 0 && number <= 1_000_000);
    }
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|first| {
        (first.is_ascii_alphabetic() || first == b'_')
            && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    })
}

fn is_builtin(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "organ" | "triangle" | "pad" | "bow"
    )
}

fn declares_instrument(source: &str, target: &str) -> bool {
    source.lines().any(|line| {
        let line = line.trim_start();
        if !line
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("instr"))
        {
            return false;
        }
        let rest = line[5..].trim_start();
        let declared = rest
            .split(|character: char| character.is_whitespace() || character == ',')
            .next()
            .unwrap_or_default();
        declared.eq_ignore_ascii_case(target)
    })
}

fn read_loaded_orcs(source: &str, orchestra_root: &str) -> Result<Vec<String>, String> {
    let paths = load_orc_specifiers(source)?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let root = PathBuf::from(orchestra_root)
        .canonicalize()
        .map_err(|error| format!("Could not open the trusted Csound folder: {error}"))?;
    let mut sources = Vec::with_capacity(paths.len());
    for specifier in paths {
        let relative = specifier.strip_prefix("local:").ok_or_else(|| {
            "Live Csound requires local: ORC files in the trusted folder.".to_owned()
        })?;
        let relative = Path::new(relative);
        if relative.is_absolute()
            || relative.components().any(|part| {
                matches!(
                    part,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err("A live Csound ORC path must stay inside the trusted folder.".into());
        }
        if relative
            .extension()
            .is_none_or(|extension| !extension.to_string_lossy().eq_ignore_ascii_case("orc"))
        {
            return Err("Live Csound routing requires .orc files, not .csd files.".into());
        }
        let path = root.join(relative).canonicalize().map_err(|error| {
            format!(
                "Could not read Csound ORC '{}': {error}",
                relative.display()
            )
        })?;
        if !path.starts_with(&root) {
            return Err("A live Csound ORC path cannot leave the trusted folder.".into());
        }
        let metadata = fs::metadata(&path).map_err(|error| {
            format!("Could not inspect Csound ORC '{}': {error}", path.display())
        })?;
        if metadata.len() > MAX_ORC_BYTES {
            return Err("Live Csound ORC files are limited to 1 MiB each.".into());
        }
        let contents = fs::read_to_string(&path)
            .map_err(|error| format!("Could not read Csound ORC '{}': {error}", path.display()))?;
        sources.push(contents);
    }
    Ok(sources)
}

pub(crate) fn instrument_names_from_loaded_orcs(
    source: &str,
    orchestra_root: &str,
) -> Result<Vec<String>, String> {
    let sources = read_loaded_orcs(source, orchestra_root)?;
    let mut names = Vec::new();
    for source in &sources {
        for line in source.lines() {
            let line = line.trim_start();
            if !line
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("instr"))
            {
                continue;
            }
            let rest = line[5..].trim_start();
            let name = rest
                .split(|character: char| character.is_whitespace() || character == ',')
                .next()
                .unwrap_or_default();
            if valid_instrument_name(name)
                && !names
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(name))
            {
                names.push(name.to_owned());
            }
        }
    }
    Ok(names)
}

fn load_orc_specifiers(source: &str) -> Result<Vec<String>, String> {
    let mut result = Vec::new();
    let executable = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut rest = executable.as_str();
    while let Some(index) = rest.find("loadOrc") {
        rest = &rest[index + "loadOrc".len()..];
        let Some(open) = rest.find('(') else {
            continue;
        };
        let call = rest[open + 1..].trim_start();
        let Some(quote) = call
            .chars()
            .next()
            .filter(|quote| matches!(quote, '"' | '\''))
        else {
            continue;
        };
        let literal = &call[quote.len_utf8()..];
        let mut escaped = false;
        let mut end = None;
        for (index, character) in literal.char_indices() {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == quote {
                end = Some(index);
                break;
            }
        }
        let Some(end) = end else {
            return Err("Could not read the Csound loadOrc path.".into());
        };
        let encoded = &literal[..end];
        let specifier = if quote == '"' {
            serde_json::from_str::<String>(&format!("\"{encoded}\""))
                .map_err(|_| "The Csound loadOrc path is invalid.".to_owned())?
        } else {
            encoded.replace("\\'", "'").replace("\\\\", "\\")
        };
        if !result.contains(&specifier) {
            result.push(specifier);
        }
        rest = &literal[end + quote.len_utf8()..];
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_slots_pair_note_ons_and_note_offs_by_channel_and_pitch() {
        let mut voices = VoiceMap::default();
        let first = voices.start(0, 60, 2);
        let second = voices.start(1, 60, 1);
        assert_eq!(first.voice.slot, 0);
        assert_eq!(second.voice.slot, 1);
        assert_ne!(first.voice.tag, second.voice.tag);
        let second_off = voices.stop(1, 60).unwrap();
        let first_off = voices.stop(0, 60).unwrap();
        assert_eq!(second_off.slot, 1);
        assert_eq!(second_off.route_index, 1);
        assert_eq!(first_off.slot, 0);
        assert_eq!(first_off.route_index, 2);
    }

    #[test]
    fn live_midi_channel_selects_a_csound_target_or_ignores_unmapped_channels() {
        let routes = vec![
            RuntimeRoute {
                channel: Some(1),
                on_name: "OnKick".into(),
                off_name: "OffKick".into(),
            },
            RuntimeRoute {
                channel: Some(2),
                on_name: "OnSnare".into(),
                off_name: "OffSnare".into(),
            },
            RuntimeRoute {
                channel: Some(3),
                on_name: "OnHat".into(),
                off_name: "OffHat".into(),
            },
        ];

        assert_eq!(route_for_channel(&routes, 0), Some(0));
        assert_eq!(route_for_channel(&routes, 1), Some(1));
        assert_eq!(route_for_channel(&routes, 2), Some(2));
        assert_eq!(route_for_channel(&routes, 15), None);
        assert_eq!(
            route_for_channel(
                &[RuntimeRoute {
                    channel: None,
                    on_name: "OnAll".into(),
                    off_name: "OffAll".into(),
                }],
                15
            ),
            Some(0)
        );
    }

    #[test]
    fn live_csound_routes_reject_duplicate_channels_and_ambiguous_fallbacks() {
        let cancelled = AtomicBool::new(false);
        let duplicate = match prepare_routes(
            &[
                MidiTargetRoute {
                    channel: Some(1),
                    target: "kick".into(),
                },
                MidiTargetRoute {
                    channel: Some(1),
                    target: "snare".into(),
                },
            ],
            "",
            "",
            48_000,
            &cancelled,
        ) {
            Err(error) => error,
            Ok(_) => panic!("duplicate channel targets are ambiguous"),
        };
        assert!(duplicate.contains("more than one Csound target"));

        let fallback = match prepare_routes(
            &[
                MidiTargetRoute {
                    channel: None,
                    target: "kick".into(),
                },
                MidiTargetRoute {
                    channel: Some(2),
                    target: "snare".into(),
                },
            ],
            "",
            "",
            48_000,
            &cancelled,
        ) {
            Err(error) => error,
            Ok(_) => panic!("wildcard and channel-specific targets are ambiguous"),
        };
        assert!(fallback.contains("cannot be combined"));
    }

    #[test]
    fn voice_pool_steals_oldest_slot_and_releases_previous_key() {
        let mut voices = VoiceMap::default();
        for note in 0..VOICE_COUNT as u8 {
            voices.start(0, note, 0);
        }
        let next = voices.start(1, 64, 1);
        assert_eq!(next.voice.slot, 0);
        assert_eq!(
            next.stolen.map(|voice| (voice.channel, voice.note)),
            Some((0, 0))
        );
        assert_eq!(next.stolen.map(|voice| voice.route_index), Some(0));
        assert!(voices.stop(0, 0).is_none());
        assert_eq!(voices.stop(1, 64).unwrap().slot, 0);
    }

    #[test]
    fn target_helper_uses_exact_voice_instances_for_note_off() {
        let source = helper_orchestra("fm_voice", false, "On", "Off");
        assert!(source.contains("nstrnum \"fm_voice\""));
        assert!(source.contains("event_i \"i\", iVoice, 0, -1, p5, iVelocity * 127, iChannel"));
        assert!(source.contains("turnoff2 kVoice, 4, 1"));
        assert!(source.contains("iVoice = iTarget + p4 / 10000"));
        assert!(source.contains("Svelocity = strsub(Smetadata, 0, imetadata)"));
        assert!(source.contains("Schannel = strsub(Smetadata, imetadata + 1, strlen(Smetadata))"));
    }

    #[test]
    fn numeric_instrument_targets_use_numeric_score_ids() {
        let source = helper_orchestra("17", false, "On", "Off");
        assert!(source.contains("iTarget = 17"));
        assert!(!source.contains("nstrnum"));
    }

    #[test]
    fn target_names_follow_csound_instrument_identifier_rules() {
        assert!(valid_instrument_name("fm_voice2"));
        assert!(valid_instrument_name("17"));
        assert!(!valid_instrument_name("fm voice"));
        assert!(!valid_instrument_name("17voice"));
        assert!(!valid_instrument_name("0"));
    }

    #[test]
    fn local_orc_paths_are_found_in_patch_generated_score() {
        assert_eq!(
            load_orc_specifiers(
                "await loadOrc(\"local:sub/fm.orc\");\nnote(\"c4\").csoundm(\"fm_voice\")"
            )
            .unwrap(),
            ["local:sub/fm.orc"]
        );
    }

    #[test]
    fn portable_fm_orchestra_resolves_from_the_scores_folder() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Scores");
        let source = read_loaded_orcs(
            "await loadOrc(\"local:fm-bass.orc\");",
            root.to_str().unwrap(),
        )
        .expect("trusted portable ORC loads");
        assert!(declares_instrument(&source[0], "fm_bass"));
    }

    #[test]
    fn loaded_orc_instrument_names_can_be_used_for_patch_defaults() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Scores");
        let names = instrument_names_from_loaded_orcs(
            "await loadOrc(\"local:fm-bell.orc\");",
            root.to_str().unwrap(),
        )
        .expect("trusted FM Bell ORC loads");
        assert_eq!(names, ["fm_bell"]);
    }

    #[test]
    fn bundled_drum_orcs_declare_their_patch_target_names() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Scores");
        for (file, instrument) in [
            ("csound-kick.orc", "kick"),
            ("csound-snare.orc", "snare"),
            ("csound-closed-hat.orc", "closed_hat"),
        ] {
            let source = format!("await loadOrc(\"local:{file}\");");
            let names = instrument_names_from_loaded_orcs(&source, root.to_str().unwrap())
                .expect("trusted drum ORC loads");
            assert_eq!(names, [instrument]);
        }
    }

    #[test]
    fn live_csound_refuses_orc_path_traversal() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Scores");
        let error = read_loaded_orcs(
            "await loadOrc(\"local:../Cargo.toml\");",
            root.to_str().unwrap(),
        )
        .expect_err("ORC paths must stay under the trusted root");
        assert!(error.contains("stay inside the trusted folder"));
    }

    #[test]
    fn generated_channel_routed_midi_helpers_compile_with_csound_when_available() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Scores");
        let mut sources = read_loaded_orcs(
            "await loadOrc(\"local:csound-kick.orc\");\nawait loadOrc(\"local:csound-snare.orc\");\nawait loadOrc(\"local:csound-closed-hat.orc\");",
            root.to_str().unwrap(),
        )
        .expect("portable drum orchestras load");
        for target in ["kick", "snare", "closed_hat"] {
            let (on_name, off_name) = helper_names(&sources);
            sources.push(helper_orchestra(target, false, &on_name, &off_name));
        }
        if let Err(error) = Program::compile(&sources) {
            if error.contains("Csound 6 is not available") {
                if std::env::var_os("RUSTEL_REQUIRE_CSOUND").is_some() {
                    panic!("the required Csound runtime is unavailable: {error}");
                }
                eprintln!("Skipping live Csound compile check: Csound is not installed.");
                return;
            }
            panic!("generated channel-routed Csound helpers must compile: {error}");
        }
    }
}
