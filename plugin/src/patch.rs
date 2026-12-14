use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const MAX_PATCH_NODES: usize = 64;
pub const MAX_PATCH_CONNECTIONS: usize = 128;
pub const MAX_PATCH_TEXT_BYTES: usize = 16 * 1024;
pub const MAX_PATCH_STATE_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PortKind {
    Midi,
    Audio,
}

impl PortKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Midi => "MIDI",
            Self::Audio => "Audio",
        }
    }

    pub fn color(self) -> [u8; 3] {
        match self {
            Self::Midi => [225, 173, 80],
            Self::Audio => [89, 190, 173],
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpressionSignal {
    Midi,
    Audio,
}

impl ExpressionSignal {
    pub fn port_kind(self) -> PortKind {
        match self {
            Self::Midi => PortKind::Midi,
            Self::Audio => PortKind::Audio,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstrumentKind {
    RustelSynth,
    Sample,
    Wavetable,
    Graph,
    Csound,
    Vsti,
}

impl Default for InstrumentKind {
    fn default() -> Self {
        Self::RustelSynth
    }
}

impl InstrumentKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::RustelSynth => "Rustel synth",
            Self::Sample => "Sample",
            Self::Wavetable => "Wavetable",
            Self::Graph => "KabelSalat graph",
            Self::Csound => "Csound instrument",
            Self::Vsti => "VST3 instrument",
        }
    }

    fn midi_target(&self, value: &str) -> Result<String, String> {
        match self {
            Self::RustelSynth => Ok(format!("rustel {}", js_string_literal(value))),
            Self::Sample => Ok(format!("sample {}", js_string_literal(value))),
            Self::Wavetable => Ok(format!("wavetable {}", js_string_literal(value))),
            Self::Graph => {
                if value.trim().is_empty() {
                    Err("Enter a KabelSalat graph expression.".into())
                } else {
                    Ok(format!("graph {}", value.trim()))
                }
            }
            Self::Csound => Ok(format!("csound {}", js_string_literal(value))),
            Self::Vsti => Ok(format!("vsti {}", js_string_literal(value))),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "node_type", rename_all = "snake_case")]
pub enum PatchNodeKind {
    NotePattern {
        expression: String,
    },
    MidiVst {
        plugin: String,
        is_effect: bool,
    },
    HostMidiInput,
    Instrument {
        instrument: InstrumentKind,
        value: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orc_file: Option<String>,
    },
    Expression {
        signal: ExpressionSignal,
        suffix: String,
    },
    VstEffect {
        plugin: String,
        parameters: String,
    },
    Output,
}

impl PatchNodeKind {
    pub fn title(&self) -> &'static str {
        match self {
            Self::NotePattern { .. } => "Note pattern",
            Self::MidiVst { .. } => "MIDI VST3 source",
            Self::HostMidiInput => "DAW MIDI input",
            Self::Instrument { instrument, .. } => instrument.label(),
            Self::Expression {
                signal: ExpressionSignal::Midi,
                ..
            } => "Pattern expression",
            Self::Expression {
                signal: ExpressionSignal::Audio,
                ..
            } => "Audio expression",
            Self::VstEffect { .. } => "VST3 effect",
            Self::Output => "Audio output",
        }
    }

    pub fn input_kind(&self) -> Option<PortKind> {
        match self {
            Self::NotePattern { .. } => None,
            Self::MidiVst { .. } => Some(PortKind::Midi),
            Self::HostMidiInput => None,
            Self::Instrument { .. } => Some(PortKind::Midi),
            Self::Expression { signal, .. } => Some(signal.port_kind()),
            Self::VstEffect { .. } => Some(PortKind::Audio),
            Self::Output => Some(PortKind::Audio),
        }
    }

    pub fn output_kind(&self) -> Option<PortKind> {
        match self {
            Self::NotePattern { .. } | Self::MidiVst { .. } | Self::HostMidiInput => {
                Some(PortKind::Midi)
            }
            Self::Instrument { .. } | Self::VstEffect { .. } => Some(PortKind::Audio),
            Self::Output => None,
            Self::Expression { signal, .. } => Some(signal.port_kind()),
        }
    }

    fn requires_input(&self) -> bool {
        !matches!(
            self,
            Self::NotePattern { .. } | Self::MidiVst { .. } | Self::HostMidiInput | Self::Output
        )
    }

    fn allows_multiple_inputs(&self) -> bool {
        matches!(self, Self::Output)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PatchNode {
    pub id: u64,
    pub position: [f32; 2],
    pub kind: PatchNodeKind,
    #[serde(default)]
    pub collapsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub midi_channel: Option<u8>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct PatchConnection {
    pub source: u64,
    pub target: u64,
    pub signal: PortKind,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
struct PatchVstEffect {
    plugin: String,
    parameters: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PatchGraph {
    version: u32,
    next_id: u64,
    pub nodes: Vec<PatchNode>,
    pub connections: Vec<PatchConnection>,
}

impl Default for PatchGraph {
    fn default() -> Self {
        let mut graph = Self {
            version: 1,
            next_id: 1,
            nodes: Vec::new(),
            connections: Vec::new(),
        };
        let pattern = graph
            .add_node(
                PatchNodeKind::NotePattern {
                    expression: "note(\"c3 e3 g3 b3\")".into(),
                },
                [14.0, 24.0],
            )
            .expect("default patch node");
        let synth = graph
            .add_node(
                PatchNodeKind::Instrument {
                    instrument: InstrumentKind::RustelSynth,
                    value: "sine".into(),
                    orc_file: None,
                },
                [146.0, 24.0],
            )
            .expect("default patch node");
        let output = graph
            .add_node(PatchNodeKind::Output, [278.0, 24.0])
            .expect("default patch node");
        graph.connect(pattern, synth).expect("default MIDI wire");
        graph.connect(synth, output).expect("default audio wire");
        graph
    }
}

impl PatchGraph {
    pub fn add_node(&mut self, kind: PatchNodeKind, position: [f32; 2]) -> Result<u64, String> {
        if self.nodes.len() >= MAX_PATCH_NODES {
            return Err(format!(
                "A patch can contain up to {MAX_PATCH_NODES} nodes."
            ));
        }
        let mut id = self.next_id.max(1);
        while self.nodes.iter().any(|node| node.id == id) {
            id = id
                .checked_add(1)
                .ok_or_else(|| "No unused patch node IDs remain.".to_owned())?;
        }
        self.next_id = id.saturating_add(1);
        self.nodes.push(PatchNode {
            id,
            position: [finite_position(position[0]), finite_position(position[1])],
            kind,
            collapsed: false,
            midi_channel: None,
        });
        Ok(id)
    }

    pub fn remove_node(&mut self, id: u64) -> bool {
        let original_len = self.nodes.len();
        self.nodes.retain(|node| node.id != id);
        if self.nodes.len() == original_len {
            return false;
        }
        self.connections
            .retain(|connection| connection.source != id && connection.target != id);
        true
    }

    pub fn clear(&mut self) {
        self.nodes.clear();
        self.connections.clear();
        self.next_id = 1;
    }

    pub fn connect(&mut self, source_id: u64, target_id: u64) -> Result<(), String> {
        if source_id == target_id {
            return Err("A node cannot connect to itself.".into());
        }
        let source = self
            .nodes
            .iter()
            .find(|node| node.id == source_id)
            .ok_or_else(|| "The cable source node no longer exists.".to_owned())?;
        let target = self
            .nodes
            .iter()
            .find(|node| node.id == target_id)
            .ok_or_else(|| "The cable destination node no longer exists.".to_owned())?;
        let signal = source
            .kind
            .output_kind()
            .ok_or_else(|| format!("{} has no output port.", source.kind.title()))?;
        let target_signal = target
            .kind
            .input_kind()
            .ok_or_else(|| format!("{} has no input port.", target.kind.title()))?;
        if signal != target_signal {
            return Err(format!(
                "{} output cannot connect to {} input. MIDI and audio cables are different.",
                signal.label(),
                target_signal.label()
            ));
        }
        if self
            .connections
            .iter()
            .any(|wire| wire.source == source_id && wire.target == target_id)
        {
            return Err("Those nodes are already connected.".into());
        }
        if !target.kind.allows_multiple_inputs()
            && self.connections.iter().any(|wire| wire.target == target_id)
        {
            return Err(
                "That input already has a connection. Remove it before adding another.".into(),
            );
        }
        if self.connections.len() >= MAX_PATCH_CONNECTIONS {
            return Err(format!(
                "A patch can contain up to {MAX_PATCH_CONNECTIONS} cables."
            ));
        }
        if self.can_reach(target_id, source_id) {
            return Err(
                "This cable would create a loop. Patch connections must flow forward.".into(),
            );
        }
        self.connections.push(PatchConnection {
            source: source_id,
            target: target_id,
            signal,
        });
        Ok(())
    }

    pub fn disconnect(&mut self, source_id: u64, target_id: u64) -> bool {
        let original_len = self.connections.len();
        self.connections
            .retain(|wire| !(wire.source == source_id && wire.target == target_id));
        self.connections.len() != original_len
    }

    pub fn reconcile_connections(&mut self) -> usize {
        let original_len = self.connections.len();
        let nodes = &self.nodes;
        self.connections.retain(|wire| {
            let source = nodes.iter().find(|node| node.id == wire.source);
            let target = nodes.iter().find(|node| node.id == wire.target);
            matches!(
                (source.and_then(|node| node.kind.output_kind()),
                 target.and_then(|node| node.kind.input_kind())),
                (Some(source_kind), Some(target_kind))
                    if source_kind == target_kind && wire.signal == source_kind
            )
        });
        original_len - self.connections.len()
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!(
                "This patch uses an unsupported saved format (version {}).",
                self.version
            ));
        }
        if self.nodes.is_empty() || self.nodes.len() > MAX_PATCH_NODES {
            return Err(format!(
                "A patch needs nodes and may contain at most {MAX_PATCH_NODES}."
            ));
        }
        if self.connections.len() > MAX_PATCH_CONNECTIONS {
            return Err(format!(
                "A patch may contain at most {MAX_PATCH_CONNECTIONS} cables."
            ));
        }
        let mut ids = HashSet::with_capacity(self.nodes.len());
        for node in &self.nodes {
            if node.id == 0 || !ids.insert(node.id) {
                return Err("Each patch node must have a unique ID.".into());
            }
            if !node.position[0].is_finite() || !node.position[1].is_finite() {
                return Err("A node has an invalid canvas position.".into());
            }
            if node
                .midi_channel
                .is_some_and(|channel| !(1..=16).contains(&channel))
            {
                return Err("Csound MIDI channels must be between 1 and 16.".into());
            }
            if node.midi_channel.is_some()
                && !matches!(
                    node.kind,
                    PatchNodeKind::Instrument {
                        instrument: InstrumentKind::Csound,
                        ..
                    }
                )
            {
                return Err("Only Csound instrument nodes can filter a live MIDI channel.".into());
            }
            validate_node_text(&node.kind)?;
        }
        let output_nodes = self
            .nodes
            .iter()
            .filter(|node| matches!(node.kind, PatchNodeKind::Output))
            .count();
        if output_nodes != 1 {
            return Err("Add exactly one Audio output node to complete the patch.".into());
        }
        let mut incoming = HashMap::<u64, usize>::new();
        let mut seen_wires = HashSet::with_capacity(self.connections.len());
        for wire in &self.connections {
            let source = self
                .nodes
                .iter()
                .find(|node| node.id == wire.source)
                .ok_or_else(|| "A cable points to a missing node.".to_owned())?;
            let target = self
                .nodes
                .iter()
                .find(|node| node.id == wire.target)
                .ok_or_else(|| "A cable points to a missing node.".to_owned())?;
            if source.kind.output_kind() != Some(wire.signal)
                || target.kind.input_kind() != Some(wire.signal)
            {
                return Err(format!(
                    "The cable between {} and {} has incompatible ports.",
                    source.kind.title(),
                    target.kind.title()
                ));
            }
            if !seen_wires.insert((wire.source, wire.target)) {
                return Err("The patch contains a duplicate cable.".into());
            }
            if self.can_reach(wire.target, wire.source) {
                return Err("The patch contains a loop. Connections must flow forward.".into());
            }
            if *incoming.entry(wire.target).or_default() > 0
                && !target.kind.allows_multiple_inputs()
            {
                return Err(format!(
                    "{} has more than one input cable.",
                    target.kind.title()
                ));
            }
            *incoming.entry(wire.target).or_default() += 1;
        }
        for node in &self.nodes {
            if node.kind.requires_input() && incoming.get(&node.id).copied().unwrap_or(0) == 0 {
                return Err(format!(
                    "Connect an input to the {} node.",
                    node.kind.title()
                ));
            }
        }
        for source in &self.nodes {
            if source.kind.output_kind().is_some() && !self.reaches_output(source.id) {
                return Err(format!(
                    "Connect the {} node to the Audio output or remove it.",
                    source.kind.title()
                ));
            }
        }
        let midi_sources = self
            .nodes
            .iter()
            .filter(|node| {
                matches!(
                    node.kind,
                    PatchNodeKind::MidiVst { .. } | PatchNodeKind::HostMidiInput
                )
            })
            .count();
        if midi_sources > 1 {
            return Err(
                "This plugin currently routes one MIDI source per Patch. Keep one MIDI VST3 or DAW MIDI source."
                    .into(),
            );
        }
        let output = self
            .nodes
            .iter()
            .find(|node| matches!(node.kind, PatchNodeKind::Output))
            .expect("validated output");
        if incoming.get(&output.id).copied().unwrap_or(0) == 0 {
            return Err("Connect at least one instrument or effect to Audio output.".into());
        }
        Ok(())
    }

    pub fn generate_code_with_orchestra_root(
        &self,
        orchestra_root: &str,
    ) -> Result<String, String> {
        self.validate()?;
        let output = self
            .nodes
            .iter()
            .find(|node| matches!(node.kind, PatchNodeKind::Output))
            .expect("validated output");
        let mut branches = Vec::new();
        let mut midi_target = None;
        let mut midi_routes = Vec::new();
        let mut midi_effects = Vec::new();
        let mut live_midi_source = None;
        let mut host_midi_input = false;
        for wire in self
            .connections
            .iter()
            .filter(|wire| wire.target == output.id)
        {
            let branch = self.render_node(wire.source, &mut HashSet::new())?;
            if branch.signal != PortKind::Audio {
                return Err("Only audio can connect to Audio output.".into());
            }
            if let Some(target) = branch.midi_target {
                if midi_target.replace(target).is_some() {
                    return Err(
                        "A score can have only one hosted MIDI target. Connect one MIDI source to one instrument."
                            .into(),
                    );
                }
            }
            for route in branch.midi_routes {
                if midi_routes
                    .iter()
                    .any(|(channel, _): &(u8, String)| *channel == route.0)
                {
                    return Err(format!(
                        "MIDI channel {} has more than one Csound target. Give each drum instrument its own channel.",
                        route.0
                    ));
                }
                midi_routes.push(route);
            }
            midi_effects.extend(branch.midi_effects);
            if let Some(source) = branch.live_midi_source {
                if live_midi_source
                    .as_ref()
                    .is_some_and(|existing| existing != &source)
                {
                    return Err("A patch can have only one live MIDI VST3 source.".into());
                }
                live_midi_source.get_or_insert(source);
            }
            host_midi_input |= branch.host_midi_input;
            branches.push(branch.code);
        }
        if !midi_routes.is_empty() && midi_target.is_some() {
            return Err(
                "Use channel-specific routes for every Csound instrument, or use one target for all channels."
                    .into(),
            );
        }
        if live_midi_source.is_some() && branches.iter().any(|code| !code.trim().is_empty()) {
            return Err(
                "A free-running MIDI Patch cannot mix in note-pattern audio branches.".into(),
            );
        }
        if host_midi_input && branches.iter().any(|code| !code.trim().is_empty()) {
            return Err(
                "A DAW MIDI Patch cannot mix with note-pattern audio branches. Connect the MIDI input to one instrument."
                    .into(),
            );
        }
        branches.retain(|code| !code.trim().is_empty());
        branches.sort();
        let body = match branches.as_slice() {
            [] if !midi_routes.is_empty() || midi_target.is_some() => String::new(),
            [] => return Err("Connect at least one instrument to Audio output.".into()),
            [only] => only.clone(),
            many => format!("stack(\n  {}\n)", many.join(",\n  ")),
        };
        let mut lines = Vec::new();
        if let Some(source) = live_midi_source {
            lines.push(format!(
                "// LIVE MIDI SOURCE: {}",
                js_string_literal(&source)
            ));
        }
        if host_midi_input {
            lines.push("// HOST MIDI INPUT".into());
        }
        if !midi_routes.is_empty() {
            midi_routes.sort_by_key(|(channel, target)| (*channel, target.clone()));
            for (channel, target) in midi_routes {
                lines.push(format!(
                    "// MIDI route: channel {channel} csound {}",
                    js_string_literal(&target)
                ));
            }
        } else if let Some(target) = midi_target {
            lines.push(format!("// MIDI target: {target}"));
        }
        for effect in midi_effects {
            lines.push(format!(
                "// MIDI effect: {}",
                serde_json::to_string(&effect)
                    .map_err(|error| format!("Could not generate the MIDI effect: {error}"))?
            ));
        }
        let mut orc_files = self
            .nodes
            .iter()
            .filter_map(|node| match &node.kind {
                PatchNodeKind::Instrument {
                    instrument: InstrumentKind::Csound,
                    orc_file: Some(path),
                    ..
                } => Some(path.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        orc_files.sort_unstable();
        orc_files.dedup();
        for path in orc_files {
            let path = local_orc_path(path, orchestra_root)?;
            lines.push(format!(
                "await loadOrc({});",
                js_string_literal(&format!("local:{path}"))
            ));
        }
        lines.push(body);
        let code = lines.join("\n");
        if code.len() > 128 * 1024 {
            return Err("Generated score exceeds the Rustel score limit of 128 KiB.".into());
        }
        Ok(code)
    }

    pub fn auto_select_unique_csound_orc_instruments(
        &mut self,
        orchestra_root: &str,
    ) -> Result<Vec<String>, String> {
        let mut selected = Vec::new();
        for node in &mut self.nodes {
            let PatchNodeKind::Instrument {
                instrument: InstrumentKind::Csound,
                value,
                orc_file: Some(path),
            } = &mut node.kind
            else {
                continue;
            };
            let current = value.trim().to_owned();
            let relative = local_orc_path(path, orchestra_root)?;
            let load = format!(
                "await loadOrc({});",
                js_string_literal(&format!("local:{relative}"))
            );
            let names =
                crate::live_csound::instrument_names_from_loaded_orcs(&load, orchestra_root)?;
            if names.iter().any(|name| name.eq_ignore_ascii_case(&current)) {
                continue;
            }
            match names.as_slice() {
                [name] => {
                    *value = name.clone();
                    selected.push(name.clone());
                }
                names if names.len() > 1 => {
                    return Err(format!(
                        "The selected ORC declares multiple instruments ({}). Enter one of those names in the Csound block before generating code.",
                        names.join(", ")
                    ));
                }
                _ => {}
            }
        }
        selected.sort_unstable();
        selected.dedup();
        Ok(selected)
    }

    pub fn to_json(&self) -> Result<String, String> {
        if self.nodes.len() > MAX_PATCH_NODES || self.connections.len() > MAX_PATCH_CONNECTIONS {
            return Err("The patch is too large to save.".into());
        }
        let json = serde_json::to_string(self)
            .map_err(|error| format!("Could not save the patch: {error}"))?;
        if json.len() > MAX_PATCH_STATE_BYTES {
            return Err("The patch is too large to save with the plugin state.".into());
        }
        Ok(json)
    }

    pub fn from_json(source: &str) -> Result<Self, String> {
        if source.len() > MAX_PATCH_STATE_BYTES {
            return Err("The saved patch is larger than the supported limit.".into());
        }
        let mut graph: Self = serde_json::from_str(source)
            .map_err(|error| format!("Could not read the saved patch: {error}"))?;
        if graph.version != 1 {
            return Err(format!(
                "The saved patch format version {} is not supported.",
                graph.version
            ));
        }
        if graph.nodes.len() > MAX_PATCH_NODES || graph.connections.len() > MAX_PATCH_CONNECTIONS {
            return Err("The saved patch exceeds the node or cable limit.".into());
        }
        let largest_id = graph.nodes.iter().map(|node| node.id).max().unwrap_or(0);
        graph.next_id = graph.next_id.max(largest_id.saturating_add(1));
        Ok(graph)
    }

    fn render_node(
        &self,
        node_id: u64,
        visiting: &mut HashSet<u64>,
    ) -> Result<GeneratedExpression, String> {
        if !visiting.insert(node_id) {
            return Err("The patch contains a loop.".into());
        }
        let node = self
            .nodes
            .iter()
            .find(|node| node.id == node_id)
            .ok_or_else(|| "The patch references a missing node.".to_owned())?;
        let incoming = self.connections.iter().find(|wire| wire.target == node_id);
        let mut upstream = || {
            let wire = incoming
                .ok_or_else(|| format!("Connect an input to the {} node.", node.kind.title()))?;
            self.render_node(wire.source, visiting)
        };
        let generated = match &node.kind {
            PatchNodeKind::NotePattern { expression } => GeneratedExpression {
                code: expression.trim().to_owned(),
                signal: PortKind::Midi,
                midi_target: None,
                midi_routes: Vec::new(),
                midi_effects: Vec::new(),
                hosted_midi_source: false,
                live_midi_source: None,
                host_midi_input: false,
            },
            PatchNodeKind::MidiVst { plugin, is_effect } => {
                let Some(input_wire) = incoming else {
                    visiting.remove(&node_id);
                    return Ok(GeneratedExpression {
                        code: String::new(),
                        signal: PortKind::Midi,
                        midi_target: None,
                        midi_routes: Vec::new(),
                        midi_effects: Vec::new(),
                        hosted_midi_source: true,
                        live_midi_source: Some(plugin.clone()),
                        host_midi_input: false,
                    });
                };
                let input = self.render_node(input_wire.source, visiting)?;
                if input.signal != PortKind::Midi {
                    return Err("A MIDI VST source needs a MIDI input.".into());
                }
                if input.host_midi_input {
                    return Err(
                        "DAW MIDI input must connect directly to an instrument; live MIDI VST processing is not supported on this route."
                            .into(),
                    );
                }
                let method = if *is_effect { "vst" } else { "vsti" };
                GeneratedExpression {
                    code: format!("({}).{method}({})", input.code, js_string_literal(plugin)),
                    signal: PortKind::Midi,
                    midi_target: input.midi_target,
                    midi_routes: input.midi_routes,
                    midi_effects: input.midi_effects,
                    hosted_midi_source: true,
                    live_midi_source: None,
                    host_midi_input: false,
                }
            }
            PatchNodeKind::HostMidiInput => GeneratedExpression {
                code: String::new(),
                signal: PortKind::Midi,
                midi_target: None,
                midi_routes: Vec::new(),
                midi_effects: Vec::new(),
                hosted_midi_source: true,
                live_midi_source: None,
                host_midi_input: true,
            },
            PatchNodeKind::Instrument {
                instrument, value, ..
            } => {
                let input = upstream()?;
                if input.signal != PortKind::Midi {
                    return Err("An instrument needs a MIDI input.".into());
                }
                if input.hosted_midi_source {
                    if input.midi_target.is_some() || !input.midi_routes.is_empty() {
                        return Err(
                            "Only one MIDI source can feed an instrument in this patch.".into()
                        );
                    }
                    if node.midi_channel.is_some()
                        && input.live_midi_source.is_none()
                        && !input.host_midi_input
                    {
                        return Err(
                            "MIDI channel routing requires a DAW MIDI input or an unconnected, free-running MIDI VST3 source."
                                .into(),
                        );
                    }
                    let midi_channel = if *instrument == InstrumentKind::Csound
                        && (input.live_midi_source.is_some() || input.host_midi_input)
                    {
                        node.midi_channel
                    } else {
                        None
                    };
                    let (midi_target, midi_routes) = if let Some(channel) = midi_channel {
                        (None, vec![(channel, value.trim().to_owned())])
                    } else {
                        (Some(instrument.midi_target(value.trim())?), Vec::new())
                    };
                    GeneratedExpression {
                        code: input.code,
                        signal: PortKind::Audio,
                        midi_target,
                        midi_routes,
                        midi_effects: input.midi_effects,
                        hosted_midi_source: true,
                        live_midi_source: input.live_midi_source,
                        host_midi_input: input.host_midi_input,
                    }
                } else {
                    let code = match instrument {
                        InstrumentKind::RustelSynth
                        | InstrumentKind::Sample
                        | InstrumentKind::Wavetable => {
                            format!("({}).s({})", input.code, js_string_literal(value.trim()))
                        }
                        InstrumentKind::Graph => {
                            format!("K({}).note({})", value.trim(), input.code)
                        }
                        InstrumentKind::Csound => format!(
                            "({}).csoundm({})",
                            input.code,
                            js_string_literal(value.trim())
                        ),
                        InstrumentKind::Vsti => {
                            format!("({}).vsti({})", input.code, js_string_literal(value.trim()))
                        }
                    };
                    GeneratedExpression {
                        code,
                        signal: PortKind::Audio,
                        midi_target: None,
                        midi_routes: Vec::new(),
                        midi_effects: Vec::new(),
                        hosted_midi_source: false,
                        live_midi_source: None,
                        host_midi_input: false,
                    }
                }
            }
            PatchNodeKind::Expression { signal, suffix } => {
                let input = upstream()?;
                let port = signal.port_kind();
                if input.signal != port {
                    return Err(format!(
                        "This expression requires a {} input.",
                        port.label()
                    ));
                }
                if input.host_midi_input && port == PortKind::Midi {
                    return Err(
                        "DAW MIDI input must connect directly to an instrument; score modifiers do not transform live host MIDI."
                            .into(),
                    );
                }
                if (input.midi_target.is_some() || !input.midi_routes.is_empty())
                    && port == PortKind::Audio
                {
                    return Err(
                        "Use a VST3 effect node after a hosted MIDI target; audio expression nodes cannot process that route."
                            .into(),
                    );
                }
                GeneratedExpression {
                    code: format!("({}){}", input.code, suffix.trim()),
                    signal: port,
                    midi_target: input.midi_target,
                    midi_routes: input.midi_routes,
                    midi_effects: input.midi_effects,
                    hosted_midi_source: input.hosted_midi_source,
                    live_midi_source: input.live_midi_source,
                    host_midi_input: input.host_midi_input,
                }
            }
            PatchNodeKind::VstEffect { plugin, parameters } => {
                let input = upstream()?;
                if input.signal != PortKind::Audio {
                    return Err("A VST3 effect needs an audio input.".into());
                }
                if input.midi_target.is_some() || !input.midi_routes.is_empty() {
                    let mut midi_effects = input.midi_effects;
                    midi_effects.push(PatchVstEffect {
                        plugin: plugin.clone(),
                        parameters: parameters.trim().to_owned(),
                    });
                    GeneratedExpression {
                        code: input.code,
                        signal: PortKind::Audio,
                        midi_target: input.midi_target,
                        midi_routes: input.midi_routes,
                        midi_effects,
                        hosted_midi_source: input.hosted_midi_source,
                        live_midi_source: input.live_midi_source,
                        host_midi_input: input.host_midi_input,
                    }
                } else {
                    let parameters = parameters.trim();
                    let args = if parameters.is_empty() {
                        js_string_literal(plugin)
                    } else {
                        format!("{}, {parameters}", js_string_literal(plugin))
                    };
                    GeneratedExpression {
                        code: format!("({}).vst({args})", input.code),
                        signal: PortKind::Audio,
                        midi_target: None,
                        midi_routes: Vec::new(),
                        midi_effects: Vec::new(),
                        hosted_midi_source: false,
                        live_midi_source: None,
                        host_midi_input: false,
                    }
                }
            }
            PatchNodeKind::Output => {
                return Err("Audio output is the end of a patch, not a source.".into());
            }
        };
        visiting.remove(&node_id);
        Ok(generated)
    }

    fn can_reach(&self, start: u64, target: u64) -> bool {
        let mut visited = HashSet::new();
        let mut pending = vec![start];
        while let Some(current) = pending.pop() {
            if current == target {
                return true;
            }
            if visited.insert(current) {
                pending.extend(
                    self.connections
                        .iter()
                        .filter(|wire| wire.source == current)
                        .map(|wire| wire.target),
                );
            }
        }
        false
    }

    fn reaches_output(&self, source: u64) -> bool {
        let mut visited = HashSet::new();
        let mut pending = vec![source];
        while let Some(current) = pending.pop() {
            if self
                .nodes
                .iter()
                .any(|node| node.id == current && matches!(node.kind, PatchNodeKind::Output))
            {
                return true;
            }
            if visited.insert(current) {
                pending.extend(
                    self.connections
                        .iter()
                        .filter(|wire| wire.source == current)
                        .map(|wire| wire.target),
                );
            }
        }
        false
    }
}

struct GeneratedExpression {
    code: String,
    signal: PortKind,
    midi_target: Option<String>,
    midi_routes: Vec<(u8, String)>,
    midi_effects: Vec<PatchVstEffect>,
    hosted_midi_source: bool,
    live_midi_source: Option<String>,
    host_midi_input: bool,
}

fn validate_node_text(kind: &PatchNodeKind) -> Result<(), String> {
    let mut values: Vec<&str> = match kind {
        PatchNodeKind::NotePattern { expression } => vec![expression],
        PatchNodeKind::MidiVst { plugin, .. } => vec![plugin],
        PatchNodeKind::HostMidiInput => Vec::new(),
        PatchNodeKind::Instrument { value, .. } => vec![value],
        PatchNodeKind::Expression { suffix, .. } => vec![suffix],
        PatchNodeKind::VstEffect { plugin, parameters } => vec![plugin, parameters],
        PatchNodeKind::Output => Vec::new(),
    };
    if let PatchNodeKind::Instrument {
        orc_file: Some(path),
        ..
    } = kind
    {
        values.push(path);
    }
    for value in values {
        if value.len() > MAX_PATCH_TEXT_BYTES {
            return Err(format!(
                "Node text exceeds the {MAX_PATCH_TEXT_BYTES}-byte limit."
            ));
        }
        if value.chars().any(char::is_control) {
            return Err("Node values cannot contain control characters.".into());
        }
    }
    match kind {
        PatchNodeKind::NotePattern { expression } if expression.trim().is_empty() => {
            Err("Enter a note pattern expression.".into())
        }
        PatchNodeKind::MidiVst { plugin, .. } | PatchNodeKind::VstEffect { plugin, .. }
            if plugin.trim().is_empty() =>
        {
            Err("Enter a scanned VST3 plugin name.".into())
        }
        PatchNodeKind::Instrument {
            instrument, value, ..
        } if value.trim().is_empty() => Err(format!(
            "Enter a value for the {} node.",
            instrument.label()
        )),
        PatchNodeKind::Instrument {
            instrument,
            orc_file: Some(_),
            ..
        } if *instrument != InstrumentKind::Csound => {
            Err("An ORC file can only be attached to a Csound instrument.".into())
        }
        PatchNodeKind::Instrument {
            instrument: InstrumentKind::Csound,
            orc_file: Some(path),
            ..
        } if path.trim().is_empty()
            || std::path::Path::new(path)
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir)) =>
        {
            Err("Choose an ORC file inside the trusted folder before generating this patch.".into())
        }
        PatchNodeKind::Expression { suffix, .. }
            if suffix.trim().is_empty() || !suffix.trim().starts_with('.') =>
        {
            Err("Enter a Rustel method suffix, such as .slow(2) or .gain(0.5).".into())
        }
        PatchNodeKind::VstEffect { parameters, .. }
            if !parameters.trim().is_empty()
                && !(parameters.trim().starts_with('{') && parameters.trim().ends_with('}')) =>
        {
            Err("VST effect parameters must be a literal object such as { mix: 0.5 }.".into())
        }
        _ => Ok(()),
    }
}

fn local_orc_path(path: &str, orchestra_root: &str) -> Result<String, String> {
    let selected_path = std::path::Path::new(path);
    if orchestra_root.trim().is_empty() {
        return Err("Set Trusted .orc folder to the portable Scores folder.".into());
    }
    let root = std::path::Path::new(orchestra_root)
        .canonicalize()
        .map_err(|_| {
            "The Trusted .orc folder is missing. Choose the portable Scores folder.".to_owned()
        })?;
    let absolute = if selected_path.is_absolute() {
        selected_path.to_path_buf()
    } else {
        root.join(selected_path)
    }
    .canonicalize()
    .map_err(|_| "The selected ORC file is missing. Load it again from disk.".to_owned())?;
    absolute
        .strip_prefix(root)
        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
        .map_err(|_| {
            "The selected ORC is outside Trusted .orc folder. Load it again from its folder."
                .to_owned()
        })
}

fn js_string_literal(value: &str) -> String {
    let mut quoted = String::from("\"");
    for character in value.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            character if character.is_control() => quoted.push(' '),
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

fn finite_position(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(-4096.0, 4096.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_folder(name: &str) -> std::path::PathBuf {
        let folder =
            std::env::temp_dir().join(format!("rustel-patch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).expect("create test folder");
        folder
    }

    fn add_audio_effect(graph: &mut PatchGraph, source: u64) -> u64 {
        let effect = graph
            .add_node(
                PatchNodeKind::VstEffect {
                    plugin: "Room Verb".into(),
                    parameters: "{ mix: 0.5 }".into(),
                },
                [400.0, 240.0],
            )
            .expect("effect node");
        let output = graph
            .nodes
            .iter()
            .find(|node| matches!(node.kind, PatchNodeKind::Output))
            .expect("output")
            .id;
        graph.disconnect(source, output);
        graph.connect(source, effect).expect("effect cable");
        graph.connect(effect, output).expect("output cable");
        effect
    }

    #[test]
    fn default_patch_generates_a_note_to_synth_audio_chain() {
        let code = PatchGraph::default()
            .generate_code_with_orchestra_root("")
            .expect("default patch generates");
        assert!(code.contains("note(\"c3 e3 g3 b3\")"));
        assert!(code.contains(".s(\"sine\")"));
    }

    #[test]
    fn audio_chain_generates_instrument_effect_and_output_code() {
        let mut graph = PatchGraph::default();
        let synth = graph
            .nodes
            .iter()
            .find(|node| matches!(node.kind, PatchNodeKind::Instrument { .. }))
            .expect("synth")
            .id;
        add_audio_effect(&mut graph, synth);
        let code = graph
            .generate_code_with_orchestra_root("")
            .expect("audio chain generates");
        assert!(code.contains(".s(\"sine\")"));
        assert!(code.contains(".vst(\"Room Verb\", { mix: 0.5 })"));
    }

    #[test]
    fn hosted_midi_target_can_feed_vst_effects_and_keeps_parameters() {
        let mut graph = PatchGraph::default();
        let note_id = graph
            .nodes
            .iter()
            .find(|node| matches!(node.kind, PatchNodeKind::NotePattern { .. }))
            .expect("note source")
            .id;
        let instrument = graph
            .nodes
            .iter_mut()
            .find(|node| matches!(node.kind, PatchNodeKind::Instrument { .. }))
            .expect("instrument");
        let instrument_id = instrument.id;
        instrument.kind = PatchNodeKind::Instrument {
            instrument: InstrumentKind::Vsti,
            value: "Mercury-4".into(),
            orc_file: None,
        };
        assert!(graph.remove_node(note_id));

        let source = graph
            .add_node(
                PatchNodeKind::MidiVst {
                    plugin: "Logo MIDI".into(),
                    is_effect: false,
                },
                [120.0, 120.0],
            )
            .expect("MIDI source");
        graph
            .connect(source, instrument_id)
            .expect("connect live MIDI to VSTi");
        let effect = add_audio_effect(&mut graph, instrument_id);

        let code = graph
            .generate_code_with_orchestra_root("")
            .expect("MIDI target effect chain generates");
        assert!(code.contains("// LIVE MIDI SOURCE: \"Logo MIDI\""));
        assert!(code.contains("// MIDI target: vsti \"Mercury-4\""));
        assert!(code.contains(&format!(
            "// MIDI effect: {}",
            serde_json::json!({"plugin": "Room Verb", "parameters": "{ mix: 0.5 }"})
        )));
        let output = graph
            .nodes
            .iter()
            .find(|node| matches!(node.kind, PatchNodeKind::Output))
            .expect("output")
            .id;
        assert!(graph.disconnect(effect, output));
    }

    #[test]
    fn selected_csound_orc_is_loaded_before_generated_notes() {
        let mut graph = PatchGraph::default();
        let orchestra_root = test_folder("orc-root");
        let orchestra_path = orchestra_root.join("fm.orc");
        std::fs::write(&orchestra_path, "instr fm_voice\nendin").expect("write orchestra");
        let instrument = graph
            .nodes
            .iter_mut()
            .find(|node| matches!(node.kind, PatchNodeKind::Instrument { .. }))
            .expect("instrument");
        instrument.kind = PatchNodeKind::Instrument {
            instrument: InstrumentKind::Csound,
            value: "fm_voice".into(),
            orc_file: Some(orchestra_path.to_string_lossy().into_owned()),
        };

        let code = graph
            .generate_code_with_orchestra_root(&orchestra_root.to_string_lossy())
            .expect("Csound patch generates");
        assert!(code.starts_with("await loadOrc(\"local:fm.orc\");"));
        assert!(code.contains(".csoundm(\"fm_voice\")"));
        std::fs::remove_dir_all(orchestra_root).expect("remove test folder");
    }

    #[test]
    fn portable_csound_orc_generates_a_bundle_relative_load_path() {
        let mut graph = PatchGraph::default();
        let orchestra_root = test_folder("portable-relative-orc");
        let orchestra_directory = orchestra_root.join("voices");
        std::fs::create_dir_all(&orchestra_directory).expect("create portable ORC folder");
        std::fs::write(orchestra_directory.join("fm.orc"), "instr fm_voice\nendin")
            .expect("write portable orchestra");
        let instrument = graph
            .nodes
            .iter_mut()
            .find(|node| matches!(node.kind, PatchNodeKind::Instrument { .. }))
            .expect("instrument");
        instrument.kind = PatchNodeKind::Instrument {
            instrument: InstrumentKind::Csound,
            value: "fm_voice".into(),
            orc_file: Some("voices/fm.orc".into()),
        };

        let code = graph
            .generate_code_with_orchestra_root(&orchestra_root.to_string_lossy())
            .expect("portable Csound patch generates");

        assert!(code.starts_with("await loadOrc(\"local:voices/fm.orc\");"));
        assert!(!code.contains(&orchestra_root.to_string_lossy().to_string()));
        std::fs::remove_dir_all(orchestra_root).expect("remove portable ORC folder");
    }

    #[test]
    fn selected_csound_orc_keeps_its_subfolder_relative_to_the_trusted_root() {
        let mut graph = PatchGraph::default();
        let orchestra_root = test_folder("orc-subfolder");
        let subfolder = orchestra_root.join("voices");
        std::fs::create_dir_all(&subfolder).expect("create orchestra subfolder");
        let orchestra_path = subfolder.join("fm.orc");
        std::fs::write(&orchestra_path, "instr fm_voice\nendin").expect("write orchestra");
        let instrument = graph
            .nodes
            .iter_mut()
            .find(|node| matches!(node.kind, PatchNodeKind::Instrument { .. }))
            .expect("instrument");
        instrument.kind = PatchNodeKind::Instrument {
            instrument: InstrumentKind::Csound,
            value: "fm_voice".into(),
            orc_file: Some(orchestra_path.to_string_lossy().into_owned()),
        };

        let relative = orchestra_path
            .strip_prefix(&orchestra_root)
            .expect("ORC is under trusted root")
            .to_string_lossy()
            .replace('\\', "/");
        let escaped = js_string_literal(&format!("local:{relative}"));
        let code = graph
            .generate_code_with_orchestra_root(&orchestra_root.to_string_lossy())
            .expect("Csound patch generates");
        assert!(code.starts_with(&format!("await loadOrc({escaped});")));
        std::fs::remove_dir_all(orchestra_root).expect("remove test folder");
    }

    #[test]
    fn hosted_midi_source_targets_an_instrument_and_preserves_note_expression() {
        let mut graph = PatchGraph::default();
        graph.nodes.clear();
        graph.connections.clear();
        let pattern = graph
            .add_node(
                PatchNodeKind::NotePattern {
                    expression: "note(\"c4 e4\")".into(),
                },
                [20.0, 24.0],
            )
            .expect("pattern");
        let source = graph
            .add_node(
                PatchNodeKind::MidiVst {
                    plugin: "MIDI Arpeggiator".into(),
                    is_effect: true,
                },
                [270.0, 24.0],
            )
            .expect("MIDI VST");
        let target = graph
            .add_node(
                PatchNodeKind::Instrument {
                    instrument: InstrumentKind::Vsti,
                    value: "Soft Keys".into(),
                    orc_file: None,
                },
                [520.0, 24.0],
            )
            .expect("instrument");
        let output = graph
            .add_node(PatchNodeKind::Output, [770.0, 24.0])
            .expect("output");
        graph.connect(pattern, source).expect("pattern to MIDI VST");
        graph.connect(source, target).expect("MIDI VST to target");
        graph.connect(target, output).expect("instrument to output");
        let code = graph
            .generate_code_with_orchestra_root("")
            .expect("MIDI graph generates");
        assert!(code.contains("// MIDI target: vsti \"Soft Keys\""));
        assert!(code.contains(".vst(\"MIDI Arpeggiator\")"));
        assert!(code.contains("note(\"c4 e4\")"));
    }

    #[test]
    fn unconnected_midi_source_generates_a_live_free_running_source() {
        let mut graph = PatchGraph::default();
        graph.nodes.clear();
        graph.connections.clear();
        let source = graph
            .add_node(
                PatchNodeKind::MidiVst {
                    plugin: "MIDI Generator".into(),
                    is_effect: true,
                },
                [20.0, 24.0],
            )
            .expect("MIDI VST");
        let target = graph
            .add_node(
                PatchNodeKind::Instrument {
                    instrument: InstrumentKind::RustelSynth,
                    value: "sine".into(),
                    orc_file: None,
                },
                [220.0, 24.0],
            )
            .expect("instrument");
        let output = graph
            .add_node(PatchNodeKind::Output, [420.0, 24.0])
            .expect("output");
        graph.connect(source, target).expect("MIDI VST to target");
        graph.connect(target, output).expect("instrument to output");

        let code = graph
            .generate_code_with_orchestra_root("")
            .expect("free-running MIDI source generates");
        assert!(code.contains("// LIVE MIDI SOURCE: \"MIDI Generator\""));
        assert!(code.contains("// MIDI target: rustel \"sine\""));
        assert!(!code.contains(".vst(\"MIDI Generator\")"));
        assert!(!code.contains("note(\"c3 e3 g3\")"));
    }

    #[test]
    fn logo_midi_patch_evaluates_with_a_rustel_synth_target() {
        let mut graph = PatchGraph::default();
        graph.nodes.clear();
        graph.connections.clear();
        let source = graph
            .add_node(
                PatchNodeKind::MidiVst {
                    plugin: "Logo MIDI".into(),
                    is_effect: true,
                },
                [20.0, 24.0],
            )
            .expect("MIDI VST");
        let target = graph
            .add_node(
                PatchNodeKind::Instrument {
                    instrument: InstrumentKind::RustelSynth,
                    value: "sine".into(),
                    orc_file: None,
                },
                [220.0, 24.0],
            )
            .expect("Rustel synth");
        let output = graph
            .add_node(PatchNodeKind::Output, [420.0, 24.0])
            .expect("output");
        graph
            .connect(source, target)
            .expect("MIDI VST to Rustel synth");
        graph.connect(target, output).expect("synth to output");

        let code = graph
            .generate_code_with_orchestra_root("")
            .expect("free-running MIDI Patch generates");
        let plan = crate::compiler::compile(
            &code,
            48_000,
            120.0,
            4,
            4,
            false,
            "",
            "",
            &std::sync::atomic::AtomicBool::new(false),
        )
        .expect("free-running MIDI Patch evaluates");

        assert_eq!(plan.live_midi_plugin.as_deref(), Some("Logo MIDI"));
        assert_eq!(
            plan.hosted_midi_synth,
            crate::compiler::RustelMidiSynth::Sine
        );
        assert_eq!(plan.rendered_source, Some("Free-running MIDI VST3"));
    }

    #[test]
    fn free_running_midi_source_can_target_a_hosted_vsti() {
        let mut graph = PatchGraph::default();
        graph.nodes.clear();
        graph.connections.clear();
        let source = graph
            .add_node(
                PatchNodeKind::MidiVst {
                    plugin: "Logo MIDI".into(),
                    is_effect: true,
                },
                [20.0, 24.0],
            )
            .expect("MIDI VST");
        let target = graph
            .add_node(
                PatchNodeKind::Instrument {
                    instrument: InstrumentKind::Vsti,
                    value: "Mercury-4".into(),
                    orc_file: None,
                },
                [220.0, 24.0],
            )
            .expect("VSTi instrument");
        let output = graph
            .add_node(PatchNodeKind::Output, [420.0, 24.0])
            .expect("output");
        graph.connect(source, target).expect("MIDI VST to VSTi");
        graph.connect(target, output).expect("VSTi to output");

        let code = graph
            .generate_code_with_orchestra_root("")
            .expect("free-running MIDI to VSTi generates");
        assert!(code.contains("// LIVE MIDI SOURCE: \"Logo MIDI\""));
        assert!(code.contains("// MIDI target: vsti \"Mercury-4\""));
        assert!(!code.contains(".vst(\"Logo MIDI\")"));
        assert!(!code.contains("note(\"c3 e3 g3\")"));
    }

    #[test]
    fn free_running_midi_source_can_target_a_portable_csound_orc() {
        let mut graph = PatchGraph::default();
        graph.nodes.clear();
        graph.connections.clear();
        let source = graph
            .add_node(
                PatchNodeKind::MidiVst {
                    plugin: "Logo MIDI".into(),
                    is_effect: true,
                },
                [20.0, 24.0],
            )
            .expect("MIDI source");
        let target = graph
            .add_node(
                PatchNodeKind::Instrument {
                    instrument: InstrumentKind::Csound,
                    value: "fm_bass".into(),
                    orc_file: Some("fm-bass.orc".into()),
                },
                [220.0, 24.0],
            )
            .expect("Csound instrument");
        let output = graph
            .add_node(PatchNodeKind::Output, [420.0, 24.0])
            .expect("output");
        graph.connect(source, target).expect("MIDI to Csound");
        graph.connect(target, output).expect("Csound to output");

        let scores = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Scores");
        let code = graph
            .generate_code_with_orchestra_root(&scores.to_string_lossy())
            .expect("portable Csound patch generates");
        assert!(code.contains("// LIVE MIDI SOURCE: \"Logo MIDI\""));
        assert!(code.contains("// MIDI target: csound \"fm_bass\""));
        assert!(code.contains("await loadOrc(\"local:fm-bass.orc\");"));
    }

    #[test]
    fn one_live_midi_source_can_route_channels_to_separate_csound_instruments() {
        let mut graph = PatchGraph::default();
        graph.nodes.clear();
        graph.connections.clear();
        let source = graph
            .add_node(
                PatchNodeKind::MidiVst {
                    plugin: "Logo MIDI".into(),
                    is_effect: true,
                },
                [20.0, 24.0],
            )
            .expect("MIDI source");
        let output = graph
            .add_node(PatchNodeKind::Output, [620.0, 24.0])
            .expect("output");
        let scores = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Scores");
        for (channel, instrument, orc_file, y) in [
            (1, "kick", "csound-kick.orc", 24.0),
            (2, "snare", "csound-snare.orc", 160.0),
            (3, "closed_hat", "csound-closed-hat.orc", 296.0),
        ] {
            let target = graph
                .add_node(
                    PatchNodeKind::Instrument {
                        instrument: InstrumentKind::Csound,
                        value: instrument.into(),
                        orc_file: Some(orc_file.into()),
                    },
                    [320.0, y],
                )
                .expect("Csound instrument");
            graph
                .nodes
                .iter_mut()
                .find(|node| node.id == target)
                .expect("target node")
                .midi_channel = Some(channel);
            graph.connect(source, target).expect("MIDI channel cable");
            graph.connect(target, output).expect("audio output cable");
        }

        let code = graph
            .generate_code_with_orchestra_root(&scores.to_string_lossy())
            .expect("channel-routed drum Patch generates");
        assert!(code.contains("// LIVE MIDI SOURCE: \"Logo MIDI\""));
        assert!(code.contains("// MIDI route: channel 1 csound \"kick\""));
        assert!(code.contains("// MIDI route: channel 2 csound \"snare\""));
        assert!(code.contains("// MIDI route: channel 3 csound \"closed_hat\""));
        assert!(code.contains("await loadOrc(\"local:csound-kick.orc\");"));
        assert!(code.contains("await loadOrc(\"local:csound-snare.orc\");"));
        assert!(code.contains("await loadOrc(\"local:csound-closed-hat.orc\");"));

        let json = graph.to_json().expect("save channel assignments");
        let restored = PatchGraph::from_json(&json).expect("restore channel assignments");
        assert_eq!(
            restored
                .nodes
                .iter()
                .filter_map(|node| node.midi_channel)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );

        let second = graph
            .nodes
            .iter_mut()
            .find(|node| {
                matches!(
                    node.kind,
                    PatchNodeKind::Instrument {
                        instrument: InstrumentKind::Csound,
                        ..
                    }
                ) && node.midi_channel == Some(2)
            })
            .expect("second channel target");
        second.midi_channel = Some(1);
        assert!(
            graph
                .generate_code_with_orchestra_root(&scores.to_string_lossy())
                .is_err()
        );
    }

    #[test]
    fn generate_code_uses_the_single_instrument_from_the_selected_orc() {
        let mut graph = PatchGraph::default();
        graph.nodes.clear();
        graph.connections.clear();
        let source = graph
            .add_node(
                PatchNodeKind::MidiVst {
                    plugin: "Logo MIDI".into(),
                    is_effect: true,
                },
                [20.0, 24.0],
            )
            .expect("MIDI source");
        let target = graph
            .add_node(
                PatchNodeKind::Instrument {
                    instrument: InstrumentKind::Csound,
                    value: "triangle".into(),
                    orc_file: Some("fm-bell.orc".into()),
                },
                [220.0, 24.0],
            )
            .expect("Csound instrument");
        let output = graph
            .add_node(PatchNodeKind::Output, [420.0, 24.0])
            .expect("output");
        graph.connect(source, target).expect("MIDI to Csound");
        graph.connect(target, output).expect("Csound to output");

        let scores = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Scores");
        let selected = graph
            .auto_select_unique_csound_orc_instruments(&scores.to_string_lossy())
            .expect("single ORC instrument is selected");
        assert_eq!(selected, ["fm_bell"]);
        assert!(matches!(
            &graph.nodes[1].kind,
            PatchNodeKind::Instrument { value, .. } if value == "fm_bell"
        ));

        let code = graph
            .generate_code_with_orchestra_root(&scores.to_string_lossy())
            .expect("FM Bell patch generates");
        assert!(code.contains("// MIDI target: csound \"fm_bell\""));
        assert!(code.contains("await loadOrc(\"local:fm-bell.orc\");"));
    }

    #[test]
    fn generate_code_replaces_a_stale_csound_target_with_the_selected_orc_instrument() {
        let mut graph = PatchGraph::default();
        graph.nodes.clear();
        graph.connections.clear();
        let source = graph
            .add_node(
                PatchNodeKind::MidiVst {
                    plugin: "Logo MIDI".into(),
                    is_effect: true,
                },
                [20.0, 24.0],
            )
            .expect("MIDI source");
        let target = graph
            .add_node(
                PatchNodeKind::Instrument {
                    instrument: InstrumentKind::Csound,
                    value: "fm_bass".into(),
                    orc_file: Some("fm-bell.orc".into()),
                },
                [220.0, 24.0],
            )
            .expect("Csound instrument");
        let output = graph
            .add_node(PatchNodeKind::Output, [420.0, 24.0])
            .expect("output");
        graph.connect(source, target).expect("MIDI to Csound");
        graph.connect(target, output).expect("Csound to output");

        let scores = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("Scores");
        let selected = graph
            .auto_select_unique_csound_orc_instruments(&scores.to_string_lossy())
            .expect("the selected ORC has one instrument");
        assert_eq!(selected, ["fm_bell"]);
        let code = graph
            .generate_code_with_orchestra_root(&scores.to_string_lossy())
            .expect("Patch generates");
        assert!(code.contains("// MIDI target: csound \"fm_bell\""));
        assert!(code.contains("await loadOrc(\"local:fm-bell.orc\");"));
    }

    #[test]
    fn hosted_midi_can_target_every_supported_instrument_family() {
        let targets = [
            (InstrumentKind::RustelSynth, "sine", "rustel \"sine\""),
            (InstrumentKind::Sample, "bd", "sample \"bd\""),
            (InstrumentKind::Wavetable, "wt_x", "wavetable \"wt_x\""),
            (
                InstrumentKind::Graph,
                "sine(sFreq).mul(0.2).out()",
                "graph sine(sFreq).mul(0.2).out()",
            ),
            (InstrumentKind::Csound, "triangle", "csound \"triangle\""),
            (InstrumentKind::Vsti, "Soft Keys", "vsti \"Soft Keys\""),
        ];
        for (instrument, value, expected_target) in targets {
            let mut graph = PatchGraph::default();
            graph.nodes.clear();
            graph.connections.clear();
            let pattern = graph
                .add_node(
                    PatchNodeKind::NotePattern {
                        expression: "note(\"c4 e4\")".into(),
                    },
                    [20.0, 24.0],
                )
                .expect("pattern");
            let source = graph
                .add_node(
                    PatchNodeKind::MidiVst {
                        plugin: "MIDI Generator".into(),
                        is_effect: false,
                    },
                    [250.0, 24.0],
                )
                .expect("MIDI VST");
            let target = graph
                .add_node(
                    PatchNodeKind::Instrument {
                        instrument,
                        value: value.into(),
                        orc_file: None,
                    },
                    [480.0, 24.0],
                )
                .expect("instrument");
            let output = graph
                .add_node(PatchNodeKind::Output, [710.0, 24.0])
                .expect("output");
            graph.connect(pattern, source).expect("pattern cable");
            graph.connect(source, target).expect("MIDI cable");
            graph.connect(target, output).expect("audio cable");
            let code = graph
                .generate_code_with_orchestra_root("")
                .expect("MIDI route generates");
            assert!(
                code.contains(&format!("// MIDI target: {expected_target}")),
                "missing target {expected_target} in {code}"
            );
            assert!(code.contains(".vsti(\"MIDI Generator\")"));
        }
    }

    #[test]
    fn daw_midi_input_can_target_every_supported_instrument_family() {
        let targets = [
            (InstrumentKind::RustelSynth, "sine", "rustel \"sine\""),
            (InstrumentKind::Sample, "bd", "sample \"bd\""),
            (InstrumentKind::Wavetable, "wt_x", "wavetable \"wt_x\""),
            (
                InstrumentKind::Graph,
                "sine(sFreq).mul(0.2).out()",
                "graph sine(sFreq).mul(0.2).out()",
            ),
            (InstrumentKind::Csound, "triangle", "csound \"triangle\""),
            (InstrumentKind::Vsti, "Soft Keys", "vsti \"Soft Keys\""),
        ];
        for (instrument, value, expected_target) in targets {
            let mut graph = PatchGraph::default();
            graph.nodes.clear();
            graph.connections.clear();
            let host_input = graph
                .add_node(PatchNodeKind::HostMidiInput, [20.0, 24.0])
                .expect("DAW MIDI input");
            let target = graph
                .add_node(
                    PatchNodeKind::Instrument {
                        instrument,
                        value: value.into(),
                        orc_file: None,
                    },
                    [260.0, 24.0],
                )
                .expect("instrument");
            let output = graph
                .add_node(PatchNodeKind::Output, [500.0, 24.0])
                .expect("output");
            graph.connect(host_input, target).expect("MIDI input cable");
            graph.connect(target, output).expect("audio output cable");
            let code = graph
                .generate_code_with_orchestra_root("")
                .expect("DAW MIDI route generates");
            assert!(
                code.contains("// HOST MIDI INPUT"),
                "missing host input in {code}"
            );
            assert!(
                code.contains(&format!("// MIDI target: {expected_target}")),
                "missing target {expected_target} in {code}"
            );
        }
    }

    #[test]
    fn default_patch_generated_score_is_accepted_by_the_rustel_compiler() {
        let code = PatchGraph::default()
            .generate_code_with_orchestra_root("")
            .expect("default patch generates");
        std::thread::Builder::new()
            .stack_size(rustel_engine::QUERY_WORKER_STACK_BYTES)
            .spawn(move || {
                let cancelled = std::sync::atomic::AtomicBool::new(false);
                crate::compiler::compile(&code, 48_000, 120.0, 1, 4, false, "", "", &cancelled)
                    .expect("generated default patch compiles");
            })
            .expect("compiler test worker")
            .join()
            .expect("compiler test");
    }

    #[test]
    fn generated_kabelsalat_instrument_score_is_accepted_by_the_rustel_compiler() {
        let mut graph = PatchGraph::default();
        let instrument = graph
            .nodes
            .iter_mut()
            .find(|node| matches!(node.kind, PatchNodeKind::Instrument { .. }))
            .expect("instrument");
        instrument.kind = PatchNodeKind::Instrument {
            instrument: InstrumentKind::Graph,
            value: "sine(sFreq).mul(0.2).out()".into(),
            orc_file: None,
        };
        let code = graph
            .generate_code_with_orchestra_root("")
            .expect("graph patch generates");
        std::thread::Builder::new()
            .stack_size(rustel_engine::QUERY_WORKER_STACK_BYTES)
            .spawn(move || {
                let cancelled = std::sync::atomic::AtomicBool::new(false);
                crate::compiler::compile(&code, 48_000, 120.0, 1, 4, false, "", "", &cancelled)
                    .expect("generated KabelSalat patch compiles");
            })
            .expect("compiler test worker")
            .join()
            .expect("compiler test");
    }

    #[test]
    fn graph_rejects_incompatible_connections_and_saved_cycles() {
        let mut graph = PatchGraph::default();
        let synth = graph
            .nodes
            .iter()
            .find(|node| matches!(node.kind, PatchNodeKind::Instrument { .. }))
            .expect("synth")
            .id;
        let effect = graph
            .add_node(
                PatchNodeKind::VstEffect {
                    plugin: "Room Verb".into(),
                    parameters: String::new(),
                },
                [400.0, 240.0],
            )
            .expect("effect");
        assert!(graph.connect(synth, effect).is_ok());
        assert!(graph.connect(effect, synth).is_err());
        let note = graph
            .nodes
            .iter()
            .find(|node| matches!(node.kind, PatchNodeKind::NotePattern { .. }))
            .expect("note")
            .id;
        assert!(graph.connect(note, effect).is_err());

        let mut cyclic = PatchGraph::default();
        cyclic.nodes.clear();
        cyclic.connections.clear();
        let first = cyclic
            .add_node(
                PatchNodeKind::Expression {
                    signal: ExpressionSignal::Midi,
                    suffix: ".slow(2)".into(),
                },
                [20.0, 24.0],
            )
            .expect("first transform");
        let second = cyclic
            .add_node(
                PatchNodeKind::Expression {
                    signal: ExpressionSignal::Midi,
                    suffix: ".fast(2)".into(),
                },
                [250.0, 24.0],
            )
            .expect("second transform");
        cyclic
            .add_node(PatchNodeKind::Output, [480.0, 24.0])
            .expect("output");
        cyclic.connections.extend([
            PatchConnection {
                source: first,
                target: second,
                signal: PortKind::Midi,
            },
            PatchConnection {
                source: second,
                target: first,
                signal: PortKind::Midi,
            },
        ]);
        assert!(
            cyclic
                .validate()
                .expect_err("saved loop is refused")
                .contains("loop")
        );
    }

    #[test]
    fn patch_state_round_trips_and_keeps_connections() {
        let mut graph = PatchGraph::default();
        graph.nodes[0].collapsed = true;
        graph.nodes[0].position = [48.0, 72.0];
        graph.nodes[1].position = [284.0, 91.0];
        let saved = graph.to_json().expect("serialize patch");
        assert_eq!(PatchGraph::from_json(&saved).expect("restore patch"), graph);
        let restored = PatchGraph::from_json(&saved).expect("restore saved layout");
        assert_eq!(restored.nodes[0].position, [48.0, 72.0]);
        assert_eq!(restored.nodes[1].position, [284.0, 91.0]);
    }

    #[test]
    fn old_patch_nodes_default_to_expanded() {
        let mut state = serde_json::to_value(PatchGraph::default()).expect("serialize patch");
        let first_node = state["nodes"][0].as_object_mut().expect("node object");
        first_node.remove("collapsed");
        let restored = PatchGraph::from_json(&state.to_string()).expect("restore old patch");
        assert!(!restored.nodes[0].collapsed);
    }

    #[test]
    fn old_csound_instrument_nodes_restore_without_an_orc_file() {
        let node = serde_json::from_str::<PatchNodeKind>(
            r#"{"node_type":"instrument","instrument":"csound","value":"voice"}"#,
        )
        .expect("restore a saved Csound node");
        assert!(matches!(
            node,
            PatchNodeKind::Instrument {
                instrument: InstrumentKind::Csound,
                orc_file: None,
                ..
            }
        ));
    }

    #[test]
    fn cleared_patch_persists_as_an_empty_canvas_and_accepts_new_nodes() {
        let mut graph = PatchGraph::default();
        graph.clear();
        assert!(graph.nodes.is_empty());
        assert!(graph.connections.is_empty());

        let encoded = graph.to_json().expect("save empty canvas");
        let mut restored = PatchGraph::from_json(&encoded).expect("restore empty canvas");
        let note = restored
            .add_node(
                PatchNodeKind::NotePattern {
                    expression: "note(\"c3\")".into(),
                },
                [14.0, 24.0],
            )
            .expect("add a block after clearing");

        assert_eq!(restored.nodes[0].id, note);
        assert_eq!(note, 1);
    }

    #[test]
    fn restore_advances_the_node_id_counter_past_saved_nodes() {
        let mut graph = PatchGraph::default();
        graph.next_id = 1;
        let restored = PatchGraph::from_json(&graph.to_json().expect("serialize patch"))
            .expect("restore patch");
        let mut restored = restored;
        let id = restored
            .add_node(
                PatchNodeKind::NotePattern {
                    expression: "note(\"a3\")".into(),
                },
                [10.0, 10.0],
            )
            .expect("new node");
        assert!(!restored.nodes[..3].iter().any(|node| node.id == id));
    }
}
