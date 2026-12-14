use crate::{
    engine::{Shared, VstPluginEntry},
    params::RustelParams,
    patch::{
        ExpressionSignal, InstrumentKind, MAX_PATCH_NODES, PatchGraph, PatchNodeKind, PortKind,
    },
};
use copypasta::{ClipboardContext, ClipboardProvider};
use nih_plug::prelude::*;
use nih_plug_egui::{
    EguiState, create_egui_editor,
    egui::{self, Color32, FontId, RichText, TextEdit},
    widgets,
};
use std::{sync::Arc, sync::atomic::Ordering, time::Duration};

#[derive(Default)]
struct ScoreFileUi {
    message: String,
    dialog: Option<ScoreDialog>,
    folder_picker: Option<FolderPicker>,
    csound_editor: Option<CsoundSourceUi>,
    csound_root_initialized: bool,
    vst_folders_loaded: bool,
    editor_selection: Option<std::ops::Range<usize>>,
    pending_insert: Option<String>,
    pending_score_update: Option<(String, usize)>,
    context_vst_target: Option<VstCodeTarget>,
    parameter_popup_open: bool,
    parameter_search: String,
    midi_sample_target: String,
    midi_wavetable_target: String,
    midi_graph_target: String,
    plugin_directory_open: bool,
    plugin_search: String,
    plugin_directory_midi_only: bool,
    user_indexes: Vec<crate::vst_catalog::UserPluginIndex>,
    user_indexes_loaded: bool,
    user_index_plugin_keys: Vec<String>,
    active_user_index: Option<u64>,
    new_user_index_name: String,
    rename_user_index_name: String,
    new_subfolder_name: String,
    subfolder_parent: String,
    delete_user_index_confirm: bool,
    patch_graph: PatchGraph,
    patch_loaded: bool,
    patch_screen: bool,
    patch_wire_from: Option<u64>,
    patch_pan: egui::Vec2,
    patch_message: String,
    patch_add_position: Option<[f32; 2]>,
    clear_patch_confirm: bool,
    add_instrument_kind: InstrumentKind,
}

#[derive(Clone, Debug)]
struct VstCodeTarget {
    name: String,
    kind: VstCallKind,
    name_bytes: std::ops::Range<usize>,
    call_close_byte: usize,
    has_second_argument: bool,
    parameter_object_bytes: Option<std::ops::Range<usize>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VstCallKind {
    Effect,
    Instrument,
}

struct FolderPicker {
    purpose: FolderPickerPurpose,
    directory: Option<std::path::PathBuf>,
    directories: Vec<std::path::PathBuf>,
    selected: Option<std::path::PathBuf>,
    orc_files: Vec<std::path::PathBuf>,
    selected_orc: Option<std::path::PathBuf>,
    error: Option<String>,
}

#[derive(Clone, Copy)]
enum FolderPickerPurpose {
    Vst3,
    CsoundOrc { target_node_id: u64 },
}

struct CsoundSourceUi {
    directory: std::path::PathBuf,
    files: Vec<std::path::PathBuf>,
    selected: Option<std::path::PathBuf>,
    filename: String,
    source: String,
    message: String,
    error: Option<String>,
    confirm_overwrite: bool,
}

enum CsoundSourceAction {
    Close,
    Load(std::path::PathBuf),
    Save(std::path::PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScoreDialogMode {
    Load,
    Save,
}

struct ScoreDialog {
    mode: ScoreDialogMode,
    directory: std::path::PathBuf,
    files: Vec<std::path::PathBuf>,
    selected: Option<std::path::PathBuf>,
    language: crate::score_files::ScoreLanguage,
    filename: String,
    confirm_overwrite: bool,
    error: Option<String>,
}

enum ScoreDialogAction {
    Cancel,
    Load(std::path::PathBuf),
    Save(std::path::PathBuf),
}

pub fn create(params: Arc<RustelParams>, shared: Arc<Shared>) -> Option<Box<dyn Editor>> {
    let state: Arc<EguiState> = params.editor.clone();
    create_egui_editor(
        state,
        ScoreFileUi::default(),
        |ctx, _| {
            ctx.set_visuals(egui::Visuals::dark());
            let mut style = (*ctx.style()).clone();
            style.visuals.selection.bg_fill = Color32::from_rgb(87, 56, 125);
            style.visuals.widgets.active.bg_fill = Color32::from_rgb(112, 75, 164);
            style.spacing.item_spacing = egui::vec2(10.0, 10.0);
            ctx.set_style(style);
        },
        move |ctx, setter, file_ui| {
            ctx.request_repaint_after(Duration::from_millis(50));
            if !file_ui.vst_folders_loaded {
                file_ui.vst_folders_loaded = true;
                let current = params.vst3_folders.lock().clone();
                match crate::portable_vst::shared_folder_setting(&current) {
                    Ok(shared) if shared != current => {
                        *params.vst3_folders.lock() = shared;
                        mark_dirty(setter, &params);
                    }
                    Ok(_) => {}
                    Err(error) => file_ui.message = error,
                }
            }
            if !file_ui.csound_root_initialized {
                file_ui.csound_root_initialized = true;
                if let Ok(scores) = crate::score_files::prepare_scores_directory() {
                    let current_root = params.csound_orchestra_root.lock().clone();
                    if should_use_portable_orchestra_root(&current_root, &scores)
                        && set_trusted_orchestra_root_value(&scores, &params)
                    {
                        mark_dirty(setter, &params);
                    }
                }
            }
            if !file_ui.patch_loaded {
                file_ui.patch_loaded = true;
                let saved_patch = params.patch_graph.lock().clone();
                if !saved_patch.trim().is_empty() {
                    match PatchGraph::from_json(&saved_patch) {
                        Ok(mut graph) => {
                            let has_orc = graph.nodes.iter().any(|node| {
                                matches!(
                                    &node.kind,
                                    PatchNodeKind::Instrument {
                                        instrument: InstrumentKind::Csound,
                                        orc_file: Some(_),
                                        ..
                                    }
                                )
                            });
                            let mut patch_changed = false;
                            if has_orc
                                && let Ok(scores) = crate::score_files::prepare_scores_directory()
                            {
                                patch_changed = rebase_portable_orc_references(&mut graph, &scores);
                                if graph_has_relative_orc(&graph) {
                                    patch_changed |=
                                        set_trusted_orchestra_root_value(&scores, &params);
                                }
                            }
                            file_ui.patch_graph = graph;
                            if patch_changed {
                                match file_ui.patch_graph.to_json() {
                                    Ok(saved) => {
                                        *params.patch_graph.lock() = saved;
                                        mark_dirty(setter, &params);
                                    }
                                    Err(error) => file_ui.patch_message = error,
                                }
                            }
                        }
                        Err(error) => file_ui.patch_message = error,
                    }
                }
            }
            egui::TopBottomPanel::top("header").show(ctx, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("rustel")
                            .size(28.0)
                            .strong()
                            .color(Color32::from_rgb(199, 167, 244)),
                    );
                    ui.small(format!("v{}", env!("CARGO_PKG_VERSION")));
                    ui.label("PATTERN INSTRUMENT");
                    ui.separator();
                    let bpm = f64::from_bits(shared.bpm.load(Ordering::Relaxed));
                    let beat = f64::from_bits(shared.beat.load(Ordering::Relaxed));
                    ui.label(format!("{bpm:.1} BPM  ·  Beat {beat:.2}"));
                });
                ui.add_space(6.0);
            });
            egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
                ui.add_space(6.0);
                ui.label(shared.status.lock().as_str());
                let peak = shared.peak.load(Ordering::Relaxed);
                let db = if peak > 0.00001 {
                    format!("{:.1} dBFS", 20.0 * peak.log10())
                } else {
                    "−∞ dBFS".into()
                };
                ui.horizontal(|ui| {
                    ui.label(format!("Output {db}"));
                    let refused = shared.refused.load(Ordering::Relaxed);
                    if refused > 0 {
                        ui.colored_label(Color32::YELLOW, format!("{refused} notes exceeded capacity"));
                    }
                    let dropped_live_midi = shared
                        .live_midi
                        .as_ref()
                        .map_or(0, |bridge| bridge.dropped_count());
                    if dropped_live_midi > 0 {
                        ui.colored_label(
                            Color32::YELLOW,
                            format!("{dropped_live_midi} live MIDI event(s) were dropped"),
                        );
                    }
                });
                ui.small("Free-running MIDI can target Rustel synths, scanned VSTi instruments, or Csound instruments.");
                ui.small("DAW MIDI uses the score's first oscillator sound, or sine by default.");
                ui.add_space(6.0);
            });
            egui::SidePanel::right("controls")
                .exact_width(195.0)
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add_space(10.0);
                    ui.heading("Transport");
                    toggle(ui, setter, &params.enabled, "Enabled");
                    toggle(ui, setter, &params.follow_host, "Follow DAW");
                    ui.small(if params.follow_host.value() {
                        "Hosted MIDI VSTs follow DAW Play/Stop."
                    } else {
                        "Hosted MIDI VSTs free-run while their matching Patch is active."
                    });
                    toggle(ui, setter, &params.allow_csound, "Allow native Csound");
                    ui.small("Trusted orchestra code can access files and run processes. Only enable scores you trust.");
                     ui.separator();
                     ui.heading("Live MIDI source");
                     if shared.live_midi_host_running() {
                         if ui.button("Stop MIDI").clicked() {
                             file_ui.patch_message = match shared.stop_live_midi_host() {
                                 Ok(()) => "MIDI streaming stopped.".into(),
                                 Err(error) => error,
                             };
                         }
                         ui.small("Closing its window minimizes it; streaming continues. Restore it from the taskbar.");
                     } else {
                         ui.small("Open a MIDI source from Patch or the plugin list to start streaming.");
                     }
                    ui.label("Trusted .orc folder (optional)");
                    let mut orchestra_root = params.csound_orchestra_root.lock().clone();
                    if ui
                        .add(
                            TextEdit::singleline(&mut orchestra_root)
                                .hint_text("Full path to a trusted folder"),
                        )
                        .changed()
                    {
                        *params.csound_orchestra_root.lock() = orchestra_root;
                        mark_dirty(setter, &params);
                    }
                    if !params.follow_host.value() {
                        ui.small("Rustel free-runs. Your DAW must still process audio.");
                    }
                    ui.separator();
                    ui.label("Output");
                    ui.add(widgets::ParamSlider::for_param(&params.gain, setter));
                    ui.separator();
                    ui.heading("Phrase");
                    ui.label("Cycles before repeating");
                    ui.add(widgets::ParamSlider::for_param(&params.cycles, setter));
                    ui.label("Quarter-note beats per cycle");
                    ui.add(widgets::ParamSlider::for_param(&params.beats_per_cycle, setter));
                    ui.small("The score is evaluated across this phrase, then repeats. Longer evolving patterns need a longer phrase.");
                    ui.separator();
                    ui.heading("VST3 plugins");
                    ui.small(
                        "Scans the standard Windows VST3 locations and any folders you add below.",
                    );
                    for folder in standard_vst3_folders() {
                        ui.small(folder.display().to_string());
                    }
                    ui.label("Additional VST3 folders (optional)");
                    let mut vst3_folders = params.vst3_folders.lock().clone();
                    let folder_response = ui.add(
                        TextEdit::singleline(&mut vst3_folders)
                            .hint_text("Folder path; multiple paths use the OS separator"),
                    );
                    if folder_response.changed() {
                        *params.vst3_folders.lock() = vst3_folders.clone();
                        mark_dirty(setter, &params);
                    }
                    if folder_response.lost_focus() {
                        if let Err(error) =
                            crate::portable_vst::save_user_folders(&vst3_folders)
                        {
                            file_ui.message = error;
                        }
                    }
                    ui.small("Custom folders are shared by Rustel instances in this package and saved in RustelData/vst/folders.txt. Rustel scans nested subfolders too.");
                    if ui.button("Browse for a plugin folder…").clicked() {
                        start_folder_picker(file_ui);
                    }
                    ui.small(
                        "The bundled RustelVstWorker checks each plugin separately. It should not open a console window.",
                    );
                    if ui.button("Scan VST3 plugins").clicked() {
                        shared.request_vst_repair();
                    }
                    if let Some(progress) = rustel_runtime::vst::scan_progress() {
                        let current_bundle = progress.read.saturating_add(1).min(progress.bundles);
                        ui.colored_label(
                            Color32::LIGHT_BLUE,
                            format!(
                                "Scanning: {} — bundle {current_bundle}/{}",
                                progress.plugin, progress.bundles
                            ),
                        );
                    }
                    ui.small("Successful scans are reused. New, unscanned, or failed bundles are checked again; each plugin class has a 30-second limit, with a two-hour safety limit.");
                    let plugin_count = available_vst_plugins(&shared).len();
                    ui.horizontal(|ui| {
                        ui.label(format!("Scanned plugins: {plugin_count}"));
                        if ui.button("Open plugin list…").clicked() {
                            file_ui.plugin_directory_open = true;
                        }
                    });
                    ui.small("The full directory opens in a searchable popup grouped by instrument/effect and VST3 category.");
                    ui.separator();
                    ui.label("Examples");
                    ui.small("Examples and Patch code use Strudel; loading one selects Strudel mode.");
                    for (name, source) in [
                        ("Minor arpeggio", crate::params::DEFAULT_SCORE),
                        ("Soft pulse", r#"note("c3 ~ eb3 g3").s("triangle").lpf(1200).gain(0.3)"#),
                        ("Kick + bass", r#"stack(s("bd*4").gain(0.6), note("c2 ~ g1 ~").s("sine").gain(0.35))"#),
                        (
                            "Csound triangle",
                            r#"note("c3 eb3 g3 bb3").csound("triangle").gain(0.4).slow(2)"#,
                        ),
                        (
                            "FM Electric Piano",
                            "await loadOrc(\"local:fm-electric-piano.orc\");\nnote(\"c4 eb4 g4 c5\").csoundm(\"fm_electric_piano\").gain(0.55)",
                        ),
                        (
                            "FM Bass",
                            "await loadOrc(\"local:fm-bass.orc\");\nnote(\"c2 ~ c2 g1 ~ g1 bb1 c2\").csoundm(\"fm_bass\").gain(0.65).slow(2)",
                        ),
                        (
                            "FM Bell",
                            "await loadOrc(\"local:fm-bell.orc\");\nnote(\"c5 ~ e5 ~ g5 ~ b5 ~\").csoundm(\"fm_bell\").gain(0.50)",
                        ),
                        (
                            "Csound Drum Kit",
                            "await loadOrc(\"local:csound-kick.orc\");\nawait loadOrc(\"local:csound-snare.orc\");\nawait loadOrc(\"local:csound-closed-hat.orc\");\nstack(\n  note(\"c2 ~ c2 ~ c2 ~ c2 ~\").csoundm(\"kick\").gain(0.8),\n  note(\"~ c2 ~ c2 ~ c2 ~ c2\").csoundm(\"snare\").gain(0.62),\n  note(\"c2 c2 c2 c2 c2 c2 c2 c2\").csoundm(\"closed_hat\").gain(0.28)\n)",
                        ),
                        (
                            "Live MIDI Drum Kit",
                            "// LIVE MIDI SOURCE: \"Logo MIDI\"\n// MIDI route: channel 1 csound \"kick\"\n// MIDI route: channel 2 csound \"snare\"\n// MIDI route: channel 3 csound \"closed_hat\"\nawait loadOrc(\"local:csound-kick.orc\");\nawait loadOrc(\"local:csound-snare.orc\");\nawait loadOrc(\"local:csound-closed-hat.orc\");",
                        ),
                        (
                            "Csound Kick",
                            "await loadOrc(\"local:csound-kick.orc\");\nnote(\"c2 ~ c2 ~\").csoundm(\"kick\").gain(0.8)",
                        ),
                        (
                            "Csound Snare",
                            "await loadOrc(\"local:csound-snare.orc\");\nnote(\"~ c2 ~ c2\").csoundm(\"snare\").gain(0.62)",
                        ),
                        (
                            "Csound Closed Hat",
                            "await loadOrc(\"local:csound-closed-hat.orc\");\nnote(\"c2 c2 c2 c2 c2 c2 c2 c2\").csoundm(\"closed_hat\").gain(0.28)",
                        ),
                    ] {
                        if ui.button(name).clicked() {
                            *params.draft.lock() = source.into();
                            *params.score_language.lock() = "strudel".into();
                            mark_dirty(setter, &params);
                            file_ui.message =
                                "Loaded a Strudel example. Press Evaluate to apply it.".into();
                        }
                    }
                    ui.add_space(12.0);
                    ui.hyperlink_to(
                        "Source & build instructions",
                        "https://github.com/Dexter-us/rustel-vst3",
                    );
                    });
                });
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if ui.selectable_label(!file_ui.patch_screen, "Score").clicked() {
                        file_ui.patch_screen = false;
                    }
                    if ui.selectable_label(file_ui.patch_screen, "Patch").clicked() {
                        file_ui.patch_screen = true;
                    }
                });
                ui.separator();
                if file_ui.patch_screen {
                    if draw_patch_editor(ui, file_ui, &shared, &params) {
                        match file_ui.patch_graph.to_json() {
                            Ok(saved) => {
                                *params.patch_graph.lock() = saved;
                                mark_dirty(setter, &params);
                            }
                            Err(error) => file_ui.patch_message = error,
                        }
                    }
                } else {
                ui.horizontal(|ui| {
                    ui.heading("Score");
                    let current_language = crate::score_files::ScoreLanguage::from_id(
                        &params.score_language.lock(),
                    );
                    let mut selected_language = current_language;
                    egui::ComboBox::from_id_salt("rustel-score-language")
                        .selected_text(current_language.label())
                        .show_ui(ui, |ui| {
                            for language in crate::score_files::ScoreLanguage::ALL {
                                ui.selectable_value(
                                    &mut selected_language,
                                    language,
                                    language.label(),
                                );
                            }
                        });
                    if selected_language != current_language {
                        *params.score_language.lock() = selected_language.id().to_owned();
                        mark_dirty(setter, &params);
                        file_ui.message = format!(
                            "Selected {}. Press Evaluate to apply the current score in that language.",
                            selected_language.label()
                        );
                    }
                    if ui
                        .button("Load…")
                        .on_hover_text("Load a .strudel, .mondo, .mini, or .txt score")
                        .clicked()
                    {
                        start_score_dialog(
                            file_ui,
                            ScoreDialogMode::Load,
                            selected_language,
                        );
                    }
                    if ui
                        .button("Save…")
                        .on_hover_text("Save the current draft")
                        .clicked()
                    {
                        start_score_dialog(
                            file_ui,
                            ScoreDialogMode::Save,
                            selected_language,
                        );
                    }
                    if ui
                        .button("Csound files…")
                        .on_hover_text("Open the separate .orc/.csd source editor")
                        .clicked()
                    {
                        start_csound_editor(file_ui);
                    }
                    if ui
                        .button(RichText::new("Evaluate").strong())
                        .on_hover_text("Ctrl+Enter · invalid edits keep the last good phrase")
                        .clicked()
                        || ctx.input(|input| {
                            input.modifiers.ctrl && input.key_pressed(egui::Key::Enter)
                        })
                    {
                        shared.requested.fetch_add(1, Ordering::Release);
                        mark_dirty(setter, &params);
                    }
                });
                ui.small(match crate::score_files::ScoreLanguage::from_id(
                    &params.score_language.lock(),
                ) {
                    crate::score_files::ScoreLanguage::Strudel => {
                        "Strudel supports mini-notation inside pattern strings. Load and Save support .strudel, .mondo, .mini, and .txt."
                    }
                    crate::score_files::ScoreLanguage::Mondo => {
                        "Mondo uses # pipes between patterns and synths. Load and Save support .strudel, .mondo, .mini, and .txt."
                    }
                    crate::score_files::ScoreLanguage::Mini => {
                        "Mini-notation mode accepts one pattern, such as bd [hh sd] bd. Load and Save support .strudel, .mondo, .mini, and .txt."
                    }
                });
                ui.small("Click anywhere inside a .vsti(\"Name\") or .vst(\"Name\") call to open its parameters; choose one to insert it into the code.");
                if !file_ui.message.is_empty() {
                    ui.colored_label(Color32::LIGHT_BLUE, &file_ui.message);
                }
                let mut draft = params.draft.lock().clone();
                let mut changed = false;
                let mut inserted_cursor = None;
                if let Some((updated, cursor)) = file_ui.pending_score_update.take() {
                    draft = updated;
                    inserted_cursor = Some(cursor);
                    changed = true;
                } else if let Some(snippet) = file_ui.pending_insert.take() {
                    let selection = file_ui.editor_selection.clone().unwrap_or_else(|| {
                        let end = draft.chars().count();
                        end..end
                    });
                    let (updated, cursor) =
                        insert_code_at_char_range(&draft, selection, &snippet);
                    draft = updated;
                    inserted_cursor = Some(cursor);
                    changed = true;
                }
                egui::ScrollArea::both().show(ui, |ui| {
                    let mut output = TextEdit::multiline(&mut draft)
                        .id(egui::Id::new("rustel-score-editor-text"))
                        .font(FontId::monospace(15.0))
                        .code_editor()
                        .desired_width(f32::INFINITY)
                        .desired_rows(28)
                        .show(ui);
                    if let Some(cursor) = inserted_cursor {
                        output.state.cursor.set_char_range(Some(
                            egui::text::CCursorRange::one(egui::text::CCursor::new(cursor)),
                        ));
                        output.state.clone().store(ui.ctx(), output.response.id);
                        file_ui.editor_selection = Some(cursor..cursor);
                    } else if let Some(cursor_range) = output.cursor_range {
                        file_ui.editor_selection =
                            Some(cursor_range.as_sorted_char_range());
                    }
                    if output.response.changed() {
                        changed = true;
                    }
                    if output.response.clicked() {
                        let clicked_char = ui.ctx().input(|input| {
                            input.pointer.interact_pos().map(|position| {
                                output
                                    .galley
                                    .cursor_from_pos(position - output.galley_pos)
                                    .ccursor
                                    .index
                            })
                        });
                        if let Some(clicked_char) = clicked_char {
                            let target = find_vst_call_at_char(&draft, clicked_char);
                            let previous_target = file_ui
                                .context_vst_target
                                .as_ref()
                                .map(|target| target.name.as_str());
                            if target
                                .as_ref()
                                .is_some_and(|target| Some(target.name.as_str()) != previous_target)
                            {
                                file_ui.parameter_search.clear();
                            }
                            file_ui.context_vst_target = target.clone();
                            file_ui.parameter_popup_open = target.is_some();
                            if let Some(target) = target {
                                let name_range = draft[..target.name_bytes.start].chars().count()
                                    ..draft[..target.name_bytes.end].chars().count();
                                output.state.cursor.set_char_range(Some(
                                    egui::text::CCursorRange::two(
                                        egui::text::CCursor::new(name_range.start),
                                        egui::text::CCursor::new(name_range.end),
                                    ),
                                ));
                                output.state.clone().store(ui.ctx(), output.response.id);
                                file_ui.editor_selection = Some(name_range);
                                shared.request_vst_parameters(&target.name);
                            } else {
                                file_ui.message = "No VST call found there. Click anywhere inside a .vsti(\"Name\") or .vst(\"Name\") call to open its parameter list.".into();
                            }
                        }
                    }
                    if output.response.secondary_clicked() {
                        file_ui.parameter_popup_open = false;
                        let previous_target = file_ui
                            .context_vst_target
                            .as_ref()
                            .map(|target| target.name.clone());
                        file_ui.context_vst_target = None;
                        let clicked_char = ui.ctx().input(|input| {
                            input.pointer.interact_pos().map(|position| {
                                output
                                    .galley
                                    .cursor_from_pos(position - output.galley_pos)
                                    .ccursor
                                    .index
                            })
                        });
                        if let Some(clicked_char) = clicked_char {
                            let existing = file_ui.editor_selection.clone();
                            file_ui.editor_selection = Some(match existing {
                                Some(range)
                                    if range.start <= clicked_char && clicked_char <= range.end =>
                                {
                                    range
                                }
                                _ => clicked_char..clicked_char,
                            });
                            file_ui.context_vst_target = find_vst_call_at_char(&draft, clicked_char);
                            if let Some(target) = &file_ui.context_vst_target {
                                if previous_target.as_deref() != Some(target.name.as_str()) {
                                    file_ui.parameter_search.clear();
                                }
                                let name_range = draft[..target.name_bytes.start].chars().count()
                                    ..draft[..target.name_bytes.end].chars().count();
                                output.state.cursor.set_char_range(Some(
                                    egui::text::CCursorRange::two(
                                        egui::text::CCursor::new(name_range.start),
                                        egui::text::CCursor::new(name_range.end),
                                    ),
                                ));
                                output.state.clone().store(ui.ctx(), output.response.id);
                                file_ui.editor_selection = Some(name_range);
                                shared.request_vst_parameters(&target.name);
                            }
                        }
                    }
                    let context = file_ui.context_vst_target.clone();
                    output.response.context_menu(|menu| {
                        let selection = file_ui.editor_selection.clone().unwrap_or_else(|| {
                            let end = draft.chars().count();
                            end..end
                        });
                        let selected = text_at_char_range(&draft, selection.clone());
                        if menu.button("Copy").clicked() {
                            if !selected.is_empty() {
                                menu.ctx().copy_text(selected.clone());
                            }
                            menu.close_menu();
                        }
                        if menu.button("Cut").clicked() {
                            if !selected.is_empty() {
                                menu.ctx().copy_text(selected);
                                let (updated, cursor) =
                                    replace_char_range(&draft, selection.clone(), "");
                                file_ui.pending_score_update = Some((updated, cursor));
                            }
                            menu.close_menu();
                        }
                        if menu.button("Paste").clicked() {
                            match clipboard_text() {
                                Ok(pasted) => {
                                    let (updated, cursor) =
                                        replace_char_range(&draft, selection.clone(), &pasted);
                                    file_ui.pending_score_update = Some((updated, cursor));
                                }
                                Err(error) => file_ui.message = error,
                            }
                            menu.close_menu();
                        }

                        if let Some(target) = context {
                            menu.separator();
                            let kind = match target.kind {
                                VstCallKind::Effect => "Effect",
                                VstCallKind::Instrument => "Instrument",
                            };
                            menu.label(format!("{kind} parameters · {}", target.name));
                            let state = shared.vst_parameter_state.lock().clone();
                            if state.plugin != target.name || state.loading {
                                shared.request_vst_parameters(&target.name);
                                menu.colored_label(
                                    Color32::LIGHT_BLUE,
                                    "Loading the plugin and its parameters…",
                                );
                            } else if let Some(error) = state.error {
                                menu.colored_label(Color32::LIGHT_RED, error);
                            } else if state.parameters.is_empty() {
                                menu.label("This plugin has no exposed parameters.");
                            } else {
                                if target.has_second_argument
                                    && target.parameter_object_bytes.is_none()
                                {
                                    menu.small(
                                        "Use a literal parameter object to insert controls here.",
                                    );
                                }
                                menu.add(
                                    TextEdit::singleline(&mut file_ui.parameter_search)
                                        .hint_text("Filter parameters"),
                                );
                                let query = file_ui.parameter_search.trim().to_ascii_lowercase();
                                egui::ScrollArea::vertical()
                                    .max_height(240.0)
                                    .show(menu, |menu| {
                                        for parameter in &state.parameters {
                                            if !query.is_empty()
                                                && !parameter
                                                    .name
                                                    .to_ascii_lowercase()
                                                    .contains(&query)
                                                && !parameter.key.to_ascii_lowercase().contains(&query)
                                                && !parameter
                                                    .group
                                                    .to_ascii_lowercase()
                                                    .contains(&query)
                                            {
                                                continue;
                                            }
                                            let group = if parameter.group.is_empty() {
                                                String::new()
                                            } else {
                                                format!("{} · ", parameter.group)
                                            };
                                            let label = format!(
                                                "{group}{} ({}) · {}",
                                                parameter.name,
                                                parameter.key,
                                                parameter.default_shown
                                            );
                                            if menu.button(label).clicked() {
                                                if let Some((updated, cursor)) =
                                                    insert_vst_parameter(
                                                        &draft,
                                                        &target,
                                                        parameter,
                                                    )
                                                {
                                                    file_ui.pending_score_update =
                                                        Some((updated, cursor));
                                                } else {
                                                    file_ui.message = "The parameter picker can edit a direct `{ key: value }` object, not a variable or expression.".into();
                                                }
                                                menu.close_menu();
                                            }
                                        }
                                    });
                            }
                        } else {
                            menu.separator();
                            match crate::score_files::ScoreLanguage::from_id(
                                &params.score_language.lock(),
                            ) {
                                crate::score_files::ScoreLanguage::Strudel => {
                                    menu.small("Click a plugin name inside .vsti(\"Name\") or .vst(\"Name\") to open its parameters.");
                                }
                                crate::score_files::ScoreLanguage::Mondo => {
                                    menu.small("Mondo parameter syntax follows the plugin name, for example: # vst ott depth 0.5.");
                                }
                                crate::score_files::ScoreLanguage::Mini => {
                                    menu.small("Mini-notation is one pattern only. Choose Strudel or Mondo for VST calls.");
                                }
                            }
                        }
                    });
                });
                if changed {
                    *params.draft.lock() = draft;
                    mark_dirty(setter, &params);
                }
                }
            });
            draw_plugin_directory(
                ctx,
                file_ui,
                &shared,
                crate::score_files::ScoreLanguage::from_id(&params.score_language.lock()),
            );
            draw_score_dialog(ctx, file_ui, &params, setter);
            draw_vst_parameter_popup(ctx, file_ui, &shared, &params);
            draw_folder_picker(ctx, file_ui, &params, setter);
            draw_csound_editor(ctx, file_ui, &params, setter);
        },
    )
}

fn draw_vst_parameter_popup(
    ctx: &egui::Context,
    file_ui: &mut ScoreFileUi,
    shared: &Shared,
    params: &RustelParams,
) {
    if !file_ui.parameter_popup_open {
        return;
    }
    let Some(target) = file_ui.context_vst_target.clone() else {
        file_ui.parameter_popup_open = false;
        return;
    };
    let kind = match target.kind {
        VstCallKind::Effect => "Effect",
        VstCallKind::Instrument => "Instrument",
    };
    let state = shared.vst_parameter_state.lock().clone();
    let mut open = file_ui.parameter_popup_open;
    let mut selected_parameter = None;
    egui::Window::new(format!("{kind} parameters · {}", target.name))
        .id(egui::Id::new("rustel-vst-parameter-popup"))
        .open(&mut open)
        .default_size(egui::vec2(480.0, 360.0))
        .resizable(true)
        .show(ctx, |ui| {
            if state.plugin != target.name || state.loading {
                shared.request_vst_parameters(&target.name);
                ui.colored_label(Color32::LIGHT_BLUE, "Loading plugin parameters…");
            } else if let Some(error) = &state.error {
                ui.colored_label(Color32::LIGHT_RED, error);
            } else if state.parameters.is_empty() {
                ui.label("This plugin exposes no parameters.");
            } else {
                if target.has_second_argument && target.parameter_object_bytes.is_none() {
                    ui.colored_label(
                        Color32::YELLOW,
                        "The call already has a non-object parameter argument. Replace it with a literal { key: value } object before adding controls.",
                    );
                }
                ui.add(
                    TextEdit::singleline(&mut file_ui.parameter_search)
                        .hint_text("Filter parameters"),
                );
                let query = file_ui.parameter_search.trim().to_ascii_lowercase();
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for parameter in &state.parameters {
                            if !query.is_empty()
                                && !parameter.name.to_ascii_lowercase().contains(&query)
                                && !parameter.key.to_ascii_lowercase().contains(&query)
                                && !parameter.group.to_ascii_lowercase().contains(&query)
                            {
                                continue;
                            }
                            let group = if parameter.group.is_empty() {
                                String::new()
                            } else {
                                format!("{} · ", parameter.group)
                            };
                            let label = format!(
                                "{group}{} ({}) · default {}",
                                parameter.name, parameter.key, parameter.default_shown
                            );
                            if ui
                                .add_enabled(
                                    !target.has_second_argument
                                        || target.parameter_object_bytes.is_some(),
                                    egui::Button::new(label),
                                )
                                .clicked()
                            {
                                selected_parameter = Some(parameter.clone());
                            }
                        }
                    });
            }
        });
    file_ui.parameter_popup_open = open;

    if let Some(parameter) = selected_parameter {
        let draft = params.draft.lock().clone();
        if let Some((updated, cursor)) = insert_vst_parameter(&draft, &target, &parameter) {
            file_ui.pending_score_update = Some((updated, cursor));
            file_ui.message = format!(
                "Added {} to {} in the editor. Press Evaluate to apply it.",
                parameter.name, target.name
            );
            file_ui.parameter_popup_open = false;
        } else {
            file_ui.message =
                "The selected parameter could not be added to this plugin call.".into();
        }
    }
}

fn insert_code_at_char_range(
    source: &str,
    selection: std::ops::Range<usize>,
    snippet: &str,
) -> (String, usize) {
    let char_count = source.chars().count();
    let start = selection.start.min(char_count);
    let end = selection.end.min(char_count).max(start);
    let byte_at = |char_index: usize| {
        source
            .char_indices()
            .nth(char_index)
            .map_or(source.len(), |(byte, _)| byte)
    };
    let start_byte = byte_at(start);
    let end_byte = byte_at(end);
    let before = &source[..start_byte];
    let after = &source[end_byte..];

    let mut insertion = String::new();
    if !before.is_empty() && !before.ends_with('\n') {
        insertion.push('\n');
    }
    insertion.push_str(snippet.trim());
    if !after.is_empty() && !after.starts_with('\n') {
        insertion.push('\n');
    }

    let mut result = String::with_capacity(source.len() + insertion.len());
    result.push_str(before);
    result.push_str(&insertion);
    result.push_str(after);
    (result, start + insertion.chars().count())
}

const PATCH_NODE_WIDTH: f32 = 112.0;
const PATCH_NODE_HEIGHT: f32 = 112.0;
const PATCH_NODE_CONTENT_HEIGHT: f32 = 60.0;
const PATCH_NODE_COLUMN_STEP: f32 = 132.0;
const PATCH_NODE_ROW_STEP: f32 = 158.0;
const PATCH_NODE_COLLISION_HEIGHT: f32 = PATCH_NODE_HEIGHT + 36.0;

#[derive(Clone, Copy)]
enum PluginPickerFilter {
    Instrument,
    Effect,
    MidiSource,
}

impl PluginPickerFilter {
    fn matches(self, plugin: &VstPluginEntry) -> bool {
        match self {
            Self::Instrument => plugin.instrument,
            // The scan classification is a useful hint, but score `.vst()` can
            // host any scanned plugin that accepts audio input.
            Self::Effect => true,
            Self::MidiSource => is_active_midi_source(plugin),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Instrument => "instrument",
            Self::Effect => "VST3 plugin",
            Self::MidiSource => "MIDI source",
        }
    }

    fn empty_message(self) -> &'static str {
        match self {
            Self::Instrument => "No scanned VST3 instruments are available.",
            Self::Effect => "No scanned VST3 plugins are available.",
            Self::MidiSource => {
                "No installed, successfully scanned MIDI plugins are active. Saved tags are kept while a plugin is unavailable; use All plugins to add a scanned source."
            }
        }
    }
}

fn is_active_midi_source(plugin: &crate::engine::VstPluginEntry) -> bool {
    plugin.midi_source && plugin.scan_succeeded && plugin.scan_error.is_none()
}

fn available_vst_plugins(shared: &Shared) -> Vec<VstPluginEntry> {
    let blacklisted = shared.vst_blacklisted_bundles.lock().clone();
    shared
        .vst_plugins
        .lock()
        .iter()
        .filter(|plugin| {
            !blacklisted
                .iter()
                .any(|bundle| same_bundle_path(bundle, &plugin.bundle))
        })
        .cloned()
        .collect()
}

fn same_bundle_path(left: &std::path::Path, right: &std::path::Path) -> bool {
    let identity = |path: &std::path::Path| {
        std::fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .replace('\\', "/")
    };
    identity(left).eq_ignore_ascii_case(&identity(right))
}

fn next_open_patch_position(graph: &PatchGraph) -> [f32; 2] {
    for slot in 0..=MAX_PATCH_NODES {
        let column = slot % 3;
        let row = slot / 3;
        let candidate = [
            14.0 + column as f32 * PATCH_NODE_COLUMN_STEP,
            24.0 + row as f32 * PATCH_NODE_ROW_STEP,
        ];
        let overlaps = graph.nodes.iter().any(|node| {
            candidate[0] < node.position[0] + PATCH_NODE_WIDTH + 12.0
                && candidate[0] + PATCH_NODE_WIDTH + 12.0 > node.position[0]
                && candidate[1] < node.position[1] + PATCH_NODE_COLLISION_HEIGHT
                && candidate[1] + PATCH_NODE_COLLISION_HEIGHT > node.position[1]
        });
        if !overlaps {
            return candidate;
        }
    }
    [14.0, 24.0]
}

fn plugin_picker_matches(plugin: &VstPluginEntry, filter: PluginPickerFilter) -> bool {
    filter.matches(plugin)
}

#[derive(Default)]
struct PatchNodeActions {
    changed: bool,
    input_clicked: bool,
    disconnect_input: bool,
    output_clicked: bool,
    remove_clicked: bool,
    activate_block: bool,
    input_port: Option<egui::Pos2>,
    output_port: Option<egui::Pos2>,
}

fn draw_patch_editor(
    ui: &mut egui::Ui,
    file_ui: &mut ScoreFileUi,
    shared: &Shared,
    params: &RustelParams,
) -> bool {
    let mut changed = false;
    let mut new_node = None;
    let mut new_node_position = None;
    let plugins = available_vst_plugins(shared);
    let instrument_count = plugins.iter().filter(|plugin| plugin.instrument).count();
    let effect_count = plugins.iter().filter(|plugin| !plugin.instrument).count();
    let midi_source_count = plugins
        .iter()
        .filter(|plugin| is_active_midi_source(plugin))
        .count();
    ui.horizontal_wrapped(|ui| {
        if ui.button("＋ Notes").clicked() {
            new_node = Some(PatchNodeKind::NotePattern {
                expression: "note(\"c3 e3 g3\")".into(),
            });
        }
        if ui.button("＋ Host MIDI").clicked() {
            new_node = Some(PatchNodeKind::HostMidiInput);
        }
        if ui
            .add_enabled(midi_source_count > 0, egui::Button::new("＋ MIDI VST"))
            .clicked()
        {
            new_node = Some(PatchNodeKind::MidiVst {
                plugin: first_plugin_name(shared, is_active_midi_source).unwrap_or_default(),
                is_effect: true,
            });
        }
        egui::ComboBox::from_id_salt("rustel-patch-add-instrument-kind")
            .selected_text(format!("Add: {}", file_ui.add_instrument_kind.label()))
            .show_ui(ui, |ui| {
                for kind in [
                    InstrumentKind::RustelSynth,
                    InstrumentKind::Sample,
                    InstrumentKind::Wavetable,
                    InstrumentKind::Graph,
                    InstrumentKind::Csound,
                    InstrumentKind::Vsti,
                ] {
                    ui.selectable_value(&mut file_ui.add_instrument_kind, kind, kind.label());
                }
            });
        if ui.button("＋ Instrument").clicked() {
            let kind = file_ui.add_instrument_kind;
            new_node = Some(PatchNodeKind::Instrument {
                instrument: kind,
                value: default_instrument_value(kind, shared),
                orc_file: None,
            });
        }
        if ui.button("＋ Pattern op").clicked() {
            new_node = Some(PatchNodeKind::Expression {
                signal: ExpressionSignal::Midi,
                suffix: ".slow(2)".into(),
            });
        }
        if ui.button("＋ Audio op").clicked() {
            new_node = Some(PatchNodeKind::Expression {
                signal: ExpressionSignal::Audio,
                suffix: ".gain(0.5)".into(),
            });
        }
        if ui.button("＋ VST effect").clicked() {
            new_node = Some(PatchNodeKind::VstEffect {
                plugin: first_plugin_name(shared, |plugin| !plugin.instrument)
                    .or_else(|| first_plugin_name(shared, |_| true))
                    .unwrap_or_default(),
                parameters: String::new(),
            });
        }
        let has_output = file_ui
            .patch_graph
            .nodes
            .iter()
            .any(|node| matches!(node.kind, PatchNodeKind::Output));
        if ui
            .add_enabled(!has_output, egui::Button::new("＋ Output"))
            .clicked()
        {
            new_node = Some(PatchNodeKind::Output);
        }
        if ui.button("Clear all blocks…").clicked() {
            file_ui.clear_patch_confirm = true;
        }
        ui.separator();
        if ui
            .button(RichText::new("Generate Code").strong())
            .on_hover_text(
                "Validate the patch, match each Csound target to its selected ORC when possible, and replace the score editor with generated Rustel code.",
            )
            .clicked()
        {
            let orchestra_root = params.csound_orchestra_root.lock().clone();
            match file_ui
                .patch_graph
                .auto_select_unique_csound_orc_instruments(&orchestra_root)
            {
                Ok(auto_selected) => {
                    changed |= !auto_selected.is_empty();
                    match file_ui
                        .patch_graph
                        .generate_code_with_orchestra_root(&orchestra_root)
                    {
                        Ok(code) => {
                            let cursor = code.chars().count();
                            *params.draft.lock() = code.clone();
                            changed = true;
                            file_ui.pending_score_update = Some((code, cursor));
                            let switched_to_strudel = {
                                let mut language = params.score_language.lock();
                                if *language == "strudel" {
                                    false
                                } else {
                                    *language = "strudel".into();
                                    true
                                }
                            };
                            changed |= switched_to_strudel;
                            file_ui.patch_screen = false;
                            file_ui.patch_message.clear();
                            file_ui.message = if switched_to_strudel && auto_selected.is_empty() {
                                "Generated Strudel code and selected Strudel mode. Review it in Score, then press Evaluate.".into()
                            } else if switched_to_strudel {
                                format!(
                                    "Generated Strudel code and selected Strudel mode using ORC instrument {}. Review it in Score, then press Evaluate.",
                                    auto_selected.join(", ")
                                )
                            } else if auto_selected.is_empty() {
                                "Generated score code. Review it in Score, then press Evaluate.".into()
                            } else {
                                format!(
                                    "Generated score code using the ORC instrument {}. Review it in Score, then press Evaluate.",
                                    auto_selected.join(", ")
                                )
                            };
                        }
                        Err(error) => file_ui.patch_message = error,
                    }
                }
                Err(error) => file_ui.patch_message = error,
            }
        }
    });

    ui.horizontal_wrapped(|ui| {
        ui.small(format!(
            "Scanned VST3s: {} · Instruments: {instrument_count} · Effects: {effect_count} · Active MIDI sources: {midi_source_count}",
            plugins.len()
        ));
        if ui.button("Plugin list…").clicked() {
            file_ui.plugin_directory_open = true;
        }
        if ui
            .button("Rescan VST3")
            .on_hover_text("Refresh folders, hide missing bundles, and retry only new or failed scans.")
            .clicked()
        {
            shared.request_vst_repair();
        }
    });
    let scan_message = shared.vst_plugins_message.lock().clone();
    if !scan_message.is_empty() {
        ui.small(scan_message);
    }
    if midi_source_count == 0 {
        ui.small(
            "The MIDI index lists only present, successfully scanned sources. In Plugin list → All plugins, scan a plugin before adding its MIDI tag.",
        );
    }

    let mut clear_requested = false;
    if file_ui.clear_patch_confirm {
        let mut confirm_open = true;
        let mut cancel_clear = false;
        egui::Window::new("Clear patch canvas?")
            .id(egui::Id::new("rustel-patch-clear-confirm"))
            .collapsible(false)
            .resizable(false)
            .open(&mut confirm_open)
            .show(ui.ctx(), |ui| {
                ui.label("This removes every block and cable from the Patch canvas.");
                ui.small("Your Score text is not changed.");
                ui.horizontal(|ui| {
                    if ui.button("Clear all blocks").clicked() {
                        clear_requested = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel_clear = true;
                    }
                });
            });
        file_ui.clear_patch_confirm = confirm_open && !clear_requested && !cancel_clear;
    }
    if clear_requested {
        file_ui.patch_graph.clear();
        file_ui.patch_wire_from = None;
        file_ui.patch_add_position = None;
        file_ui.patch_message =
            "Canvas cleared. Right-click the background or use the buttons above to add blocks."
                .into();
        changed = true;
    }

    ui.horizontal_wrapped(|ui| {
        ui.small("Right-click to add blocks. Click output, then matching input to connect. Drag a title bar to move; double-click a Csound or plugin block to load/open it. Click ▾ to collapse. Hold Space and drag the background to pan.");
        ui.label(RichText::new("MIDI").color(port_color(PortKind::Midi)));
        ui.label(RichText::new("Audio").color(port_color(PortKind::Audio)));
        if file_ui.patch_wire_from.is_some() && ui.small_button("Cancel cable").clicked() {
            file_ui.patch_wire_from = None;
        }
    });
    if let Some(result) = shared.poll_live_midi_editor_startup() {
        file_ui.patch_message = match result {
            Ok(true) => {
                "The MIDI VST editor window is open and streaming to the active Patch target."
                    .into()
            }
            Ok(false) => {
                "The MIDI VST editor window is open. MIDI will route when a Patch using this source and target is active.".into()
            }
            Err(error) => error,
        };
    }
    if let Some(result) = shared.poll_vst_editor_result() {
        file_ui.patch_message = match result {
            Ok(()) => "Plugin editor opened. Its controls change this Patch's playing instance. Close the window to hide it; Open editor shows it again.".into(),
            Err(error) => error,
        };
    }
    if let Some(result) = shared.poll_vst_preview_editor_result() {
        *shared.vst_preview_message.lock() = match result {
            Ok(()) => {
                "Preview editor opened. This separate copy does not change Patch playback.".into()
            }
            Err(error) => error,
        };
    }
    let preview_message = shared.vst_preview_message.lock().clone();
    if !preview_message.is_empty() {
        ui.colored_label(Color32::LIGHT_BLUE, preview_message);
    }
    if !file_ui.patch_message.is_empty() {
        ui.colored_label(Color32::LIGHT_RED, &file_ui.patch_message);
    }

    let wires = file_ui.patch_graph.connections.clone();
    let mut remove_wire = None;
    ui.collapsing("Connections · click × to remove a cable", |ui| {
        ui.horizontal_wrapped(|ui| {
            for wire in &wires {
                let source = file_ui
                    .patch_graph
                    .nodes
                    .iter()
                    .find(|node| node.id == wire.source)
                    .map(|node| node.kind.title())
                    .unwrap_or("Missing node");
                let target = file_ui
                    .patch_graph
                    .nodes
                    .iter()
                    .find(|node| node.id == wire.target)
                    .map(|node| node.kind.title())
                    .unwrap_or("Missing node");
                if ui
                    .small_button(format!("{} {source} → {target} ×", wire.signal.label()))
                    .clicked()
                {
                    remove_wire = Some((wire.source, wire.target));
                }
            }
            if wires.is_empty() {
                ui.small("No cables yet.");
            }
        });
    });
    if let Some((source, target)) = remove_wire {
        file_ui.patch_graph.disconnect(source, target);
        changed = true;
    }
    ui.separator();

    let available = ui.available_size();
    let canvas_size = egui::vec2(available.x.max(240.0), available.y.max(280.0));
    let (canvas_rect, canvas_response) =
        ui.allocate_exact_size(canvas_size, egui::Sense::click_and_drag());
    if canvas_response.dragged() && ui.input(|input| input.key_down(egui::Key::Space)) {
        file_ui.patch_pan += canvas_response.drag_delta();
    }
    if canvas_response.secondary_clicked() {
        if let Some(pointer) = canvas_response.interact_pointer_pos() {
            file_ui.patch_add_position = Some([
                pointer.x - canvas_rect.left() - file_ui.patch_pan.x,
                pointer.y - canvas_rect.top() - file_ui.patch_pan.y,
            ]);
        }
    }
    let has_output = file_ui
        .patch_graph
        .nodes
        .iter()
        .any(|node| matches!(node.kind, PatchNodeKind::Output));
    canvas_response.context_menu(|ui| {
        ui.label("Add a block at this position");
        ui.menu_button("MIDI", |ui| {
            if ui.button("MIDI pattern").clicked() {
                new_node = Some(PatchNodeKind::NotePattern {
                    expression: "note(\"c3 e3 g3\")".into(),
                });
                new_node_position = file_ui.patch_add_position.take();
                ui.close_menu();
            }
            if ui.button("DAW MIDI input").clicked() {
                new_node = Some(PatchNodeKind::HostMidiInput);
                new_node_position = file_ui.patch_add_position.take();
                ui.close_menu();
            }
            if ui
                .add_enabled(midi_source_count > 0, egui::Button::new("MIDI VST3 source"))
                .clicked()
            {
                new_node = Some(PatchNodeKind::MidiVst {
                    plugin: first_plugin_name(shared, is_active_midi_source).unwrap_or_default(),
                    is_effect: true,
                });
                new_node_position = file_ui.patch_add_position.take();
                ui.close_menu();
            }
        });
        ui.menu_button("Instrument", |ui| {
            for kind in [
                InstrumentKind::RustelSynth,
                InstrumentKind::Sample,
                InstrumentKind::Wavetable,
                InstrumentKind::Graph,
                InstrumentKind::Csound,
                InstrumentKind::Vsti,
            ] {
                if ui.button(kind.label()).clicked() {
                    file_ui.add_instrument_kind = kind;
                    new_node = Some(PatchNodeKind::Instrument {
                        instrument: kind,
                        value: default_instrument_value(kind, shared),
                        orc_file: None,
                    });
                    new_node_position = file_ui.patch_add_position.take();
                    ui.close_menu();
                }
            }
        });
        if ui.button("Pattern modifier").clicked() {
            new_node = Some(PatchNodeKind::Expression {
                signal: ExpressionSignal::Midi,
                suffix: ".slow(2)".into(),
            });
            new_node_position = file_ui.patch_add_position.take();
            ui.close_menu();
        }
        if ui.button("Audio modifier").clicked() {
            new_node = Some(PatchNodeKind::Expression {
                signal: ExpressionSignal::Audio,
                suffix: ".gain(0.5)".into(),
            });
            new_node_position = file_ui.patch_add_position.take();
            ui.close_menu();
        }
        if ui.button("VST3 effect").clicked() {
            new_node = Some(PatchNodeKind::VstEffect {
                plugin: first_plugin_name(shared, |plugin| !plugin.instrument).unwrap_or_default(),
                parameters: String::new(),
            });
            new_node_position = file_ui.patch_add_position.take();
            ui.close_menu();
        }
        if ui
            .add_enabled(!has_output, egui::Button::new("Audio output"))
            .clicked()
        {
            new_node = Some(PatchNodeKind::Output);
            new_node_position = file_ui.patch_add_position.take();
            ui.close_menu();
        }
    });
    if let Some(kind) = new_node.take() {
        let position = new_node_position
            .take()
            .unwrap_or_else(|| next_open_patch_position(&file_ui.patch_graph));
        match file_ui.patch_graph.add_node(kind, position) {
            Ok(_) => {
                file_ui.patch_add_position = None;
                file_ui.patch_message.clear();
                changed = true;
            }
            Err(error) => file_ui.patch_message = error,
        }
    }
    let painter = ui.painter_at(canvas_rect);
    painter.rect_filled(canvas_rect, 4.0, Color32::from_rgb(24, 27, 34));
    if file_ui.patch_graph.nodes.is_empty() {
        painter.text(
            canvas_rect.center(),
            egui::Align2::CENTER_CENTER,
            "Empty Patch canvas\nRight-click here or use the buttons above to add blocks.",
            egui::FontId::proportional(16.0),
            Color32::from_gray(174),
        );
    }

    let mut removed_node = None;
    let mut new_connection = None;
    let mut port_positions = std::collections::HashMap::new();
    for index in 0..file_ui.patch_graph.nodes.len() {
        let node = &mut file_ui.patch_graph.nodes[index];
        let id = node.id;
        let midi_input_connected = file_ui
            .patch_graph
            .connections
            .iter()
            .any(|wire| wire.target == id);
        let screen_position =
            canvas_rect.min + file_ui.patch_pan + egui::vec2(node.position[0], node.position[1]);
        let mut actions = PatchNodeActions::default();
        egui::Area::new(egui::Id::new(("rustel-patch-node", id)))
            .order(egui::Order::Middle)
            .fixed_pos(screen_position)
            .show(ui.ctx(), |ui| {
                egui::Frame::group(ui.style())
                    .fill(Color32::from_rgb(39, 43, 53))
                    .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(83, 91, 108)))
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_min_size(egui::vec2(PATCH_NODE_WIDTH - 12.0, 0.0));
                        ui.set_max_width(PATCH_NODE_WIDTH - 12.0);
                        ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                        let mut node_drag_delta = egui::Vec2::ZERO;
                        ui.horizontal(|ui| {
                            let collapse_label = if node.collapsed { "▸" } else { "▾" };
                            if ui
                                .small_button(collapse_label)
                                .on_hover_text(if node.collapsed {
                                    "Expand block"
                                } else {
                                    "Collapse block"
                                })
                                .clicked()
                            {
                                node.collapsed = !node.collapsed;
                                actions.changed = true;
                            }
                            let drag_width = (ui.available_width() - 26.0).max(48.0);
                            let drag = ui
                                .add_sized(
                                    [drag_width, 28.0],
                                    egui::Label::new(
                                        RichText::new(format!("⋮⋮ {}", node.kind.title()))
                                            .strong()
                                            .size(12.0)
                                            .color(Color32::from_rgb(202, 187, 246)),
                                    )
                                    .sense(egui::Sense::click_and_drag()),
                                )
                                .on_hover_text(match &node.kind {
                                    PatchNodeKind::Instrument {
                                        instrument: InstrumentKind::Csound,
                                        ..
                                    } => {
                                        "Drag to move. Double-click to choose a Csound ORC file."
                                    }
                                    PatchNodeKind::Instrument {
                                        instrument: InstrumentKind::Vsti,
                                        ..
                                    }
                                    | PatchNodeKind::VstEffect { .. } => {
                                        "Drag to move. Double-click to open the VST3 editor or preview."
                                    }
                                    PatchNodeKind::MidiVst { .. } => {
                                        "Drag to move. Double-click to open the MIDI VST editor."
                                    }
                                    PatchNodeKind::HostMidiInput => {
                                        "Drag to move. Connect this input to a Patch instrument to receive MIDI from the DAW."
                                    }
                                    _ => "Drag anywhere across the title bar to move the block.",
                                });
                            if drag.dragged() {
                                node_drag_delta = drag.drag_delta();
                            }
                            if drag.double_clicked()
                                && matches!(
                                    &node.kind,
                                    PatchNodeKind::Instrument {
                                        instrument: InstrumentKind::Csound | InstrumentKind::Vsti,
                                        ..
                                    } | PatchNodeKind::VstEffect { .. }
                                        | PatchNodeKind::MidiVst { .. }
                                )
                            {
                                actions.activate_block = true;
                            }
                            if ui.small_button("×").on_hover_text("Remove node").clicked() {
                                actions.remove_clicked = true;
                            }
                        });
                        if node_drag_delta != egui::Vec2::ZERO {
                            node.position[0] =
                                (node.position[0] + node_drag_delta.x).clamp(-4096.0, 4096.0);
                            node.position[1] =
                                (node.position[1] + node_drag_delta.y).clamp(-4096.0, 4096.0);
                            actions.changed = true;
                        }
                        if !node.collapsed {
                            ui.separator();
                            egui::ScrollArea::vertical()
                                .id_salt(("rustel-patch-node-fields", id))
                                .max_height(PATCH_NODE_CONTENT_HEIGHT)
                                .show(ui, |ui| {
                                    actions.changed |= draw_patch_node_fields(
                                        ui,
                                        &mut node.kind,
                                        &mut node.midi_channel,
                                        id,
                                        shared,
                                        &mut file_ui.folder_picker,
                                        params,
                                        &mut file_ui.patch_message,
                                        midi_input_connected,
                                    );
                                });
                            ui.add_space(4.0);
                        }
                        ui.horizontal_wrapped(|ui| {
                            if let Some(input) = node.kind.input_kind() {
                                let connected = file_ui
                                    .patch_graph
                                    .connections
                                    .iter()
                                    .any(|wire| wire.target == id);
                                let optional_midi = matches!(node.kind, PatchNodeKind::MidiVst { .. });
                                let label = if connected {
                                    format!("← {} In ✓", input.label())
                                } else if optional_midi {
                                    "← MIDI In?".to_owned()
                                } else {
                                    format!("← {} In", input.label())
                                };
                                let response =
                                    ui.small_button(RichText::new(label).color(port_color(input)))
                                        .on_hover_text(if optional_midi {
                                            "Optional. Leave unconnected for a free-running MIDI generator, or connect a Note Pattern to drive a MIDI processor."
                                        } else {
                                            "Click an output first, then click this input."
                                        });
                                actions.input_port = Some(response.rect.center());
                                if response.clicked() {
                                    actions.input_clicked = true;
                                }
                                if connected
                                    && ui
                                        .small_button("Unhook")
                                        .on_hover_text("Disconnect every cable entering this block.")
                                        .clicked()
                                {
                                    actions.disconnect_input = true;
                                }
                            }
                            if let Some(output) = node.kind.output_kind() {
                                let selected = file_ui.patch_wire_from == Some(id);
                                let label = if selected {
                                    format!("{} Out …", output.label())
                                } else {
                                    format!("{} Out →", output.label())
                                };
                                let response = ui
                                    .with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.small_button(
                                                RichText::new(label).color(port_color(output)),
                                            )
                                        },
                                    )
                                    .inner;
                                actions.output_port = Some(response.rect.center());
                                if response.clicked() {
                                    actions.output_clicked = true;
                                }
                            }
                        });
                    });
            });

        let node_title = node.kind.title();
        let node_output_kind = node.kind.output_kind();
        port_positions.insert(id, (actions.input_port, actions.output_port));
        if actions.activate_block {
            match &node.kind {
                PatchNodeKind::Instrument {
                    instrument: InstrumentKind::Csound,
                    ..
                } => {
                    start_orc_picker(&mut file_ui.folder_picker, id, params);
                    file_ui.patch_message =
                        "Choose a Csound ORC file for this instrument block.".into();
                }
                PatchNodeKind::Instrument {
                    instrument: InstrumentKind::Vsti,
                    value,
                    ..
                }
                | PatchNodeKind::VstEffect { plugin: value, .. } => {
                    open_patch_vst_editor(value, shared, &mut file_ui.patch_message);
                }
                PatchNodeKind::MidiVst { plugin, .. } => {
                    open_patch_midi_editor(plugin, shared, &mut file_ui.patch_message);
                }
                _ => {}
            }
        }
        if actions.changed {
            changed = true;
            let dropped = file_ui.patch_graph.reconcile_connections();
            if dropped > 0 {
                file_ui.patch_message = format!(
                    "Removed {dropped} cable(s) that no longer match the changed port type."
                );
            }
        }
        if actions.disconnect_input {
            let incoming = file_ui
                .patch_graph
                .connections
                .iter()
                .filter(|wire| wire.target == id)
                .map(|wire| wire.source)
                .collect::<Vec<_>>();
            let removed = incoming
                .into_iter()
                .filter(|source| file_ui.patch_graph.disconnect(*source, id))
                .count();
            if removed > 0 {
                file_ui.patch_message =
                    format!("Disconnected {removed} cable(s) from {}.", node_title);
                changed = true;
            }
        }
        if actions.remove_clicked {
            removed_node = Some(id);
        }
        if actions.output_clicked {
            file_ui.patch_wire_from = Some(id);
            file_ui.patch_message = format!(
                "Choose a compatible input for the {} output.",
                node_output_kind.map_or("node", PortKind::label)
            );
        }
        if actions.input_clicked {
            if let Some(source) = file_ui.patch_wire_from.take() {
                new_connection = Some((source, id));
            } else {
                file_ui.patch_message = format!(
                    "Click an output port first, then choose the {} input.",
                    node_title
                );
            }
        }
    }
    if let Some(id) = removed_node {
        file_ui.patch_graph.remove_node(id);
        if file_ui.patch_wire_from == Some(id) {
            file_ui.patch_wire_from = None;
        }
        changed = true;
    }
    if let Some((source, target)) = new_connection {
        match file_ui.patch_graph.connect(source, target) {
            Ok(()) => {
                changed = true;
                file_ui.patch_message.clear();
            }
            Err(error) => file_ui.patch_message = error,
        }
    }
    let wire_painter = ui
        .ctx()
        .layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("rustel-patch-wires"),
        ))
        .with_clip_rect(canvas_rect);
    let mut remove_canvas_wire = None;
    for wire in &file_ui.patch_graph.connections {
        if let (Some((_, Some(from))), Some((Some(to), _))) = (
            port_positions.get(&wire.source),
            port_positions.get(&wire.target),
        ) {
            wire_painter.arrow(
                *from,
                *to - *from,
                egui::Stroke::new(2.5_f32, port_color(wire.signal)),
            );
            let midpoint = from.lerp(*to, 0.5);
            let clicked = egui::Area::new(egui::Id::new((
                "rustel-patch-wire-remove",
                wire.source,
                wire.target,
            )))
            .order(egui::Order::Foreground)
            .fixed_pos(midpoint - egui::vec2(12.0, 12.0))
            .show(ui.ctx(), |ui| {
                ui.add_sized([24.0, 24.0], egui::Button::new("×"))
                    .on_hover_text(
                        "Click × or double-click anywhere on this cable to disconnect it.",
                    )
                    .clicked()
            })
            .inner;
            let double_clicked_on_wire = ui.input(|input| {
                input
                    .pointer
                    .button_double_clicked(egui::PointerButton::Primary)
                    .then(|| input.pointer.interact_pos())
                    .flatten()
                    .is_some_and(|pointer| point_to_segment_distance(pointer, *from, *to) <= 10.0)
            });
            if clicked || double_clicked_on_wire {
                remove_canvas_wire = Some((wire.source, wire.target));
            }
        }
    }
    if let Some((source, target)) = remove_canvas_wire
        && file_ui.patch_graph.disconnect(source, target)
    {
        file_ui.patch_message = "Cable disconnected.".into();
        changed = true;
    }
    if let (Some(source_id), Some(to)) = (
        file_ui.patch_wire_from,
        ui.ctx().input(|input| input.pointer.hover_pos()),
    ) && let Some((_, Some(from))) = port_positions.get(&source_id)
    {
        let signal = file_ui
            .patch_graph
            .nodes
            .iter()
            .find(|node| node.id == source_id)
            .and_then(|node| node.kind.output_kind())
            .unwrap_or(PortKind::Midi);
        wire_painter.line_segment([*from, to], egui::Stroke::new(1.5_f32, port_color(signal)));
    }
    changed
}

fn draw_patch_node_fields(
    ui: &mut egui::Ui,
    kind: &mut PatchNodeKind,
    midi_channel: &mut Option<u8>,
    id: u64,
    shared: &Shared,
    folder_picker: &mut Option<FolderPicker>,
    params: &RustelParams,
    patch_message: &mut String,
    midi_input_connected: bool,
) -> bool {
    let mut changed = false;
    match kind {
        PatchNodeKind::NotePattern { expression } => {
            ui.small("Rustel / Strudel pattern source");
            changed |= ui
                .add(
                    TextEdit::singleline(expression)
                        .hint_text("note(\"c3 e3 g3\")")
                        .desired_width(PATCH_NODE_WIDTH - 32.0),
                )
                .changed();
        }
        PatchNodeKind::HostMidiInput => {
            ui.small("Receives MIDI note events from the DAW host.");
            ui.small(
                "Connect directly to an instrument; remove the default Note Pattern cable first.",
            );
            ui.small("The DAW sends notes; Rustel routes them to the connected target.");
        }
        PatchNodeKind::MidiVst { plugin, is_effect } => {
            ui.horizontal(|ui| {
                ui.small("Plugin type");
                changed |= ui.checkbox(is_effect, "MIDI effect").changed();
            });
            if midi_input_connected {
                ui.small("The connected Note Pattern drives this MIDI processor.");
            } else {
                ui.small("Leave the MIDI input unconnected to run a free-running generator.");
                ui.small("Connect it to a Rustel synth, scanned VSTi, or Csound instrument.");
                ui.small("For Csound, load an ORC and enable Allow native Csound.");
            }
            ui.small(
                "The MIDI editor opens independently; routing needs an active matching Patch.",
            );
            ui.small(
                "Closing its window keeps streaming; use Stop MIDI in the right panel to stop.",
            );
            if ui
                .button("Open MIDI")
                .on_hover_text("Open the MIDI VST editor without wiring the Patch first.")
                .clicked()
            {
                open_patch_midi_editor(plugin, shared, patch_message);
            }
            changed |= draw_plugin_picker(ui, plugin, id, shared, PluginPickerFilter::MidiSource);
        }
        PatchNodeKind::Instrument {
            instrument,
            value,
            orc_file,
        } => {
            let previous = *instrument;
            egui::ComboBox::from_id_salt(("rustel-patch-instrument", id))
                .selected_text(instrument.label())
                .width(PATCH_NODE_WIDTH - 32.0)
                .show_ui(ui, |ui| {
                    for choice in [
                        InstrumentKind::RustelSynth,
                        InstrumentKind::Sample,
                        InstrumentKind::Wavetable,
                        InstrumentKind::Graph,
                        InstrumentKind::Csound,
                        InstrumentKind::Vsti,
                    ] {
                        ui.selectable_value(instrument, choice, choice.label());
                    }
                });
            if previous != *instrument {
                *value = default_instrument_value(*instrument, shared);
                *orc_file = None;
                if *instrument != InstrumentKind::Csound {
                    *midi_channel = None;
                }
                changed = true;
            }
            match instrument {
                InstrumentKind::Vsti => {
                    ui.small("Choose a scanned VST3 instrument or enter its name.");
                    changed |=
                        draw_plugin_picker(ui, value, id, shared, PluginPickerFilter::Instrument);
                    draw_vst_editor_buttons(ui, value, shared, patch_message);
                }
                InstrumentKind::Graph => {
                    ui.small("KabelSalat expression");
                    changed |= ui
                        .add(
                            TextEdit::singleline(value)
                                .hint_text("sine(sFreq).mul(0.2).out()")
                                .desired_width(PATCH_NODE_WIDTH - 32.0),
                        )
                        .changed();
                }
                InstrumentKind::Csound => {
                    if midi_input_connected {
                        ui.horizontal_wrapped(|ui| {
                            ui.small("Live MIDI channel");
                            let selected = midi_channel
                                .map(|channel| format!("Channel {channel}"))
                                .unwrap_or_else(|| "All channels".into());
                            egui::ComboBox::from_id_salt(("rustel-patch-midi-channel", id))
                                .selected_text(selected)
                                .show_ui(ui, |ui| {
                                    changed |= ui
                                        .selectable_value(midi_channel, None, "All channels")
                                        .changed();
                                    for channel in 1..=16 {
                                        changed |= ui
                                            .selectable_value(
                                                midi_channel,
                                                Some(channel),
                                                format!("Channel {channel}"),
                                            )
                                            .changed();
                                    }
                                });
                        });
                        ui.small(
                            "Choose a different channel on each Csound block to split one MIDI source.",
                        );
                    }
                    ui.small(
                        "Load an ORC. A single-instrument file updates the target automatically; for multiple instruments, enter the one to use.",
                    );
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .button("Load ORC…")
                            .on_hover_text("Load an ORC file from disk.")
                            .clicked()
                        {
                            start_orc_picker(folder_picker, id, params);
                        }
                        if let Some(path) = orc_file.as_deref() {
                            let filename = std::path::Path::new(path)
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy();
                            ui.small(format!("ORC: {filename}"));
                            if ui.small_button("Clear ORC").clicked() {
                                *orc_file = None;
                                changed = true;
                            }
                        } else {
                            ui.small("No ORC file selected");
                        }
                    });
                    if let Some(path) = orc_file.as_deref() {
                        let root = params.csound_orchestra_root.lock().clone();
                        if !resolved_orc_path(path, &root).is_file() {
                            ui.colored_label(Color32::YELLOW, "The selected ORC file is missing.");
                        }
                    }
                    ui.small(
                        "Csound must be enabled in Transport. Only load orchestra files you trust.",
                    );
                    changed |= ui
                        .add(
                            TextEdit::singleline(value)
                                .hint_text("Csound instrument name")
                                .desired_width(PATCH_NODE_WIDTH - 32.0),
                        )
                        .changed();
                }
                _ => {
                    ui.small("Sound or sample name");
                    changed |= ui
                        .add(
                            TextEdit::singleline(value)
                                .hint_text("sine, bd, or wavetable name")
                                .desired_width(PATCH_NODE_WIDTH - 32.0),
                        )
                        .changed();
                }
            }
        }
        PatchNodeKind::Expression { signal, suffix } => {
            let previous = *signal;
            egui::ComboBox::from_id_salt(("rustel-patch-expression-signal", id))
                .selected_text(match signal {
                    ExpressionSignal::Midi => "MIDI / pattern",
                    ExpressionSignal::Audio => "Audio",
                })
                .width(PATCH_NODE_WIDTH - 32.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(signal, ExpressionSignal::Midi, "MIDI / pattern");
                    ui.selectable_value(signal, ExpressionSignal::Audio, "Audio");
                });
            if previous != *signal {
                changed = true;
            }
            ui.small("Rustel method suffix, for example .slow(2) or .gain(0.5)");
            changed |= ui
                .add(
                    TextEdit::singleline(suffix)
                        .hint_text(".slow(2)")
                        .desired_width(PATCH_NODE_WIDTH - 32.0),
                )
                .changed();
        }
        PatchNodeKind::VstEffect { plugin, parameters } => {
            ui.small("Scanned effect name");
            ui.small("The list includes all scanned plugins; choose one that accepts audio input.");
            changed |= draw_plugin_picker(ui, plugin, id, shared, PluginPickerFilter::Effect);
            draw_vst_editor_buttons(ui, plugin, shared, patch_message);
            ui.small("Optional Rustel parameter object");
            changed |= ui
                .add(
                    TextEdit::singleline(parameters)
                        .hint_text("{ mix: 0.5 }")
                        .desired_width(PATCH_NODE_WIDTH - 32.0),
                )
                .changed();
        }
        PatchNodeKind::Output => {
            ui.small("Mixes incoming audio branches to the plugin output.");
        }
    }
    changed
}

fn draw_vst_editor_buttons(ui: &mut egui::Ui, plugin: &str, shared: &Shared, message: &mut String) {
    let editors = shared
        .vst_editors
        .lock()
        .iter()
        .filter(|editor| editor.name.eq_ignore_ascii_case(plugin.trim()))
        .cloned()
        .collect::<Vec<_>>();
    ui.horizontal_wrapped(|ui| {
        if editors.len() == 1 {
            if ui.button("Open editor").on_hover_text(
                "Open the VST3's own controls for the playing instance. Evaluate this Patch first.",
            ).clicked() {
                shared.open_vst_plugin_editor(&editors[0]);
                *message = "Opening this VST3's own editor…".into();
            }
        } else if editors.len() > 1 {
            ui.menu_button("Open editor…", |ui| {
                ui.small("This plugin is used more than once. Choose its playing instance.");
                for (index, editor) in editors.iter().enumerate() {
                    let role = if editor.slot.stage == 4 { "instrument" } else { "effect" };
                    if ui.button(format!("{} · {role} · {}", index + 1, editor.name)).clicked() {
                        shared.open_vst_plugin_editor(editor);
                        *message = "Opening the selected VST3 instance…".into();
                        ui.close_menu();
                    }
                }
            });
        }
        if !editors.is_empty() && ui.small_button("Hide").clicked() {
            for editor in &editors {
                editor.close();
            }
        }
        let preview_entry = available_vst_plugins(shared)
            .into_iter()
            .find(|entry| entry.name.eq_ignore_ascii_case(plugin.trim()))
            ;
        if let Some(entry) = preview_entry {
            if ui
                .button("Preview copy")
                .on_hover_text(
                    "Open a separate plugin instance before Patch wiring. Its changes do not affect Patch playback.",
                )
                .clicked()
            {
                shared.request_vst_preview(&entry);
            }
            if shared.has_vst_preview(&entry.key)
                && ui.small_button("Close preview").clicked()
            {
                shared.close_vst_preview(&entry.key);
            }
        } else {
            ui.add_enabled(false, egui::Button::new("Preview copy"))
                .on_hover_text("Select a scanned VST3 to open its preview.");
        }
    });
}

fn open_patch_vst_editor(plugin: &str, shared: &Shared, message: &mut String) {
    let editors = shared
        .vst_editors
        .lock()
        .iter()
        .filter(|editor| editor.name.eq_ignore_ascii_case(plugin.trim()))
        .cloned()
        .collect::<Vec<_>>();
    match editors.as_slice() {
        [editor] => {
            shared.open_vst_plugin_editor(editor);
            *message = "Opening this VST3's editor…".into();
        }
        [] => {
            let entry = available_vst_plugins(shared)
                .into_iter()
                .find(|entry| entry.name.eq_ignore_ascii_case(plugin.trim()));
            if let Some(entry) = entry {
                shared.request_vst_preview(&entry);
                *message =
                    "Opening a separate VST3 preview copy; it does not change Patch playback."
                        .into();
            } else {
                *message = "Choose a scanned VST3 before opening its editor.".into();
            }
        }
        _ => {
            *message =
                "This plugin has multiple active instances. Use Open editor… to choose one.".into();
        }
    }
}

fn open_patch_midi_editor(plugin: &str, shared: &Shared, message: &mut String) {
    let entry = available_vst_plugins(shared).into_iter().find(|entry| {
        entry.name.eq_ignore_ascii_case(plugin.trim()) && is_active_midi_source(entry)
    });
    match entry {
        Some(entry) => match shared.open_live_midi_editor(&entry) {
            Ok(()) => {
                *message =
                    "Starting the MIDI VST editor window; Rustel will report when it is ready."
                        .into();
            }
            Err(error) => *message = error,
        },
        None => {
            *message = "Mark this scanned plugin as a MIDI source, then rescan.".into();
        }
    }
}

fn draw_plugin_picker(
    ui: &mut egui::Ui,
    selected: &mut String,
    id: u64,
    shared: &Shared,
    filter: PluginPickerFilter,
) -> bool {
    let plugins = available_vst_plugins(shared);
    let available_count = plugins
        .iter()
        .filter(|plugin| plugin_picker_matches(plugin, filter))
        .count();
    let selected_label = plugins
        .iter()
        .find(|plugin| plugin.name == *selected && plugin_picker_matches(plugin, filter))
        .map(|plugin| plugin_picker_label(plugin, filter))
        .unwrap_or(if selected.is_empty() {
            if available_count == 0 {
                format!("No scanned {} ({available_count})", filter.label())
            } else {
                format!("Choose {} ({available_count})", filter.label())
            }
        } else {
            selected.clone()
        });
    let mut changed = false;
    let response = egui::ComboBox::from_id_salt(("rustel-patch-plugin", id))
        .selected_text(selected_label)
        .width(PATCH_NODE_WIDTH - 34.0)
        .show_ui(ui, |ui| {
            if available_count == 0 {
                ui.small(filter.empty_message());
                ui.small("Open Plugin list above to review scan results.");
            }
            for plugin in &plugins {
                if !plugin_picker_matches(plugin, filter) {
                    continue;
                }
                if ui
                    .selectable_label(
                        *selected == plugin.name,
                        plugin_picker_label(plugin, filter),
                    )
                    .clicked()
                {
                    *selected = plugin.name.clone();
                    changed = true;
                }
            }
        });
    response
        .response
        .on_hover_text(format!("Full plugin name: {selected}"));
    changed |= ui
        .add(
            TextEdit::singleline(selected)
                .hint_text("Plugin name")
                .desired_width(PATCH_NODE_WIDTH - 32.0),
        )
        .on_hover_text(format!("Full plugin name: {selected}"))
        .changed();
    if available_count == 0 {
        ui.small(filter.empty_message());
    }
    changed
}

fn first_plugin_name(
    shared: &Shared,
    predicate: impl Fn(&VstPluginEntry) -> bool,
) -> Option<String> {
    available_vst_plugins(shared)
        .iter()
        .find(|plugin| predicate(plugin))
        .map(|plugin| plugin.name.clone())
}

fn plugin_picker_label(plugin: &VstPluginEntry, filter: PluginPickerFilter) -> String {
    match filter {
        PluginPickerFilter::Effect => {
            let class = if plugin.instrument {
                "Instrument"
            } else {
                "Effect"
            };
            let midi = if plugin.midi_source { " · MIDI" } else { "" };
            format!("{class}{midi} · {}", plugin_display_label(plugin))
        }
        PluginPickerFilter::Instrument | PluginPickerFilter::MidiSource => {
            let midi = if plugin.midi_source { "MIDI · " } else { "" };
            format!("{midi}{}", plugin_display_label(plugin))
        }
    }
}

fn default_instrument_value(kind: InstrumentKind, shared: &Shared) -> String {
    match kind {
        InstrumentKind::RustelSynth => "sine".into(),
        InstrumentKind::Sample => "bd".into(),
        InstrumentKind::Wavetable => "wt".into(),
        InstrumentKind::Graph => "sine(sFreq).mul(0.2).out()".into(),
        InstrumentKind::Csound => "triangle".into(),
        InstrumentKind::Vsti => {
            first_plugin_name(shared, |plugin| plugin.instrument).unwrap_or_default()
        }
    }
}

fn port_color(kind: PortKind) -> Color32 {
    let [red, green, blue] = kind.color();
    Color32::from_rgb(red, green, blue)
}

fn point_to_segment_distance(point: egui::Pos2, start: egui::Pos2, end: egui::Pos2) -> f32 {
    let segment = end - start;
    let length_squared = segment.length_sq();
    if length_squared <= f32::EPSILON {
        return point.distance(start);
    }
    let projection = ((point - start).dot(segment) / length_squared).clamp(0.0, 1.0);
    point.distance(start + segment * projection)
}

fn replace_char_range(
    source: &str,
    selection: std::ops::Range<usize>,
    replacement: &str,
) -> (String, usize) {
    let char_count = source.chars().count();
    let start = selection.start.min(char_count);
    let end = selection.end.min(char_count).max(start);
    let byte_at = |char_index: usize| {
        source
            .char_indices()
            .nth(char_index)
            .map_or(source.len(), |(byte, _)| byte)
    };
    let start_byte = byte_at(start);
    let end_byte = byte_at(end);
    let mut result =
        String::with_capacity(source.len() - (end_byte - start_byte) + replacement.len());
    result.push_str(&source[..start_byte]);
    result.push_str(replacement);
    result.push_str(&source[end_byte..]);
    (result, start + replacement.chars().count())
}

fn text_at_char_range(source: &str, selection: std::ops::Range<usize>) -> String {
    let start = selection.start.min(source.chars().count());
    let end = selection.end.min(source.chars().count()).max(start);
    source.chars().skip(start).take(end - start).collect()
}

fn find_vst_call_at_char(source: &str, cursor_char: usize) -> Option<VstCodeTarget> {
    let cursor_byte = source
        .char_indices()
        .nth(cursor_char)
        .map_or(source.len(), |(byte, _)| byte);
    for (call, kind) in [
        (".vst(", VstCallKind::Effect),
        (".vsti(", VstCallKind::Instrument),
    ] {
        for (start, _) in source.match_indices(call) {
            if start > 0
                && source[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|character| character.is_alphanumeric() || character == '_')
            {
                continue;
            }
            let open_paren = start + call.len() - 1;
            let bytes = source.as_bytes();
            let mut quote_at = open_paren + 1;
            while bytes.get(quote_at).is_some_and(u8::is_ascii_whitespace) {
                quote_at += 1;
            }
            let Some(&quote) = bytes.get(quote_at) else {
                continue;
            };
            if quote != b'"' && quote != b'\'' {
                continue;
            }
            let name_start = quote_at + 1;
            let mut name_end = name_start;
            let mut escaped = false;
            while let Some(&byte) = bytes.get(name_end) {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == quote {
                    break;
                }
                name_end += 1;
            }
            if bytes.get(name_end) != Some(&quote) {
                continue;
            }
            let name = decode_js_string(&source[name_start..name_end]);
            let Some(call_close_byte) = matching_delimiter(source, open_paren, b'(', b')') else {
                continue;
            };
            if cursor_byte < start || cursor_byte > call_close_byte {
                continue;
            }
            let mut after_name = name_end + 1;
            while bytes.get(after_name).is_some_and(u8::is_ascii_whitespace) {
                after_name += 1;
            }
            let has_second_argument = bytes.get(after_name) == Some(&b',');
            let parameter_object_bytes = if has_second_argument {
                let mut argument = after_name + 1;
                while bytes.get(argument).is_some_and(u8::is_ascii_whitespace) {
                    argument += 1;
                }
                (bytes.get(argument) == Some(&b'{'))
                    .then(|| {
                        matching_delimiter(source, argument, b'{', b'}').map(|end| argument..end)
                    })
                    .flatten()
            } else {
                None
            };
            return Some(VstCodeTarget {
                name,
                kind,
                name_bytes: name_start..name_end,
                call_close_byte,
                has_second_argument,
                parameter_object_bytes,
            });
        }
    }
    None
}

fn matching_delimiter(source: &str, open_at: usize, open: u8, close: u8) -> Option<usize> {
    let bytes = source.as_bytes();
    if bytes.get(open_at) != Some(&open) {
        return None;
    }
    let mut depth = 0_usize;
    let mut quote = None;
    let mut escaped = false;
    let mut index = open_at;
    while index < bytes.len() {
        let byte = bytes[index];
        if let Some(active_quote) = quote {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == active_quote {
                quote = None;
            }
        } else if byte == b'\'' || byte == b'"' || byte == b'`' {
            quote = Some(byte);
        } else if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            index += 2;
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            continue;
        } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index += 2;
            while index + 1 < bytes.len() && !(bytes[index] == b'*' && bytes[index + 1] == b'/') {
                index += 1;
            }
            index = (index + 2).min(bytes.len());
            continue;
        } else if byte == open {
            depth += 1;
        } else if byte == close {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(index);
            }
        }
        index += 1;
    }
    None
}

fn decode_js_string(source: &str) -> String {
    let mut decoded = String::with_capacity(source.len());
    let mut characters = source.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            decoded.push(character);
            continue;
        }
        match characters.next() {
            Some('n') => decoded.push('\n'),
            Some('r') => decoded.push('\r'),
            Some('t') => decoded.push('\t'),
            Some(escaped) => decoded.push(escaped),
            None => decoded.push('\\'),
        }
    }
    decoded
}

fn insert_vst_parameter(
    source: &str,
    target: &VstCodeTarget,
    parameter: &crate::engine::VstParameterChoice,
) -> Option<(String, usize)> {
    if target.has_second_argument && target.parameter_object_bytes.is_none() {
        return None;
    }
    let value = if parameter.default_value.is_finite() {
        let shown = format!("{:.4}", parameter.default_value.clamp(0.0, 1.0));
        shown.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        "0.5".to_owned()
    };
    let property = format!("{}: {value}", quoted_code_string(&parameter.key));
    let (position, insertion) = if let Some(object) = &target.parameter_object_bytes {
        let content = &source[object.start + 1..object.end];
        let position = object.start + 1 + content.trim_end().len();
        let insertion = if content.trim().is_empty() {
            format!(" {property}")
        } else {
            format!(", {property}")
        };
        (position, insertion)
    } else {
        (target.call_close_byte, format!(", {{ {property} }}"))
    };
    if position > source.len() || !source.is_char_boundary(position) {
        return None;
    }
    let mut updated = String::with_capacity(source.len() + insertion.len());
    updated.push_str(&source[..position]);
    updated.push_str(&insertion);
    updated.push_str(&source[position..]);
    let cursor = updated[..position + insertion.len()].chars().count();
    Some((updated, cursor))
}

fn clipboard_text() -> Result<String, String> {
    let mut clipboard = ClipboardContext::new()
        .map_err(|error| format!("Could not open the system clipboard: {error}"))?;
    clipboard
        .get_contents()
        .map_err(|error| format!("Could not read the system clipboard: {error}"))
}

fn quoted_code_string(value: &str) -> String {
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

fn plugin_example(name: &str, instrument: bool) -> String {
    let method = if instrument { "vsti" } else { "vst" };
    format!("note(\"c3 e3 g3\").{method}({})", quoted_code_string(name))
}

fn plugin_example_for_language(
    name: &str,
    instrument: bool,
    language: crate::score_files::ScoreLanguage,
) -> Option<String> {
    match language {
        crate::score_files::ScoreLanguage::Strudel => Some(plugin_example(name, instrument)),
        crate::score_files::ScoreLanguage::Mondo if instrument => Some(format!(
            "note [c3 e3 g3] # vsti {}",
            quoted_code_string(name)
        )),
        crate::score_files::ScoreLanguage::Mondo => Some(format!(
            "note [c3 e3 g3] # vst {}",
            quoted_code_string(name)
        )),
        crate::score_files::ScoreLanguage::Mini => None,
    }
}

fn plugin_midi_example(name: &str, instrument: bool, target: Option<&str>) -> String {
    let target = match target {
        Some(target) => format!("vsti {}", quoted_code_string(target)),
        None => "rustel \"sine\"".into(),
    };
    plugin_midi_target_example(name, instrument, &target)
}

fn plugin_midi_example_for_language(
    name: &str,
    instrument: bool,
    target: Option<&str>,
    language: crate::score_files::ScoreLanguage,
) -> Option<String> {
    match language {
        crate::score_files::ScoreLanguage::Strudel => {
            Some(plugin_midi_example(name, instrument, target))
        }
        crate::score_files::ScoreLanguage::Mondo => {
            let target = match target {
                Some(target) => format!("vsti {}", quoted_code_string(target)),
                None => "rustel \"sine\"".into(),
            };
            plugin_midi_target_example_for_language(name, instrument, &target, language)
        }
        crate::score_files::ScoreLanguage::Mini => {
            Some(plugin_midi_example(name, instrument, target))
        }
    }
}

fn plugin_midi_target_example(name: &str, instrument: bool, target: &str) -> String {
    let method = if instrument { "vsti" } else { "vst" };
    format!(
        "// MIDI target: {target}\nnote(\"c4\").{method}({})",
        quoted_code_string(name)
    )
}

fn plugin_midi_target_example_for_language(
    name: &str,
    instrument: bool,
    target: &str,
    language: crate::score_files::ScoreLanguage,
) -> Option<String> {
    let method = if instrument { "vsti" } else { "vst" };
    match language {
        crate::score_files::ScoreLanguage::Strudel => {
            Some(plugin_midi_target_example(name, instrument, target))
        }
        crate::score_files::ScoreLanguage::Mondo => Some(format!(
            "// MIDI target: {target}\nnote [c4] # {method} {}",
            quoted_code_string(name)
        )),
        crate::score_files::ScoreLanguage::Mini => {
            Some(plugin_midi_target_example(name, instrument, target))
        }
    }
}

fn draw_plugin_directory(
    ctx: &egui::Context,
    file_ui: &mut ScoreFileUi,
    shared: &Shared,
    language: crate::score_files::ScoreLanguage,
) {
    if !file_ui.plugin_directory_open {
        return;
    }
    let plugin_keys = shared
        .vst_plugins
        .lock()
        .iter()
        .map(|plugin| plugin.key.clone())
        .collect::<Vec<_>>();
    if file_ui.user_index_plugin_keys != plugin_keys {
        file_ui.user_index_plugin_keys = plugin_keys;
        file_ui.user_indexes_loaded = false;
    }
    if !file_ui.user_indexes_loaded {
        match crate::vst_catalog::VstCatalog::load() {
            Ok(catalog) => file_ui.user_indexes = catalog.user_indexes().to_vec(),
            Err(error) => file_ui.message = error,
        }
        file_ui.user_indexes_loaded = true;
    }

    let mut open = file_ui.plugin_directory_open;
    let mut close_after_insert = false;
    egui::Window::new("VST3 Plugin Directory")
        .open(&mut open)
        .default_size(egui::vec2(760.0, 620.0))
        .resizable(true)
        .show(ctx, |ui| {
            if file_ui.midi_sample_target.is_empty() {
                file_ui.midi_sample_target = "bd".into();
            }
            if file_ui.midi_wavetable_target.is_empty() {
                file_ui.midi_wavetable_target = "wt_x".into();
            }
            if file_ui.midi_graph_target.is_empty() {
                file_ui.midi_graph_target = "sine(sFreq).mul(0.2).out()".into();
            }
            let mut plugins = shared.vst_plugins.lock().clone();
            let blacklisted_bundles = shared.vst_blacklisted_bundles.lock().clone();
            plugins.retain(|plugin| {
                !blacklisted_bundles
                    .iter()
                    .any(|bundle| same_bundle_path(bundle, &plugin.bundle))
            });
            let plugin_message = shared.vst_plugins_message.lock().clone();
            let saved_sort = *shared.vst_sort.lock();
            let mut sort = saved_sort;
            let midi_source_count = plugins
                .iter()
                .filter(|plugin| is_active_midi_source(plugin))
                .count();

            let active_index_name = file_ui
                .active_user_index
                .and_then(|id| file_ui.user_indexes.iter().find(|index| index.id == id))
                .map(|index| index.name.clone())
                .unwrap_or_else(|| "User indexes".into());
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!("{} scanned", plugins.len()));
                if ui
                    .selectable_label(
                        !file_ui.plugin_directory_midi_only
                            && file_ui.active_user_index.is_none(),
                        format!("All plugins ({})", plugins.len()),
                    )
                    .clicked()
                {
                    file_ui.plugin_directory_midi_only = false;
                    file_ui.active_user_index = None;
                }
                if ui
                    .selectable_label(
                        file_ui.plugin_directory_midi_only,
                        format!("MIDI index ({midi_source_count} active)"),
                    )
                    .clicked()
                {
                    file_ui.plugin_directory_midi_only = true;
                    file_ui.active_user_index = None;
                }
                egui::ComboBox::from_id_salt("rustel-user-plugin-index")
                    .selected_text(active_index_name)
                    .show_ui(ui, |ui| {
                        for index in &file_ui.user_indexes {
                            if ui
                                .selectable_value(
                                    &mut file_ui.active_user_index,
                                    Some(index.id),
                                    &index.name,
                                )
                                .clicked()
                            {
                                file_ui.plugin_directory_midi_only = false;
                                file_ui.rename_user_index_name = index.name.clone();
                                file_ui.subfolder_parent.clear();
                            }
                        }
                    });
            });
            let mut create_index = false;
            ui.horizontal(|ui| {
                ui.add(
                    TextEdit::singleline(&mut file_ui.new_user_index_name)
                        .desired_width(220.0)
                        .hint_text("New user index name"),
                );
                create_index = ui.button("Create index").clicked();
            });
            if create_index {
                match crate::vst_catalog::VstCatalog::create_user_index(
                    &file_ui.new_user_index_name,
                ) {
                    Ok(index) => {
                        file_ui.new_user_index_name.clear();
                        file_ui.rename_user_index_name = index.name.clone();
                        file_ui.active_user_index = Some(index.id);
                        file_ui.user_indexes.push(index);
                    }
                    Err(error) => file_ui.message = error,
                }
            }
            let active_index = file_ui
                .active_user_index
                .and_then(|id| file_ui.user_indexes.iter().find(|index| index.id == id).cloned());
            let mut rename_index = false;
            let mut open_delete_confirmation = false;
            let mut create_subfolder = false;
            if let Some(index) = &active_index {
                if file_ui.rename_user_index_name.is_empty() {
                    file_ui.rename_user_index_name = index.name.clone();
                }
                if !index.folders.contains(&file_ui.subfolder_parent) {
                    file_ui.subfolder_parent.clear();
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label("Index:");
                    ui.add(
                        TextEdit::singleline(&mut file_ui.rename_user_index_name)
                            .desired_width(180.0),
                    );
                    rename_index = ui.button("Rename").clicked();
                    if ui.button("Delete index…").clicked() {
                        open_delete_confirmation = true;
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label("Create subfolder under");
                    egui::ComboBox::from_id_salt("rustel-user-index-folder-parent")
                        .selected_text(if file_ui.subfolder_parent.is_empty() {
                            "Root"
                        } else {
                            file_ui.subfolder_parent.as_str()
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut file_ui.subfolder_parent,
                                String::new(),
                                "Root",
                            );
                            for folder in &index.folders {
                                ui.selectable_value(
                                    &mut file_ui.subfolder_parent,
                                    folder.clone(),
                                    folder,
                                );
                            }
                        });
                    ui.add(
                        TextEdit::singleline(&mut file_ui.new_subfolder_name)
                            .desired_width(180.0)
                            .hint_text("Subfolder name"),
                    );
                    create_subfolder = ui.button("Create subfolder").clicked();
                });
            }
            if rename_index {
                if let Some(id) = file_ui.active_user_index {
                    match crate::vst_catalog::VstCatalog::rename_user_index(
                        id,
                        &file_ui.rename_user_index_name,
                    ) {
                        Ok(()) => {
                            if let Some(index) =
                                file_ui.user_indexes.iter_mut().find(|index| index.id == id)
                            {
                                index.name = file_ui.rename_user_index_name.trim().to_owned();
                            }
                        }
                        Err(error) => file_ui.message = error,
                    }
                }
            }
            if create_subfolder {
                if let Some(id) = file_ui.active_user_index {
                    match crate::vst_catalog::VstCatalog::create_user_subfolder(
                        id,
                        &file_ui.subfolder_parent,
                        &file_ui.new_subfolder_name,
                    ) {
                        Ok(folder) => {
                            if let Some(index) =
                                file_ui.user_indexes.iter_mut().find(|index| index.id == id)
                            {
                                index.folders.push(folder);
                                index.folders.sort_by_key(|path| path.to_ascii_lowercase());
                            }
                            file_ui.new_subfolder_name.clear();
                        }
                        Err(error) => file_ui.message = error,
                    }
                }
            }
            if open_delete_confirmation {
                file_ui.delete_user_index_confirm = true;
            }
            let mut delete_index = false;
            let mut cancel_delete_index = false;
            if file_ui.delete_user_index_confirm {
                egui::Window::new("Delete user index?")
                    .id(egui::Id::new("rustel-delete-user-vst-index"))
                    .collapsible(false)
                    .resizable(false)
                    .show(ctx, |ui| {
                        ui.label("This removes the index and its organization only. Plugin files are not deleted.");
                        ui.horizontal(|ui| {
                            delete_index = ui.button("Delete index").clicked();
                            cancel_delete_index = ui.button("Cancel").clicked();
                        });
                    });
            }
            if delete_index || cancel_delete_index {
                file_ui.delete_user_index_confirm = false;
            }
            if delete_index
                && let Some(id) = file_ui.active_user_index
            {
                match crate::vst_catalog::VstCatalog::delete_user_index(id) {
                    Ok(()) => {
                        file_ui.user_indexes.retain(|index| index.id != id);
                        file_ui.active_user_index = None;
                        file_ui.rename_user_index_name.clear();
                    }
                    Err(error) => file_ui.message = error,
                }
            }
            if ui
                .button("Repair plugin index")
                .on_hover_text(
                    "Refresh folders, hide missing bundles, and retry only new or failed scans. Keeps successful results, plugin files, and MIDI tags.",
                )
                .clicked()
            {
                shared.request_vst_repair();
            }
            ui.small("Successful cached scans are kept. Only new, unscanned, or failed bundles are retried; plugin files and MIDI tags are preserved.");
            if let Some(progress) = rustel_runtime::vst::scan_progress() {
                let current_bundle = progress.read.saturating_add(1).min(progress.bundles);
                ui.colored_label(
                    Color32::LIGHT_BLUE,
                    format!(
                        "Scanning: {} — bundle {current_bundle}/{}",
                        progress.plugin, progress.bundles
                    ),
                );
            }
            if !plugin_message.is_empty() {
                ui.colored_label(Color32::LIGHT_BLUE, &plugin_message);
            }
            let mut restore_bundle = None;
            if !blacklisted_bundles.is_empty() {
                ui.collapsing(
                    format!("Blacklisted bundles ({})", blacklisted_bundles.len()),
                    |ui| {
                        ui.small(
                            "These bundles are skipped during scans. Unblacklist one to scan it again.",
                        );
                        for bundle in &blacklisted_bundles {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    bundle
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy(),
                                )
                                .on_hover_text(bundle.display().to_string());
                                if ui.small_button("Unblacklist").clicked() {
                                    restore_bundle = Some(bundle.clone());
                                }
                            });
                        }
                    },
                );
            }
            if let Some(bundle) = restore_bundle {
                match crate::vst_catalog::VstCatalog::set_bundle_blacklisted(&bundle, false) {
                    Ok(()) => {
                        shared
                            .vst_blacklisted_bundles
                            .lock()
                            .retain(|saved| !same_bundle_path(saved, &bundle));
                        shared.request_vst_repair();
                        file_ui.message = format!(
                            "Removed {} from the blacklist. Rustel will scan it again.",
                            bundle
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                        );
                    }
                    Err(error) => file_ui.message = error,
                }
            }
            let preview_message = shared.vst_preview_message.lock().clone();
            if !preview_message.is_empty() {
                ui.colored_label(Color32::LIGHT_BLUE, preview_message);
            }
            ui.horizontal(|ui| {
                ui.add(
                    TextEdit::singleline(&mut file_ui.plugin_search)
                        .desired_width(260.0)
                        .hint_text("Search name, vendor, category, MIDI tag"),
                );
                egui::ComboBox::from_id_salt("rustel-vst-directory-sort")
                    .selected_text(sort.label())
                    .show_ui(ui, |ui| {
                        for option in [
                            crate::vst_catalog::VstSort::Name,
                            crate::vst_catalog::VstSort::Manufacturer,
                            crate::vst_catalog::VstSort::Type,
                            crate::vst_catalog::VstSort::Category,
                            crate::vst_catalog::VstSort::MidiFirst,
                            crate::vst_catalog::VstSort::Manual,
                        ] {
                            ui.selectable_value(&mut sort, option, option.label());
                        }
                    });
            });
            if sort != saved_sort {
                *shared.vst_sort.lock() = sort;
            }
            sort_vst_plugins(&mut plugins, sort);
            let total_plugins = plugins.len();

            let query = file_ui.plugin_search.trim().to_ascii_lowercase();
            let visible_indices = plugins
                .iter()
                .enumerate()
                .filter_map(|(index, plugin)| {
                    let in_selected_view =
                        !file_ui.plugin_directory_midi_only || is_active_midi_source(plugin);
                    (in_selected_view && plugin_matches_search(plugin, &query)).then_some(index)
                })
                .collect::<Vec<_>>();
            if file_ui.plugin_directory_midi_only {
                ui.small(format!(
                    "Showing {} active MIDI sources. Only present, successfully scanned plugins appear here; unavailable plugins keep their saved tags.",
                    visible_indices.len()
                ));
            } else {
                ui.small(format!(
                    "Showing {} of {}. MIDI sources also stay in All plugins with their instrument/effect type.",
                    visible_indices.len(),
                    plugins.len()
                ));
            }
            let targets = plugins
                .iter()
                .filter(|plugin| plugin.instrument)
                .cloned()
                .collect::<Vec<_>>();
            let mut user_indexes = file_ui.user_indexes.clone();
            let mut directory_changed = sort != saved_sort;
            let mut reorder = None;
            let selected_collection = file_ui
                .active_user_index
                .and_then(|id| user_indexes.iter().find(|index| index.id == id).cloned());
            let mut collection_actions = Vec::new();

            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if let Some(index) = &selected_collection {
                        draw_user_index_view(
                            ui,
                            index,
                            &plugins,
                            &query,
                            sort,
                            &mut collection_actions,
                        );
                    } else if plugins.is_empty() {
                        ui.small("After scanning, open this list to browse all found instruments and effects.");
                    } else if visible_indices.is_empty()
                        && file_ui.plugin_directory_midi_only
                        && midi_source_count == 0
                    {
                        ui.label("No active plugins in the MIDI index.");
                        ui.small("Only present, successfully scanned sources appear here. Saved MIDI tags remain if a plugin is unavailable.");
                    } else if visible_indices.is_empty() {
                        ui.label("No plugins match that search.");
                    } else if matches!(
                        sort,
                        crate::vst_catalog::VstSort::Manual
                            | crate::vst_catalog::VstSort::MidiFirst
                    ) || file_ui.plugin_directory_midi_only
                    {
                        let can_reorder = sort == crate::vst_catalog::VstSort::Manual
                            && query.is_empty()
                            && !file_ui.plugin_directory_midi_only;
                        for &index in &visible_indices {
                            draw_plugin_row(
                                ui,
                                shared,
                                &mut plugins[index],
                                &targets,
                                &mut user_indexes,
                                index,
                                total_plugins,
                                sort,
                                can_reorder,
                                &mut directory_changed,
                                &mut reorder,
                                &mut close_after_insert,
                                file_ui,
                                language,
                            );
                        }
                        if sort == crate::vst_catalog::VstSort::Manual && !query.is_empty() {
                            ui.small("Clear the search to rearrange the full manual list.");
                        } else if sort == crate::vst_catalog::VstSort::Manual
                            && file_ui.plugin_directory_midi_only
                        {
                            ui.small("Choose All plugins to change the full manual order.");
                        }
                    } else if sort == crate::vst_catalog::VstSort::Manufacturer {
                        let mut groups = std::collections::BTreeMap::<String, Vec<usize>>::new();
                        for &index in &visible_indices {
                            let manufacturer = manufacturer_group(&plugins[index]);
                            groups.entry(manufacturer).or_default().push(index);
                        }
                        for (manufacturer, indices) in groups {
                            egui::CollapsingHeader::new(format!(
                                "{manufacturer} ({})",
                                indices.len()
                            ))
                            .default_open(true)
                            .show(ui, |ui| {
                                for index in indices {
                                    draw_plugin_row(
                                        ui,
                                        shared,
                                        &mut plugins[index],
                                        &targets,
                                        &mut user_indexes,
                                        index,
                                        total_plugins,
                                        sort,
                                        false,
                                        &mut directory_changed,
                                        &mut reorder,
                                        &mut close_after_insert,
                                        file_ui,
                                        language,
                                    );
                                }
                            });
                        }
                    } else {
                        let mut groups =
                            std::collections::BTreeMap::<
                                String,
                                std::collections::BTreeMap<String, Vec<usize>>,
                            >::new();
                        for &index in &visible_indices {
                            let (type_group, category_group) =
                                plugin_category_group(&plugins[index]);
                            groups
                                .entry(type_group)
                                .or_default()
                                .entry(category_group)
                                .or_default()
                                .push(index);
                        }
                        for (type_group, categories) in groups {
                            let group_count = categories.values().map(Vec::len).sum::<usize>();
                            egui::CollapsingHeader::new(format!(
                                "{type_group} ({group_count})"
                            ))
                            .default_open(true)
                            .show(ui, |ui| {
                                for (category, indices) in categories {
                                    egui::CollapsingHeader::new(format!(
                                        "{category} ({})",
                                        indices.len()
                                    ))
                                    .default_open(true)
                                    .show(ui, |ui| {
                                        for index in indices {
                                            draw_plugin_row(
                                                ui,
                                                shared,
                                                &mut plugins[index],
                                                &targets,
                                                &mut user_indexes,
                                                index,
                                                total_plugins,
                                                sort,
                                                false,
                                                &mut directory_changed,
                                                &mut reorder,
                                                &mut close_after_insert,
                                                file_ui,
                                                language,
                                            );
                                        }
                                    });
                                }
                            });
                        }
                    }

                    if let Some((index, direction)) = reorder {
                        let next = if direction < 0 {
                            index.saturating_sub(1)
                        } else {
                            (index + 1).min(plugins.len().saturating_sub(1))
                        };
                        if next != index {
                            plugins.swap(index, next);
                            for (position, plugin) in plugins.iter_mut().enumerate() {
                                plugin.order = position as u64 * 1024;
                            }
                            directory_changed = true;
                        }
                    }
                });

            if file_ui.active_user_index.is_none() {
                file_ui.user_indexes = user_indexes;
            }
            for action in collection_actions {
                let result = match action {
                    UserIndexAction::SetFolder {
                        index_id,
                        plugin_key,
                        folder,
                    } => crate::vst_catalog::VstCatalog::set_user_index_member(
                        index_id,
                        &plugin_key,
                        &folder,
                    ),
                    UserIndexAction::Remove {
                        index_id,
                        plugin_key,
                    } => crate::vst_catalog::VstCatalog::remove_user_index_member(
                        index_id,
                        &plugin_key,
                    ),
                    UserIndexAction::DeleteEmptyFolder { index_id, folder } => {
                        crate::vst_catalog::VstCatalog::delete_empty_user_subfolder(
                            index_id, &folder,
                        )
                    }
                };
                match result {
                    Ok(()) => match crate::vst_catalog::VstCatalog::load() {
                        Ok(catalog) => file_ui.user_indexes = catalog.user_indexes().to_vec(),
                        Err(error) => file_ui.message = error,
                    },
                    Err(error) => file_ui.message = error,
                }
            }

            if directory_changed {
                *shared.vst_plugins.lock() = plugins.clone();
                if let Err(error) = save_plugin_directory(sort, &plugins) {
                    file_ui.message = error;
                }
            }
        });
    file_ui.plugin_directory_open = open && !close_after_insert;
}

fn draw_plugin_row(
    ui: &mut egui::Ui,
    shared: &Shared,
    plugin: &mut crate::engine::VstPluginEntry,
    targets: &[crate::engine::VstPluginEntry],
    user_indexes: &mut Vec<crate::vst_catalog::UserPluginIndex>,
    index: usize,
    total: usize,
    sort: crate::vst_catalog::VstSort,
    can_reorder: bool,
    directory_changed: &mut bool,
    reorder: &mut Option<(usize, i8)>,
    close_after_insert: &mut bool,
    file_ui: &mut ScoreFileUi,
    language: crate::score_files::ScoreLanguage,
) {
    let mut add_to_index = None;
    ui.group(|ui| {
        ui.horizontal_wrapped(|ui| {
            ui.strong(plugin_display_label(plugin))
                .on_hover_text(plugin.bundle.display().to_string());
            ui.small(if plugin.instrument {
                "Instrument"
            } else {
                "Effect / processor"
            });
            if plugin.midi_source {
                ui.small("MIDI");
            }
        });
        if let Some(error) = &plugin.scan_error {
            ui.colored_label(
                Color32::YELLOW,
                format!("Rustel scan could not load this copy: {error}"),
            );
            if ui
                .small_button("Blacklist bundle")
                .on_hover_text("Skip this entire .vst3 bundle during future scans.")
                .clicked()
            {
                match crate::vst_catalog::VstCatalog::set_bundle_blacklisted(&plugin.bundle, true) {
                    Ok(()) => {
                        let mut blacklisted = shared.vst_blacklisted_bundles.lock();
                        if !blacklisted
                            .iter()
                            .any(|saved| same_bundle_path(saved, &plugin.bundle))
                        {
                            blacklisted.push(plugin.bundle.clone());
                        }
                        drop(blacklisted);
                        shared.request_vst_repair();
                        file_ui.message = format!(
                            "Blacklisted {}. Rustel will skip this bundle on future scans.",
                            plugin
                                .bundle
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                        );
                    }
                    Err(error) => file_ui.message = error,
                }
            }
        }
        let vendor = if plugin.vendor.is_empty() {
            "Vendor unavailable"
        } else {
            &plugin.vendor
        };
        let category = if plugin.categories.is_empty() {
            "VST3 category unavailable"
        } else {
            &plugin.categories
        };
        ui.small(format!("{vendor} · {category}"));
        ui.horizontal_wrapped(|ui| {
            let preview_open = shared.has_vst_preview(&plugin.key);
            if plugin.scan_succeeded
                && ui
                    .small_button("Rescan this VST")
                    .on_hover_text(
                        "Force a fresh scan of this .vst3 bundle only, updating its plugin names without rescanning other bundles.",
                    )
                    .clicked()
            {
                shared.request_vst_bundle_rescan(plugin);
            }
            if ui
                .small_button(if preview_open {
                    "Close preview"
                } else {
                    "Preview copy"
                })
                .on_hover_text(
                    "A separate plugin instance. Changes here do not change Patch playback.",
                )
                .clicked()
            {
                if preview_open {
                    shared.close_vst_preview(&plugin.key);
                } else {
                    shared.request_vst_preview(plugin);
                }
            }
            if plugin.midi_source && plugin.scan_succeeded && ui.small_button("Open MIDI").clicked()
            {
                if let Err(error) = shared.open_live_midi_editor(plugin) {
                    file_ui.patch_message = error;
                } else {
                    file_ui.patch_message =
                        "Starting the MIDI VST editor window; Rustel will report when it is ready."
                            .into();
                }
            }
            let insert_label = if plugin.instrument {
                "Insert instrument"
            } else {
                "Insert effect"
            };
            if ui
                .add_enabled(
                    language != crate::score_files::ScoreLanguage::Mini,
                    egui::Button::new(insert_label),
                )
                .clicked()
            {
                file_ui.pending_insert =
                    plugin_example_for_language(&plugin.name, plugin.instrument, language);
                *close_after_insert = true;
            }
            if language == crate::score_files::ScoreLanguage::Mini {
                ui.small("Choose Strudel or Mondo to insert a VST call.");
            }
            let midi_index_label = if plugin.midi_source {
                "Remove from MIDI index"
            } else {
                "Add to MIDI index"
            };
            let can_add_to_midi_index = plugin.scan_succeeded || plugin.midi_source;
            if ui
                .add_enabled(can_add_to_midi_index, egui::Button::new(midi_index_label))
                .clicked()
            {
                plugin.midi_source = !plugin.midi_source;
                *directory_changed = true;
            }
            if !can_add_to_midi_index {
                ui.small("Scan this plugin successfully before adding it to the MIDI index.");
            }
            if !user_indexes.is_empty() {
                ui.menu_button("Add to index", |ui| {
                    for collection in user_indexes.iter() {
                        ui.menu_button(&collection.name, |ui| {
                            if ui.button("Root").clicked() {
                                add_to_index = Some((collection.id, String::new()));
                                ui.close_menu();
                            }
                            for folder in &collection.folders {
                                if ui.button(folder).clicked() {
                                    add_to_index = Some((collection.id, folder.clone()));
                                    ui.close_menu();
                                }
                            }
                        });
                    }
                });
            }
            if language == crate::score_files::ScoreLanguage::Mini {
                ui.small(
                    "MIDI source routing uses directives, so it also works in Mini-notation mode.",
                );
            }
            ui.menu_button("MIDI source", |ui| {
                ui.small("For a plugin that outputs MIDI; the tag is optional.");
                if ui.button("Route to Rustel sine").clicked() {
                    file_ui.pending_insert = plugin_midi_example_for_language(
                        &plugin.name,
                        plugin.instrument,
                        None,
                        language,
                    );
                    *close_after_insert = true;
                    ui.close_menu();
                }
                ui.menu_button("Rustel sample", |ui| {
                    ui.label("Sample name available to Rustel:");
                    ui.text_edit_singleline(&mut file_ui.midi_sample_target);
                    if ui.button("Insert sample route").clicked()
                        && !file_ui.midi_sample_target.trim().is_empty()
                    {
                        file_ui.pending_insert = plugin_midi_target_example_for_language(
                            &plugin.name,
                            plugin.instrument,
                            &format!(
                                "sample {}",
                                quoted_code_string(file_ui.midi_sample_target.trim())
                            ),
                            language,
                        );
                        *close_after_insert = true;
                        ui.close_menu();
                    }
                });
                ui.menu_button("Rustel wavetable", |ui| {
                    ui.label("Wavetable name available to Rustel:");
                    ui.text_edit_singleline(&mut file_ui.midi_wavetable_target);
                    if ui.button("Insert wavetable route").clicked()
                        && !file_ui.midi_wavetable_target.trim().is_empty()
                    {
                        file_ui.pending_insert = plugin_midi_target_example_for_language(
                            &plugin.name,
                            plugin.instrument,
                            &format!(
                                "wavetable {}",
                                quoted_code_string(file_ui.midi_wavetable_target.trim())
                            ),
                            language,
                        );
                        *close_after_insert = true;
                        ui.close_menu();
                    }
                });
                ui.menu_button("KabelSalat graph", |ui| {
                    ui.label("Graph expression; use sFreq/sGate and send sound to .out():");
                    ui.text_edit_singleline(&mut file_ui.midi_graph_target);
                    if ui.button("Insert graph route").clicked()
                        && !file_ui.midi_graph_target.trim().is_empty()
                    {
                        file_ui.pending_insert = plugin_midi_target_example_for_language(
                            &plugin.name,
                            plugin.instrument,
                            &format!("graph {}", file_ui.midi_graph_target.trim()),
                            language,
                        );
                        *close_after_insert = true;
                        ui.close_menu();
                    }
                });
                for target in targets {
                    if ui.button(format!("Route to {}", target.name)).clicked() {
                        file_ui.pending_insert = plugin_midi_example_for_language(
                            &plugin.name,
                            plugin.instrument,
                            Some(&target.name),
                            language,
                        );
                        *close_after_insert = true;
                        ui.close_menu();
                    }
                }
            });
            if can_reorder && sort == crate::vst_catalog::VstSort::Manual {
                ui.add_enabled_ui(index > 0, |ui| {
                    if ui.small_button("↑").clicked() {
                        *reorder = Some((index, -1));
                    }
                });
                ui.add_enabled_ui(index + 1 < total, |ui| {
                    if ui.small_button("↓").clicked() {
                        *reorder = Some((index, 1));
                    }
                });
            }
        });
        ui.collapsing("Edit display label", |ui| {
            let mut label = plugin.display_label.clone();
            let response = ui.add(
                TextEdit::singleline(&mut label)
                    .id(egui::Id::new(("rustel-vst-label", plugin.key.clone())))
                    .hint_text("Optional display label"),
            );
            if response.changed() {
                plugin.display_label = label;
                *directory_changed = true;
            }
        });
    });
    if let Some((index_id, folder)) = add_to_index {
        match crate::vst_catalog::VstCatalog::set_user_index_member(index_id, &plugin.key, &folder)
        {
            Ok(()) => {
                if let Some(collection) = user_indexes.iter_mut().find(|index| index.id == index_id)
                {
                    if let Some(member) = collection
                        .members
                        .iter_mut()
                        .find(|member| member.plugin_key == plugin.key)
                    {
                        member.folder = folder;
                    } else {
                        collection
                            .members
                            .push(crate::vst_catalog::UserPluginIndexMember {
                                plugin_key: plugin.key.clone(),
                                folder,
                            });
                    }
                }
                file_ui.message = "Plugin added to the user index.".into();
            }
            Err(error) => file_ui.message = error,
        }
    }
}

fn plugin_matches_search(plugin: &crate::engine::VstPluginEntry, query: &str) -> bool {
    query.is_empty()
        || [
            plugin_display_label(plugin),
            &plugin.name,
            &plugin.vendor,
            &plugin.categories,
            if plugin.instrument {
                "instrument"
            } else {
                "effect processor"
            },
            if plugin.midi_source {
                "MIDI usable"
            } else {
                ""
            },
        ]
        .iter()
        .any(|field| field.to_ascii_lowercase().contains(query))
}

fn plugin_category_group(plugin: &crate::engine::VstPluginEntry) -> (String, String) {
    let type_group = if plugin.instrument {
        "Instruments"
    } else {
        "Effects / processors"
    };
    let parts = plugin
        .categories
        .split('|')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let subcategory = match parts.as_slice() {
        [] => "Uncategorized".to_owned(),
        [only] => (*only).to_owned(),
        [_, rest @ ..] => rest.join(" / "),
    };
    (type_group.to_owned(), subcategory)
}

#[derive(Default)]
struct UserIndexFolderTree {
    members: Vec<String>,
    folders: std::collections::BTreeMap<String, UserIndexFolderTree>,
}

enum UserIndexAction {
    SetFolder {
        index_id: u64,
        plugin_key: String,
        folder: String,
    },
    Remove {
        index_id: u64,
        plugin_key: String,
    },
    DeleteEmptyFolder {
        index_id: u64,
        folder: String,
    },
}

fn user_index_folder_tree(index: &crate::vst_catalog::UserPluginIndex) -> UserIndexFolderTree {
    let mut root = UserIndexFolderTree::default();
    for folder in &index.folders {
        let mut current = &mut root;
        for part in folder.split('/') {
            current = current.folders.entry(part.to_owned()).or_default();
        }
    }
    for member in &index.members {
        let mut current = &mut root;
        for part in member.folder.split('/').filter(|part| !part.is_empty()) {
            current = current.folders.entry(part.to_owned()).or_default();
        }
        current.members.push(member.plugin_key.clone());
    }
    root
}

fn draw_user_index_view(
    ui: &mut egui::Ui,
    index: &crate::vst_catalog::UserPluginIndex,
    plugins: &[VstPluginEntry],
    query: &str,
    sort: crate::vst_catalog::VstSort,
    actions: &mut Vec<UserIndexAction>,
) {
    ui.small(format!(
        "{} plugin(s) organized in {} subfolder(s). Plugins can belong to other indexes too.",
        index.members.len(),
        index.folders.len()
    ));
    if index.members.is_empty() {
        ui.label("This index is empty. Browse All plugins and use Add to index on a plugin.");
    }
    let tree = user_index_folder_tree(index);
    draw_user_index_folder(ui, index, "", &tree, plugins, query, sort, actions);
}

#[allow(clippy::too_many_arguments)]
fn draw_user_index_folder(
    ui: &mut egui::Ui,
    index: &crate::vst_catalog::UserPluginIndex,
    folder_path: &str,
    node: &UserIndexFolderTree,
    plugins: &[VstPluginEntry],
    query: &str,
    sort: crate::vst_catalog::VstSort,
    actions: &mut Vec<UserIndexAction>,
) {
    let mut members = node.members.clone();
    members.sort_by(|left, right| {
        let left_plugin = plugins.iter().find(|plugin| plugin.key == *left);
        let right_plugin = plugins.iter().find(|plugin| plugin.key == *right);
        match (left_plugin, right_plugin) {
            (Some(left), Some(right)) => compare_vst_plugins(left, right, sort),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => left.cmp(right),
        }
    });
    for key in members {
        let plugin = plugins.iter().find(|plugin| plugin.key == key);
        if let Some(plugin) = plugin
            && !query.is_empty()
            && !plugin_matches_search(plugin, query)
        {
            continue;
        }
        ui.horizontal_wrapped(|ui| {
            if let Some(plugin) = plugin {
                ui.label(plugin_display_label(plugin))
                    .on_hover_text(plugin.bundle.display().to_string());
                ui.small(manufacturer_group(plugin));
            } else {
                ui.colored_label(Color32::YELLOW, "Unavailable plugin");
                ui.small(key.clone()).on_hover_text(key.clone());
            }
            let current_folder = index
                .members
                .iter()
                .find(|member| member.plugin_key == key)
                .map(|member| member.folder.as_str())
                .unwrap_or("");
            egui::ComboBox::from_id_salt(("user-index-member-folder", index.id, key.as_str()))
                .selected_text(if current_folder.is_empty() {
                    "Root"
                } else {
                    current_folder
                })
                .show_ui(ui, |ui| {
                    for folder in
                        std::iter::once("").chain(index.folders.iter().map(String::as_str))
                    {
                        if ui
                            .selectable_label(
                                current_folder == folder,
                                if folder.is_empty() { "Root" } else { folder },
                            )
                            .clicked()
                        {
                            actions.push(UserIndexAction::SetFolder {
                                index_id: index.id,
                                plugin_key: key.clone(),
                                folder: folder.to_owned(),
                            });
                        }
                    }
                });
            if ui.small_button("Remove").clicked() {
                actions.push(UserIndexAction::Remove {
                    index_id: index.id,
                    plugin_key: key.clone(),
                });
            }
        });
    }
    for (name, child) in &node.folders {
        let path = if folder_path.is_empty() {
            name.clone()
        } else {
            format!("{folder_path}/{name}")
        };
        let count = user_index_folder_member_count(child);
        egui::CollapsingHeader::new(format!("{name} ({count})"))
            .id_salt(("user-index-folder", index.id, path.as_str()))
            .default_open(true)
            .show(ui, |ui| {
                draw_user_index_folder(ui, index, &path, child, plugins, query, sort, actions);
            });
    }
    if !folder_path.is_empty() && node.members.is_empty() && node.folders.is_empty() {
        if ui.small_button("Delete empty subfolder").clicked() {
            actions.push(UserIndexAction::DeleteEmptyFolder {
                index_id: index.id,
                folder: folder_path.to_owned(),
            });
        }
    }
}

fn user_index_folder_member_count(node: &UserIndexFolderTree) -> usize {
    node.members.len()
        + node
            .folders
            .values()
            .map(user_index_folder_member_count)
            .sum::<usize>()
}

fn manufacturer_group(plugin: &crate::engine::VstPluginEntry) -> String {
    let manufacturer = plugin.vendor.trim();
    if manufacturer.is_empty() {
        "Unknown manufacturer".to_owned()
    } else {
        manufacturer.to_owned()
    }
}

fn sort_vst_plugins(
    plugins: &mut [crate::engine::VstPluginEntry],
    sort: crate::vst_catalog::VstSort,
) {
    plugins.sort_by(|left, right| compare_vst_plugins(left, right, sort));
}

fn compare_vst_plugins(
    left: &crate::engine::VstPluginEntry,
    right: &crate::engine::VstPluginEntry,
    sort: crate::vst_catalog::VstSort,
) -> std::cmp::Ordering {
    let name_order = || {
        plugin_display_label(left)
            .to_ascii_lowercase()
            .cmp(&plugin_display_label(right).to_ascii_lowercase())
            .then_with(|| left.key.cmp(&right.key))
    };
    match sort {
        crate::vst_catalog::VstSort::Name => name_order(),
        crate::vst_catalog::VstSort::Manufacturer => manufacturer_group(left)
            .to_ascii_lowercase()
            .cmp(&manufacturer_group(right).to_ascii_lowercase())
            .then_with(|| name_order()),
        crate::vst_catalog::VstSort::Type => right
            .instrument
            .cmp(&left.instrument)
            .then_with(|| left.midi_source.cmp(&right.midi_source))
            .then_with(|| name_order()),
        crate::vst_catalog::VstSort::Category => left
            .categories
            .to_ascii_lowercase()
            .cmp(&right.categories.to_ascii_lowercase())
            .then_with(|| name_order()),
        crate::vst_catalog::VstSort::MidiFirst => right
            .midi_source
            .cmp(&left.midi_source)
            .then_with(|| name_order()),
        crate::vst_catalog::VstSort::Manual => {
            left.order.cmp(&right.order).then_with(|| name_order())
        }
    }
}

fn plugin_display_label(plugin: &crate::engine::VstPluginEntry) -> &str {
    if plugin.display_label.trim().is_empty() {
        &plugin.name
    } else {
        plugin.display_label.trim()
    }
}

fn save_plugin_directory(
    sort: crate::vst_catalog::VstSort,
    plugins: &[crate::engine::VstPluginEntry],
) -> Result<(), String> {
    let preferences = plugins
        .iter()
        .map(|plugin| crate::vst_catalog::SavedPluginPreference {
            key: plugin.key.clone(),
            preference: crate::vst_catalog::PluginPreference {
                label: plugin.display_label.clone(),
                midi_source: plugin.midi_source,
                order: plugin.order,
            },
        })
        .collect::<Vec<_>>();
    crate::vst_catalog::VstCatalog::save_directory(sort, &preferences)
}

fn start_folder_picker(file_ui: &mut ScoreFileUi) {
    let directory = preferred_vst3_folder();
    let directories = directory
        .as_deref()
        .map(list_child_directories)
        .unwrap_or_default();
    file_ui.folder_picker = Some(FolderPicker {
        purpose: FolderPickerPurpose::Vst3,
        directory,
        directories,
        selected: None,
        orc_files: Vec::new(),
        selected_orc: None,
        error: None,
    });
}

fn start_orc_picker(folder_picker: &mut Option<FolderPicker>, node_id: u64, params: &RustelParams) {
    let trusted_root = std::path::PathBuf::from(params.csound_orchestra_root.lock().as_str());
    let portable_scores = crate::score_files::prepare_scores_directory().ok();
    let directory = orc_picker_start_directory(&trusted_root, portable_scores);
    let directories = directory
        .as_deref()
        .map(list_child_directories)
        .unwrap_or_default();
    let orc_files = directory.as_deref().map(list_orc_files).unwrap_or_default();
    *folder_picker = Some(FolderPicker {
        purpose: FolderPickerPurpose::CsoundOrc {
            target_node_id: node_id,
        },
        directory,
        directories,
        selected: None,
        orc_files,
        selected_orc: None,
        error: None,
    });
}

fn orc_picker_start_directory(
    trusted_root: &std::path::Path,
    portable_scores: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
    portable_scores
        .filter(|directory| directory.is_dir())
        .or_else(|| trusted_root.is_dir().then(|| trusted_root.to_path_buf()))
}

fn should_use_portable_orchestra_root(saved_root: &str, portable_scores: &std::path::Path) -> bool {
    let saved_root = saved_root.trim();
    if saved_root.is_empty() {
        return true;
    }
    let saved_path = std::path::Path::new(saved_root);
    if !saved_path.is_dir() || is_filesystem_root(saved_path) {
        return true;
    }
    let is_scores_folder = saved_path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("Scores"));
    is_scores_folder && saved_path.canonicalize().ok() != portable_scores.canonicalize().ok()
}

fn is_filesystem_root(path: &std::path::Path) -> bool {
    use std::path::Component;

    let mut has_root = false;
    for component in path.components() {
        match component {
            Component::Prefix(_) => {}
            Component::RootDir => has_root = true,
            _ => return false,
        }
    }
    has_root
}

fn portable_orc_reference(path: &str, scores_root: &std::path::Path) -> Option<String> {
    let path = std::path::Path::new(path);
    if let Some(relative) = normalized_relative_orc_path(path) {
        return Some(relative);
    }

    let canonical_root = scores_root
        .canonicalize()
        .unwrap_or_else(|_| scores_root.into());
    let canonical_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if let Ok(relative) = canonical_path.strip_prefix(&canonical_root) {
        return normalized_relative_orc_path(relative);
    }

    let relative = relative_after_scores_folder(path)?;
    canonical_root
        .join(&relative)
        .is_file()
        .then(|| normalized_relative_orc_path(&relative))
        .flatten()
}

fn normalized_relative_orc_path(path: &std::path::Path) -> Option<String> {
    use std::path::Component;

    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

fn relative_after_scores_folder(path: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::path::Component;

    let components = path.components().collect::<Vec<_>>();
    let scores_index = components.iter().rposition(|component| {
        matches!(
            component,
            Component::Normal(name) if name.to_string_lossy().eq_ignore_ascii_case("Scores")
        )
    })?;
    let mut relative = std::path::PathBuf::new();
    for component in components.iter().skip(scores_index + 1) {
        match component {
            Component::Normal(part) => relative.push(part),
            _ => return None,
        }
    }
    (!relative.as_os_str().is_empty()).then_some(relative)
}

fn rebase_portable_orc_references(graph: &mut PatchGraph, scores_root: &std::path::Path) -> bool {
    let mut changed = false;
    for node in &mut graph.nodes {
        if let PatchNodeKind::Instrument {
            instrument: InstrumentKind::Csound,
            orc_file: Some(path),
            ..
        } = &mut node.kind
            && let Some(relative) = portable_orc_reference(path, scores_root)
            && *path != relative
        {
            *path = relative;
            changed = true;
        }
    }
    changed
}

fn graph_has_relative_orc(graph: &PatchGraph) -> bool {
    graph.nodes.iter().any(|node| {
        matches!(
            &node.kind,
            PatchNodeKind::Instrument {
                instrument: InstrumentKind::Csound,
                orc_file: Some(path),
                ..
            } if !std::path::Path::new(path).is_absolute()
        )
    })
}

fn resolved_orc_path(path: &str, trusted_root: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::path::Path::new(trusted_root).join(path)
    }
}

fn set_trusted_orchestra_root_value(folder: &std::path::Path, params: &RustelParams) -> bool {
    let folder = folder
        .canonicalize()
        .unwrap_or_else(|_| folder.to_path_buf());
    let folder = folder.to_string_lossy().into_owned();
    let mut current = params.csound_orchestra_root.lock();
    if *current == folder {
        return false;
    }
    *current = folder;
    true
}

#[cfg(test)]
mod vst_code_generation_tests {
    use super::{
        PATCH_NODE_COLLISION_HEIGHT, PATCH_NODE_COLUMN_STEP, PATCH_NODE_WIDTH, PluginPickerFilter,
        VstCallKind, egui, find_vst_call_at_char, insert_code_at_char_range, insert_vst_parameter,
        list_orc_files, manufacturer_group, next_open_patch_position, orc_picker_start_directory,
        plugin_category_group, plugin_example, plugin_example_for_language, plugin_matches_search,
        plugin_midi_example, plugin_midi_example_for_language, plugin_midi_target_example,
        plugin_midi_target_example_for_language, plugin_picker_label, plugin_picker_matches,
        point_to_segment_distance, portable_orc_reference, rebase_portable_orc_references,
        replace_char_range, resolved_orc_path, should_use_portable_orchestra_root,
        sort_vst_plugins, text_at_char_range, trusted_orchestra_folder,
    };
    use crate::{
        engine::{VstParameterChoice, VstPluginEntry},
        patch::PatchGraph,
        vst_catalog::VstSort,
    };
    use std::fs;

    #[test]
    fn cable_hit_test_measures_distance_to_the_wire_segment() {
        let start = egui::pos2(0.0, 0.0);
        let end = egui::pos2(100.0, 0.0);
        assert_eq!(
            point_to_segment_distance(egui::pos2(50.0, 0.0), start, end),
            0.0
        );
        assert_eq!(
            point_to_segment_distance(egui::pos2(50.0, 6.0), start, end),
            6.0
        );
        assert_eq!(
            point_to_segment_distance(egui::pos2(110.0, 0.0), start, end),
            10.0
        );
    }

    #[test]
    fn examples_choose_the_call_from_the_scanned_plugin_type() {
        assert_eq!(
            plugin_example("Soft Keys", true),
            "note(\"c3 e3 g3\").vsti(\"Soft Keys\")"
        );
        assert_eq!(
            plugin_example("Room Verb", false),
            "note(\"c3 e3 g3\").vst(\"Room Verb\")"
        );
    }

    #[test]
    fn plugin_insertions_follow_strudel_and_mondo_modes_but_not_mini_mode() {
        use crate::score_files::ScoreLanguage;

        assert_eq!(
            plugin_example_for_language("Soft Keys", true, ScoreLanguage::Mondo),
            Some("note [c3 e3 g3] # vsti \"Soft Keys\"".into())
        );
        assert_eq!(
            plugin_example_for_language("Room Verb", false, ScoreLanguage::Mondo),
            Some("note [c3 e3 g3] # vst \"Room Verb\"".into())
        );
        assert_eq!(
            plugin_example_for_language("Soft Keys", true, ScoreLanguage::Mini),
            None
        );
        assert_eq!(
            plugin_midi_example_for_language("Arp", false, None, ScoreLanguage::Mondo),
            Some("// MIDI target: rustel \"sine\"\nnote [c4] # vst \"Arp\"".into())
        );
        assert_eq!(
            plugin_midi_example_for_language("Arp", false, None, ScoreLanguage::Mini),
            Some("// MIDI target: rustel \"sine\"\nnote(\"c4\").vst(\"Arp\")".into())
        );
        assert_eq!(
            plugin_midi_target_example_for_language(
                "Arp",
                true,
                "vsti \"Soft Keys\"",
                ScoreLanguage::Mondo
            ),
            Some("// MIDI target: vsti \"Soft Keys\"\nnote [c4] # vsti \"Arp\"".into())
        );
    }

    #[test]
    fn midi_examples_set_a_destination_and_escape_plugin_names() {
        assert_eq!(
            plugin_midi_example("Arp \"Plus\"", false, Some("Soft Keys")),
            "// MIDI target: vsti \"Soft Keys\"\nnote(\"c4\").vst(\"Arp \\\"Plus\\\"\")"
        );
        assert_eq!(
            plugin_midi_example("Arp", false, None),
            "// MIDI target: rustel \"sine\"\nnote(\"c4\").vst(\"Arp\")"
        );
    }

    #[test]
    fn midi_target_choices_generate_sample_wavetable_and_graph_directives() {
        assert_eq!(
            plugin_midi_target_example("Arp", true, "sample \"bd\""),
            "// MIDI target: sample \"bd\"\nnote(\"c4\").vsti(\"Arp\")"
        );
        assert_eq!(
            plugin_midi_target_example("Arp", true, "wavetable \"wt_x\""),
            "// MIDI target: wavetable \"wt_x\"\nnote(\"c4\").vsti(\"Arp\")"
        );
        assert_eq!(
            plugin_midi_target_example("Arp", true, "graph sine(sFreq).mul(0.2).out()"),
            "// MIDI target: graph sine(sFreq).mul(0.2).out()\nnote(\"c4\").vsti(\"Arp\")"
        );
    }

    #[test]
    fn insertion_replaces_the_selected_characters_and_handles_unicode() {
        let (result, cursor) = insert_code_at_char_range("α\nβ", 2..3, "PLUGIN");
        assert_eq!(result, "α\nPLUGIN");
        assert_eq!(cursor, 8);
    }

    #[test]
    fn clipboard_selection_replacement_preserves_unicode() {
        let source = "α beta";
        assert_eq!(text_at_char_range(source, 2..6), "beta");
        assert_eq!(
            replace_char_range(source, 2..6, "sound"),
            ("α sound".into(), 7)
        );
    }

    #[test]
    fn right_click_target_finds_effect_and_instrument_names() {
        let source = r#"note("c3").vsti("Keys").vst("Room Verb")"#;
        let cursor = source
            .chars()
            .position(|character| character == 'V')
            .unwrap();
        let target = find_vst_call_at_char(source, cursor).expect("effect name");
        assert_eq!(target.name, "Room Verb");
        assert_eq!(target.kind, VstCallKind::Effect);

        let instrument = r#"note("c3").vsti("Keys")"#;
        let cursor = instrument
            .chars()
            .position(|character| character == 'K')
            .unwrap();
        let target = find_vst_call_at_char(instrument, cursor).expect("instrument name");
        assert_eq!(target.name, "Keys");
        assert_eq!(target.kind, VstCallKind::Instrument);
    }

    #[test]
    fn parameter_picker_target_accepts_clicks_across_the_full_plugin_call() {
        let source = r#"note(\"c3\").vsti(\"Keys\", { \"cutoff\": 0.5 }).vst(\"Room Verb\")"#;
        let method_cursor = source.find(".vsti").unwrap() + 2;
        let method_target = find_vst_call_at_char(source, source[..method_cursor].chars().count())
            .expect("click on instrument method");
        assert_eq!(method_target.name, "Keys");
        let parameter_cursor = source.find("cutoff").unwrap();
        let parameter_target =
            find_vst_call_at_char(source, source[..parameter_cursor].chars().count())
                .expect("click on instrument parameter object");
        assert_eq!(parameter_target.name, "Keys");
        let effect_cursor = source.find(".vst(").unwrap() + 2;
        let effect_target = find_vst_call_at_char(source, source[..effect_cursor].chars().count())
            .expect("click on effect method");
        assert_eq!(effect_target.name, "Room Verb");
        assert_eq!(effect_target.kind, VstCallKind::Effect);
    }

    #[test]
    fn parameter_choice_adds_a_normalized_value_to_effect_call() {
        let source = r#"note("c3").vst("Room Verb")"#;
        let cursor = source
            .chars()
            .position(|character| character == 'R')
            .unwrap();
        let target = find_vst_call_at_char(source, cursor).expect("effect name");
        let parameter = VstParameterChoice {
            key: "mix".into(),
            name: "Mix".into(),
            group: String::new(),
            default_value: 0.375,
            default_shown: "0.375".into(),
        };
        let (updated, _) =
            insert_vst_parameter(source, &target, &parameter).expect("updated effect");
        assert_eq!(updated, r#"note("c3").vst("Room Verb", { "mix": 0.375 })"#);
    }

    #[test]
    fn parameter_choice_appends_to_an_existing_effect_parameter_object() {
        let source = r#"note("c3").vst("Room Verb", { decay: 0.7 })"#;
        let cursor = source
            .chars()
            .position(|character| character == 'R')
            .unwrap();
        let target = find_vst_call_at_char(source, cursor).expect("effect name");
        let parameter = VstParameterChoice {
            key: "mix".into(),
            name: "Mix".into(),
            group: String::new(),
            default_value: 0.5,
            default_shown: "0.5".into(),
        };
        let (updated, _) =
            insert_vst_parameter(source, &target, &parameter).expect("updated effect");
        assert_eq!(
            updated,
            r#"note("c3").vst("Room Verb", { decay: 0.7, "mix": 0.5 })"#
        );
    }

    #[test]
    fn parameter_choice_adds_a_normalized_value_to_instrument_call() {
        let source = r#"note("c3").vsti("Keys")"#;
        let cursor = source
            .chars()
            .position(|character| character == 'K')
            .unwrap();
        let target = find_vst_call_at_char(source, cursor).expect("instrument name");
        let parameter = VstParameterChoice {
            key: "cutoff".into(),
            name: "Cutoff".into(),
            group: "Filter".into(),
            default_value: 0.625,
            default_shown: "0.625".into(),
        };
        let (updated, _) =
            insert_vst_parameter(source, &target, &parameter).expect("updated instrument");
        assert_eq!(updated, r#"note("c3").vsti("Keys", { "cutoff": 0.625 })"#);
    }

    #[test]
    fn parameter_choice_appends_to_an_existing_instrument_options_object() {
        let source = r#"note("c3").vsti("Keys", { preset: "Warm" })"#;
        let cursor = source
            .chars()
            .position(|character| character == 'K')
            .unwrap();
        let target = find_vst_call_at_char(source, cursor).expect("instrument name");
        let parameter = VstParameterChoice {
            key: "gain".into(),
            name: "Gain".into(),
            group: String::new(),
            default_value: 0.75,
            default_shown: "0.75".into(),
        };
        let (updated, _) =
            insert_vst_parameter(source, &target, &parameter).expect("updated instrument");
        assert_eq!(
            updated,
            r#"note("c3").vsti("Keys", { preset: "Warm", "gain": 0.75 })"#
        );
    }

    #[test]
    fn directory_sorting_uses_custom_labels_and_optional_midi_tags() {
        let plugin = |key: &str, name: &str, label: &str, midi_source, order| VstPluginEntry {
            key: key.into(),
            name: name.into(),
            bundle: std::path::PathBuf::new(),
            vendor: String::new(),
            categories: "Fx|Tools".into(),
            instrument: false,
            display_label: label.into(),
            midi_source,
            order,
            scan_ready: false,
            scan_succeeded: false,
            scan_error: None,
        };
        let mut plugins = vec![
            plugin("b", "Zebra", "Alpha", true, 20),
            plugin("a", "Alpha", "", false, 10),
        ];

        sort_vst_plugins(&mut plugins, VstSort::Name);
        assert_eq!(plugins[0].display_label, "");
        assert_eq!(plugins[0].name, "Alpha");

        sort_vst_plugins(&mut plugins, VstSort::MidiFirst);
        assert_eq!(plugins[0].key, "b");

        sort_vst_plugins(&mut plugins, VstSort::Manual);
        assert_eq!(plugins[0].key, "a");
    }

    #[test]
    fn manufacturer_sort_groups_and_orders_plugins_by_vendor() {
        let plugin = |key: &str, name: &str, vendor: &str| VstPluginEntry {
            key: key.into(),
            name: name.into(),
            bundle: std::path::PathBuf::new(),
            vendor: vendor.into(),
            categories: "Instrument|Synth".into(),
            instrument: true,
            display_label: String::new(),
            midi_source: false,
            order: 0,
            scan_ready: true,
            scan_succeeded: true,
            scan_error: None,
        };
        let mut plugins = vec![
            plugin("z", "Alpha", "Zeta Audio"),
            plugin("b", "Beta", "Acme"),
            plugin("a", "Alpha", "Acme"),
            plugin("x", "No Vendor", ""),
        ];
        sort_vst_plugins(&mut plugins, VstSort::Manufacturer);
        assert_eq!(
            plugins
                .iter()
                .map(|plugin| plugin.key.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", "x", "z"]
        );
        assert_eq!(manufacturer_group(&plugins[2]), "Unknown manufacturer");
    }

    #[test]
    fn directory_search_finds_labels_vendors_and_vst3_subcategories() {
        let synth = VstPluginEntry {
            key: "synth".into(),
            name: "Super Synth".into(),
            bundle: std::path::PathBuf::new(),
            vendor: "Audio Co".into(),
            categories: "Instrument|Synth".into(),
            instrument: true,
            display_label: "My Keys".into(),
            midi_source: true,
            order: 0,
            scan_ready: false,
            scan_succeeded: false,
            scan_error: None,
        };
        assert!(plugin_matches_search(&synth, "my keys"));
        assert!(plugin_matches_search(&synth, "audio co"));
        assert!(plugin_matches_search(&synth, "midi"));
        assert_eq!(
            plugin_category_group(&synth),
            ("Instruments".into(), "Synth".into())
        );
    }

    #[test]
    fn patch_plugin_pickers_include_scanned_effect_candidates() {
        let instrument = VstPluginEntry {
            key: "keys".into(),
            name: "Keys".into(),
            bundle: std::path::PathBuf::new(),
            vendor: String::new(),
            categories: "Instrument|Synth".into(),
            instrument: true,
            display_label: String::new(),
            midi_source: false,
            order: 0,
            scan_ready: false,
            scan_succeeded: false,
            scan_error: None,
        };
        let midi_effect = VstPluginEntry {
            key: "arp".into(),
            name: "Arpeggiator".into(),
            bundle: std::path::PathBuf::new(),
            vendor: String::new(),
            categories: "Fx|MIDI".into(),
            instrument: false,
            display_label: String::new(),
            midi_source: true,
            order: 1,
            scan_ready: false,
            scan_succeeded: true,
            scan_error: None,
        };
        let audio_effect = VstPluginEntry {
            key: "verb".into(),
            name: "Reverb".into(),
            bundle: std::path::PathBuf::new(),
            vendor: String::new(),
            categories: "Fx|Reverb".into(),
            instrument: false,
            display_label: String::new(),
            midi_source: false,
            order: 2,
            scan_ready: false,
            scan_succeeded: false,
            scan_error: None,
        };

        assert!(plugin_picker_matches(
            &instrument,
            PluginPickerFilter::Instrument
        ));
        assert!(!plugin_picker_matches(
            &midi_effect,
            PluginPickerFilter::Instrument
        ));
        assert!(plugin_picker_matches(
            &midi_effect,
            PluginPickerFilter::MidiSource
        ));
        let mut unscanned_midi = midi_effect.clone();
        unscanned_midi.scan_succeeded = false;
        assert!(!plugin_picker_matches(
            &unscanned_midi,
            PluginPickerFilter::MidiSource
        ));
        let mut failed_midi = midi_effect.clone();
        failed_midi.scan_succeeded = false;
        failed_midi.scan_error = Some("scan failed".into());
        assert!(!plugin_picker_matches(
            &failed_midi,
            PluginPickerFilter::MidiSource
        ));
        assert!(!plugin_picker_matches(
            &audio_effect,
            PluginPickerFilter::MidiSource
        ));
        assert!(plugin_picker_matches(
            &audio_effect,
            PluginPickerFilter::Effect
        ));
        assert!(plugin_picker_matches(
            &instrument,
            PluginPickerFilter::Effect
        ));
        assert_eq!(
            plugin_picker_label(&instrument, PluginPickerFilter::Effect),
            "Instrument · Keys"
        );
    }

    #[test]
    fn new_patch_nodes_use_an_open_canvas_position_after_removals() {
        let mut graph = PatchGraph::default();
        let middle_node = graph.nodes[1].id;
        assert!(graph.remove_node(middle_node));

        assert_eq!(PATCH_NODE_WIDTH, 112.0);
        assert!(1.0 - PATCH_NODE_WIDTH / 158.0 > 0.29);
        assert_eq!(PATCH_NODE_COLUMN_STEP, 132.0);
        let candidate = next_open_patch_position(&graph);
        assert_eq!(candidate, [146.0, 24.0]);
        assert!(graph.nodes.iter().all(|node| {
            candidate[0] >= node.position[0] + PATCH_NODE_WIDTH + 12.0
                || candidate[0] + PATCH_NODE_WIDTH + 12.0 <= node.position[0]
                || candidate[1] >= node.position[1] + PATCH_NODE_COLLISION_HEIGHT
                || candidate[1] + PATCH_NODE_COLLISION_HEIGHT <= node.position[1]
        }));
    }

    #[test]
    fn long_plugin_names_keep_their_full_text_available_on_hover() {
        let long_name = "A Very Long VST3 Instrument Name That Exceeds The Block Width";
        let plugin = VstPluginEntry {
            key: "plugin".into(),
            name: long_name.into(),
            bundle: std::path::PathBuf::new(),
            vendor: String::new(),
            categories: "Instrument|Synth".into(),
            instrument: true,
            display_label: String::new(),
            midi_source: false,
            order: 0,
            scan_ready: false,
            scan_succeeded: false,
            scan_error: None,
        };
        let label = plugin_picker_label(&plugin, PluginPickerFilter::Instrument);
        assert!(label.contains(long_name));
        assert_eq!(PATCH_NODE_WIDTH - 34.0, 78.0);
    }

    #[test]
    fn orc_picker_lists_only_orchestra_files() {
        let directory =
            std::env::temp_dir().join(format!("rustel-orc-picker-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("create ORC picker folder");
        let first = directory.join("voice.orc");
        let second = directory.join("zeta.ORC");
        fs::write(&first, "instr voice\nendin").expect("write ORC file");
        fs::write(&second, "instr zeta\nendin").expect("write ORC file");
        fs::write(directory.join("score.strudel"), "note(\"c3\")").expect("write score");

        assert_eq!(list_orc_files(&directory), vec![first, second]);

        fs::remove_dir_all(directory).expect("remove ORC picker folder");
    }

    #[test]
    fn trusted_orchestra_folder_follows_loaded_or_saved_orc_file() {
        assert_eq!(
            trusted_orchestra_folder(std::path::Path::new("Scores/fm.orc")),
            Some(std::path::Path::new("Scores"))
        );
        assert_eq!(
            trusted_orchestra_folder(std::path::Path::new("Scores/fm.ORC")),
            Some(std::path::Path::new("Scores"))
        );
        assert_eq!(
            trusted_orchestra_folder(std::path::Path::new("Scores/project.csd")),
            None
        );
    }

    #[test]
    fn orc_picker_prefers_the_portable_scores_folder() {
        let base =
            std::env::temp_dir().join(format!("rustel-orc-picker-start-{}", std::process::id()));
        let portable_scores = base.join("Portable").join("Scores");
        let stale_root = base.join("C-drive-root");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&portable_scores).expect("create portable Scores folder");
        fs::create_dir_all(&stale_root).expect("create stale trusted folder");

        assert_eq!(
            orc_picker_start_directory(&stale_root, Some(portable_scores.clone())),
            Some(portable_scores)
        );

        fs::remove_dir_all(base).expect("remove temporary ORC picker folders");
    }

    #[test]
    fn stale_scores_and_drive_roots_are_replaced_with_portable_scores() {
        let base =
            std::env::temp_dir().join(format!("rustel-orc-root-migration-{}", std::process::id()));
        let portable_scores = base.join("Current").join("Scores");
        let old_scores = base.join("Old").join("Scores");
        let custom_folder = base.join("ExternalOrchestra");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&portable_scores).expect("create current Scores folder");
        fs::create_dir_all(&old_scores).expect("create old Scores folder");
        fs::create_dir_all(&custom_folder).expect("create custom orchestra folder");

        assert!(should_use_portable_orchestra_root("", &portable_scores));
        assert!(should_use_portable_orchestra_root("/", &portable_scores));
        assert!(should_use_portable_orchestra_root(
            &old_scores.to_string_lossy(),
            &portable_scores
        ));
        assert!(!should_use_portable_orchestra_root(
            &portable_scores.to_string_lossy(),
            &portable_scores
        ));
        assert!(!should_use_portable_orchestra_root(
            &custom_folder.to_string_lossy(),
            &portable_scores
        ));

        fs::remove_dir_all(base).expect("remove temporary orchestra folders");
    }

    #[test]
    fn saved_portable_orc_path_rebases_after_the_bundle_moves() {
        let base = std::env::temp_dir().join(format!(
            "rustel-portable-orc-relocation-{}",
            std::process::id()
        ));
        let old_file = base
            .join("OldLocation")
            .join("RustelPortable")
            .join("Scores")
            .join("voices")
            .join("fm.orc");
        let new_scores = base
            .join("NewLocation")
            .join("RustelPortable")
            .join("Scores");
        fs::create_dir_all(old_file.parent().expect("old ORC parent"))
            .expect("create old package path");
        fs::create_dir_all(new_scores.join("voices")).expect("create moved package path");
        fs::write(
            new_scores.join("voices").join("fm.orc"),
            "instr voice\nendin",
        )
        .expect("write portable orchestra");

        assert_eq!(
            portable_orc_reference(&old_file.to_string_lossy(), &new_scores),
            Some("voices/fm.orc".into())
        );

        let mut graph = PatchGraph::default();
        let instrument = graph
            .nodes
            .iter_mut()
            .find(|node| matches!(node.kind, crate::patch::PatchNodeKind::Instrument { .. }))
            .expect("default instrument");
        instrument.kind = crate::patch::PatchNodeKind::Instrument {
            instrument: crate::patch::InstrumentKind::Csound,
            value: "voice".into(),
            orc_file: Some(old_file.to_string_lossy().into_owned()),
        };
        assert!(rebase_portable_orc_references(&mut graph, &new_scores));
        let rebased = graph
            .nodes
            .iter()
            .find_map(|node| match &node.kind {
                crate::patch::PatchNodeKind::Instrument { orc_file, .. } => orc_file.as_deref(),
                _ => None,
            })
            .expect("rebased ORC path");
        assert_eq!(rebased, "voices/fm.orc");
        assert_eq!(
            resolved_orc_path(rebased, &new_scores.to_string_lossy()),
            new_scores.join("voices").join("fm.orc")
        );

        fs::remove_dir_all(base).expect("remove temporary portable packages");
    }
}

fn preferred_vst3_folder() -> Option<std::path::PathBuf> {
    standard_vst3_folders()
        .into_iter()
        .find(|path| path.is_dir())
        .or_else(|| std::env::current_dir().ok())
}

fn standard_vst3_folders() -> Vec<std::path::PathBuf> {
    [
        std::env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .map(|path| path.join("Programs/Common/VST3")),
        std::env::var_os("CommonProgramFiles")
            .map(std::path::PathBuf::from)
            .map(|path| path.join("VST3")),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn list_child_directories(directory: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut directories = entries
        .flatten()
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .filter(|kind| kind.is_dir())
                .map(|_| entry.path())
        })
        .collect::<Vec<_>>();
    directories.sort_by_key(|path| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
    });
    directories
}

fn list_orc_files(directory: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files = entries
        .flatten()
        .filter_map(|entry| {
            let file_type = entry.file_type().ok()?;
            let path = entry.path();
            (file_type.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("orc")))
            .then_some(path)
        })
        .collect::<Vec<_>>();
    files.sort_by_key(|path| {
        path.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
    });
    files
}

#[cfg(windows)]
fn path_is_within(root: &std::path::Path, path: &std::path::Path) -> bool {
    let root = root
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_lowercase())
        .collect::<Vec<_>>();
    let path = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_lowercase())
        .collect::<Vec<_>>();
    path.starts_with(&root)
}

#[cfg(not(windows))]
fn path_is_within(root: &std::path::Path, path: &std::path::Path) -> bool {
    path.starts_with(root)
}

fn folder_picker_roots() -> Vec<std::path::PathBuf> {
    #[cfg(windows)]
    {
        ('C'..='Z')
            .map(|letter| std::path::PathBuf::from(format!("{letter}:\\")))
            .filter(|path| path.is_dir())
            .collect()
    }
    #[cfg(not(windows))]
    {
        vec![std::path::PathBuf::from("/")]
    }
}

fn add_vst3_folder(
    selected: std::path::PathBuf,
    file_ui: &mut ScoreFileUi,
    params: &RustelParams,
    setter: &ParamSetter,
) {
    let mut folders =
        std::env::split_paths(std::ffi::OsStr::new(params.vst3_folders.lock().as_str()))
            .filter(|folder| !folder.as_os_str().is_empty())
            .collect::<Vec<_>>();
    if !folders.iter().any(|folder| folder == &selected) {
        folders.push(selected.clone());
    }
    match std::env::join_paths(folders) {
        Ok(joined) => {
            let joined = joined.to_string_lossy().into_owned();
            *params.vst3_folders.lock() = joined.clone();
            mark_dirty(setter, params);
            file_ui.message = match crate::portable_vst::save_user_folders(&joined) {
                Ok(()) => format!("Added and saved plugin folder: {}", selected.display()),
                Err(error) => format!("Added folder for this instance, but {error}"),
            };
            file_ui.folder_picker = None;
        }
        Err(error) => {
            if let Some(picker) = file_ui.folder_picker.as_mut() {
                picker.error = Some(format!("Could not add that folder: {error}"));
            }
        }
    }
}

fn attach_orc_file(
    selected: std::path::PathBuf,
    node_id: u64,
    file_ui: &mut ScoreFileUi,
    params: &RustelParams,
    setter: &ParamSetter,
) -> Result<(), String> {
    let selected = std::fs::canonicalize(&selected)
        .map_err(|error| format!("Could not open the selected ORC file: {error}"))?;
    if !selected
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("orc"))
    {
        return Err("Choose a .orc orchestra file.".into());
    }
    let metadata = std::fs::metadata(&selected)
        .map_err(|error| format!("Could not inspect the selected ORC file: {error}"))?;
    if metadata.len() > 1024 * 1024 {
        return Err("ORC files must be 1 MiB or smaller.".into());
    }
    std::fs::read_to_string(&selected)
        .map_err(|error| format!("The ORC file must be readable UTF-8 text: {error}"))?;
    let parent = selected
        .parent()
        .ok_or_else(|| "The selected ORC file has no parent folder.".to_owned())?;
    let portable_scores = crate::score_files::prepare_scores_directory()
        .ok()
        .and_then(|directory| directory.canonicalize().ok());
    let portable_reference = portable_scores
        .as_deref()
        .and_then(|root| portable_orc_reference(&selected.to_string_lossy(), root));
    let trusted_root = if portable_reference.is_some() {
        portable_scores
            .clone()
            .expect("portable reference has a portable Scores directory")
    } else {
        parent.to_path_buf()
    };
    let stored_path = portable_reference.unwrap_or_else(|| selected.to_string_lossy().into_owned());
    let mut graph = file_ui.patch_graph.clone();
    let current_root = std::path::PathBuf::from(params.csound_orchestra_root.lock().as_str())
        .canonicalize()
        .ok();
    let existing_orcs = graph
        .nodes
        .iter()
        .filter(|node| node.id != node_id)
        .filter_map(|node| match &node.kind {
            PatchNodeKind::Instrument {
                instrument: InstrumentKind::Csound,
                orc_file: Some(path),
                ..
            } => {
                let path = std::path::PathBuf::from(path);
                let portable_path = portable_scores
                    .as_deref()
                    .and_then(|root| portable_orc_reference(&path.to_string_lossy(), root))
                    .zip(portable_scores.as_deref())
                    .map(|(relative, root)| root.join(relative));
                Some(if let Some(portable_path) = portable_path {
                    portable_path
                } else if path.is_absolute() {
                    path
                } else if let Some(root) = current_root.as_deref() {
                    root.join(path)
                } else {
                    path
                })
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let update_root = current_root.as_deref() != Some(trusted_root.as_path());
    if update_root
        && existing_orcs
            .iter()
            .any(|path| !path_is_within(&trusted_root, path))
    {
        return Err(
            "Keep selected ORC files in one trusted folder. Clear other ORC selections before choosing a different folder."
                .into(),
        );
    }
    let node = graph
        .nodes
        .iter_mut()
        .find(|node| node.id == node_id)
        .ok_or_else(|| "The Csound block no longer exists.".to_owned())?;
    match &mut node.kind {
        PatchNodeKind::Instrument {
            instrument: InstrumentKind::Csound,
            orc_file,
            ..
        } => *orc_file = Some(stored_path),
        _ => return Err("The selected block is no longer a Csound instrument.".into()),
    }
    let target_status =
        match graph.auto_select_unique_csound_orc_instruments(&trusted_root.to_string_lossy()) {
            Ok(selected) if !selected.is_empty() => {
                format!(" Target updated to {}.", selected.join(", "))
            }
            Ok(_) => " Generate Code adds its loadOrc call.".into(),
            Err(error) => format!(" {error}"),
        };
    let saved = graph.to_json()?;
    if update_root {
        *params.csound_orchestra_root.lock() = trusted_root.to_string_lossy().into_owned();
    }
    *params.patch_graph.lock() = saved;
    file_ui.patch_graph = graph;
    mark_dirty(setter, params);
    file_ui.patch_message = format!(
        "Attached {} to the Csound block.{target_status}",
        selected.file_name().unwrap_or_default().to_string_lossy()
    );
    Ok(())
}

fn draw_folder_picker(
    ctx: &egui::Context,
    file_ui: &mut ScoreFileUi,
    params: &RustelParams,
    setter: &ParamSetter,
) {
    let Some(picker) = file_ui.folder_picker.as_mut() else {
        return;
    };
    let purpose = picker.purpose;
    let is_orc_picker = matches!(purpose, FolderPickerPurpose::CsoundOrc { .. });
    let mut open = true;
    let mut selected_folder = None;
    let mut selected_orc = None;
    let mut close = false;
    let title = if is_orc_picker {
        "Load a Csound ORC file"
    } else {
        "Choose a VST3 plugin folder"
    };
    let window_id = if is_orc_picker {
        "rustel-csound-orc-picker"
    } else {
        "rustel-vst3-folder-picker"
    };
    egui::Window::new(title)
        .id(egui::Id::new(window_id))
        .collapsible(false)
        .resizable(true)
        .open(&mut open)
        .show(ctx, |ui| {
            if is_orc_picker {
                ui.label("Choose a local .orc file for this Csound instrument block.");
                ui.small("Starts in the portable Scores folder. Portable ORCs are saved as relative paths.");
            } else {
                ui.label("Choose a folder that contains .vst3 plugins.");
            }
            ui.horizontal(|ui| {
                if ui.button("Computer / drives").clicked() {
                    picker.directory = None;
                    picker.directories.clear();
                    picker.orc_files.clear();
                    picker.selected = None;
                    picker.selected_orc = None;
                    picker.error = None;
                }
                if let Some(parent) = picker
                    .directory
                    .as_ref()
                    .and_then(|directory| directory.parent())
                    .map(std::path::Path::to_path_buf)
                {
                    if ui.button("Up one folder").clicked() {
                        picker.directory = Some(parent);
                        picker.directories = picker
                            .directory
                            .as_deref()
                            .map(list_child_directories)
                            .unwrap_or_default();
                        picker.orc_files = picker
                            .directory
                            .as_deref()
                            .map(list_orc_files)
                            .unwrap_or_default();
                        picker.selected = None;
                        picker.selected_orc = None;
                        picker.error = None;
                    }
                }
            });
            ui.label(picker.directory.as_deref().map_or_else(
                || "Choose a drive".into(),
                |path| path.display().to_string(),
            ));
            ui.separator();
            egui::ScrollArea::vertical()
                .max_height(260.0)
                .show(ui, |ui| {
                    if picker.directory.is_some() {
                        if picker.directories.is_empty() {
                            ui.label("No subfolders found here.");
                        }
                        for child in picker.directories.clone() {
                            let name = child.file_name().unwrap_or_default().to_string_lossy();
                            ui.horizontal(|ui| {
                                if ui
                                    .selectable_label(
                                        picker.selected.as_ref() == Some(&child),
                                        name.to_string(),
                                    )
                                    .clicked()
                                {
                                    picker.selected = Some(child.clone());
                                }
                                if ui.small_button("Open").clicked() {
                                    picker.directory = Some(child.clone());
                                    picker.directories = list_child_directories(&child);
                                    picker.orc_files = list_orc_files(&child);
                                    picker.selected = None;
                                    picker.selected_orc = None;
                                    picker.error = None;
                                }
                            });
                        }
                        if is_orc_picker {
                            ui.separator();
                            ui.label("ORC files in this folder");
                            if picker.orc_files.is_empty() {
                                ui.small("No .orc files found here.");
                            }
                            for path in picker.orc_files.clone() {
                                let name = path.file_name().unwrap_or_default().to_string_lossy();
                                if ui
                                    .selectable_label(
                                        picker.selected_orc.as_ref() == Some(&path),
                                        name.to_string(),
                                    )
                                    .clicked()
                                {
                                    picker.selected_orc = Some(path);
                                }
                            }
                        }
                    } else {
                        for drive in folder_picker_roots() {
                            let label = drive.display().to_string();
                            if ui.button(label).clicked() {
                                picker.directory = Some(drive.clone());
                                picker.directories = list_child_directories(&drive);
                                picker.orc_files = list_orc_files(&drive);
                                picker.selected = None;
                                picker.selected_orc = None;
                                picker.error = None;
                            }
                        }
                    }
                });
            if let Some(error) = &picker.error {
                ui.colored_label(Color32::LIGHT_RED, error);
            }
            ui.separator();
            ui.horizontal(|ui| {
                if is_orc_picker {
                    if ui
                        .add_enabled(
                            picker.selected_orc.is_some(),
                            egui::Button::new("Load selected ORC"),
                        )
                        .clicked()
                    {
                        selected_orc = picker.selected_orc.clone();
                    }
                } else {
                    if ui
                        .add_enabled(
                            picker.directory.is_some(),
                            egui::Button::new("Use current folder"),
                        )
                        .clicked()
                    {
                        selected_folder = picker.directory.clone();
                    }
                    if ui
                        .add_enabled(
                            picker.selected.is_some(),
                            egui::Button::new("Use selected folder"),
                        )
                        .clicked()
                    {
                        selected_folder = picker.selected.clone();
                    }
                }
                if ui.button("Cancel").clicked() {
                    close = true;
                }
            });
        });
    let target_node_id = match purpose {
        FolderPickerPurpose::Vst3 => None,
        FolderPickerPurpose::CsoundOrc { target_node_id } => Some(target_node_id),
    };
    let _ = picker;
    if !open || close {
        file_ui.folder_picker = None;
    } else if let Some(selected) = selected_folder {
        if selected.is_dir() {
            add_vst3_folder(selected, file_ui, params, setter);
        } else if let Some(picker) = file_ui.folder_picker.as_mut() {
            picker.error = Some("That folder is no longer available.".into());
        }
    } else if let (Some(selected), Some(node_id)) = (selected_orc, target_node_id) {
        match attach_orc_file(selected, node_id, file_ui, params, setter) {
            Ok(()) => file_ui.folder_picker = None,
            Err(error) => {
                if let Some(picker) = file_ui.folder_picker.as_mut() {
                    picker.error = Some(error);
                }
            }
        }
    }
}

fn start_csound_editor(file_ui: &mut ScoreFileUi) {
    let directory = match crate::score_files::prepare_scores_directory() {
        Ok(directory) => directory,
        Err(error) => {
            file_ui.message = error;
            return;
        }
    };
    let files = match crate::score_files::list_csound_files(&directory) {
        Ok(files) => files,
        Err(error) => {
            file_ui.message = error;
            return;
        }
    };
    file_ui.csound_editor = Some(CsoundSourceUi {
        directory,
        files,
        selected: None,
        filename: "orchestra.orc".into(),
        source: String::new(),
        message: String::new(),
        error: None,
        confirm_overwrite: false,
    });
}

fn draw_csound_editor(
    ctx: &egui::Context,
    file_ui: &mut ScoreFileUi,
    params: &RustelParams,
    setter: &ParamSetter,
) {
    let Some(editor) = file_ui.csound_editor.as_mut() else {
        return;
    };
    let files = editor.files.clone();
    let mut open = true;
    let mut action = None;
    egui::Window::new("Csound source files")
        .id(egui::Id::new("rustel-csound-source-editor"))
        .collapsible(false)
        .resizable(true)
        .default_size(egui::vec2(720.0, 520.0))
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(format!("Portable Scores folder: {}", editor.directory.display()));
            ui.small(
                "Loading or saving an .orc here automatically sets Trusted .orc folder to this folder. In a score, call await loadOrc(\"local:voice.orc\").",
            );
            ui.small("Save your edits before closing; this source editor is separate from the saved DAW score.");
            ui.horizontal(|ui| {
                ui.label("Filename");
                if ui.text_edit_singleline(&mut editor.filename).changed() {
                    editor.confirm_overwrite = false;
                }
            });
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        editor.selected.is_some(),
                        egui::Button::new("Load selected"),
                    )
                    .clicked()
                {
                    if let Some(path) = editor.selected.clone() {
                        action = Some(CsoundSourceAction::Load(path));
                    }
                }
                if ui.button(if editor.confirm_overwrite {
                    "Replace source file"
                } else {
                    "Save Csound source"
                }).clicked() {
                    match crate::score_files::csound_file_path(
                        &editor.directory,
                        &editor.filename,
                    ) {
                        Ok(path) if path.exists() && !editor.confirm_overwrite => {
                            editor.confirm_overwrite = true;
                        }
                        Ok(path) => action = Some(CsoundSourceAction::Save(path)),
                        Err(error) => editor.error = Some(error),
                    }
                }
                if ui.button("Close").clicked() {
                    action = Some(CsoundSourceAction::Close);
                }
            });
            if !files.is_empty() {
                ui.label("Csound source files in this folder");
                egui::ScrollArea::vertical()
                    .max_height(92.0)
                    .show(ui, |ui| {
                        for path in &files {
                            let name = path.file_name().unwrap_or_default().to_string_lossy();
                            if ui
                                .selectable_label(editor.selected.as_ref() == Some(path), name)
                                .clicked()
                            {
                                editor.selected = Some(path.clone());
                            }
                        }
                    });
            } else {
                ui.label("No .orc or .csd source files saved here yet.");
            }
            if !editor.message.is_empty() {
                ui.colored_label(Color32::LIGHT_BLUE, &editor.message);
            }
            if let Some(error) = &editor.error {
                ui.colored_label(Color32::LIGHT_RED, error);
            }
            if editor.confirm_overwrite {
                ui.colored_label(Color32::YELLOW, "That file exists. Select Replace source file to overwrite it.");
            }
            ui.separator();
            ui.add(
                TextEdit::multiline(&mut editor.source)
                    .font(FontId::monospace(14.0))
                    .code_editor()
                    .desired_width(f32::INFINITY)
                    .desired_rows(20),
            );
        });

    if !open || matches!(action, Some(CsoundSourceAction::Close)) {
        file_ui.csound_editor = None;
        return;
    }
    match action {
        Some(CsoundSourceAction::Load(path)) => {
            match crate::score_files::read_csound_source(&path) {
                Ok(source) => {
                    set_trusted_orchestra_folder(&path, params, setter);
                    editor.filename = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    editor.source = source;
                    editor.message = format!(
                        "Loaded {} as Csound source text.",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    );
                    editor.error = None;
                    editor.confirm_overwrite = false;
                }
                Err(error) => editor.error = Some(error),
            }
        }
        Some(CsoundSourceAction::Save(path)) => {
            match crate::score_files::write_csound_source(&path, &editor.source) {
                Ok(()) => {
                    set_trusted_orchestra_folder(&path, params, setter);
                    editor.filename = path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    match crate::score_files::list_csound_files(&editor.directory) {
                        Ok(files) => editor.files = files,
                        Err(error) => editor.error = Some(error),
                    }
                    editor.selected = Some(path.clone());
                    editor.message = format!(
                        "Saved {}.",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    );
                    editor.error = None;
                    editor.confirm_overwrite = false;
                }
                Err(error) => {
                    editor.error = Some(format!("Could not save Csound source: {error}"));
                    editor.confirm_overwrite = false;
                }
            }
        }
        Some(CsoundSourceAction::Close) | None => {}
    }
}

fn trusted_orchestra_folder(path: &std::path::Path) -> Option<&std::path::Path> {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("orc"))
        .then(|| path.parent())
        .flatten()
        .filter(|parent| !parent.as_os_str().is_empty())
}

fn set_trusted_orchestra_folder(
    path: &std::path::Path,
    params: &RustelParams,
    setter: &ParamSetter,
) {
    let Some(folder) = trusted_orchestra_folder(path) else {
        return;
    };
    if set_trusted_orchestra_root_value(folder, params) {
        mark_dirty(setter, params);
    }
}

fn start_score_dialog(
    file_ui: &mut ScoreFileUi,
    mode: ScoreDialogMode,
    language: crate::score_files::ScoreLanguage,
) {
    let directory = match crate::score_files::prepare_scores_directory() {
        Ok(directory) => directory,
        Err(error) => {
            file_ui.message = error;
            return;
        }
    };
    let files = match crate::score_files::list_score_files(&directory) {
        Ok(files) => files,
        Err(error) => {
            file_ui.message = error;
            return;
        }
    };
    file_ui.message.clear();
    file_ui.dialog = Some(ScoreDialog {
        mode,
        directory,
        files,
        selected: None,
        language,
        filename: format!("score.{}", language.extension()),
        confirm_overwrite: false,
        error: None,
    });
}

fn draw_score_dialog(
    ctx: &egui::Context,
    file_ui: &mut ScoreFileUi,
    params: &RustelParams,
    setter: &ParamSetter,
) {
    let Some(dialog) = file_ui.dialog.as_mut() else {
        return;
    };

    let title = match dialog.mode {
        ScoreDialogMode::Load => "Load Rustel score",
        ScoreDialogMode::Save => "Save Rustel score",
    };
    let files = dialog.files.clone();
    let mut window_open = true;
    let mut action = None;
    egui::Window::new(title)
        .id(egui::Id::new("rustel-score-file-dialog"))
        .collapsible(false)
        .resizable(false)
        .open(&mut window_open)
        .show(ctx, |ui| {
            ui.label(format!("Scores folder: {}", dialog.directory.display()));
            ui.separator();
            if dialog.mode == ScoreDialogMode::Save {
                ui.label("Filename (.strudel, .mondo, .mini, or .txt)");
                if ui.text_edit_singleline(&mut dialog.filename).changed() {
                    dialog.confirm_overwrite = false;
                }
            }
            if files.is_empty() {
                ui.label("No saved scores yet.");
            } else {
                ui.label("Saved scores");
                egui::ScrollArea::vertical()
                    .max_height(180.0)
                    .show(ui, |ui| {
                        for path in &files {
                            let name = path.file_name().unwrap_or_default().to_string_lossy();
                            if ui
                                .selectable_label(dialog.selected.as_ref() == Some(path), name)
                                .clicked()
                            {
                                dialog.selected = Some(path.clone());
                                if dialog.mode == ScoreDialogMode::Save {
                                    dialog.filename = path
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                        .into_owned();
                                    dialog.confirm_overwrite = false;
                                }
                            }
                        }
                    });
            }
            if let Some(error) = &dialog.error {
                ui.colored_label(Color32::LIGHT_RED, error);
            }
            if dialog.confirm_overwrite {
                ui.colored_label(Color32::YELLOW, "That file already exists. Replace it?");
            }
            ui.separator();
            ui.horizontal(|ui| {
                if dialog.mode == ScoreDialogMode::Load {
                    let selected = dialog.selected.clone();
                    if ui
                        .add_enabled(selected.is_some(), egui::Button::new("Load"))
                        .clicked()
                    {
                        if let Some(path) = selected {
                            action = Some(ScoreDialogAction::Load(path));
                        }
                    }
                } else if ui
                    .button(if dialog.confirm_overwrite {
                        "Replace"
                    } else {
                        "Save"
                    })
                    .clicked()
                {
                    match crate::score_files::score_file_path_for_language(
                        &dialog.directory,
                        &dialog.filename,
                        dialog.language,
                    ) {
                        Ok(path) if path.exists() && !dialog.confirm_overwrite => {
                            dialog.confirm_overwrite = true;
                        }
                        Ok(path) => action = Some(ScoreDialogAction::Save(path)),
                        Err(error) => dialog.error = Some(error),
                    }
                }
                if ui.button("Cancel").clicked() {
                    action = Some(ScoreDialogAction::Cancel);
                }
            });
        });

    if !window_open || matches!(action, Some(ScoreDialogAction::Cancel)) {
        file_ui.dialog = None;
        return;
    }
    match action {
        Some(ScoreDialogAction::Load(path)) => match crate::score_files::read_score_file(&path) {
            Ok(source) => {
                *params.draft.lock() = source;
                if let Some(language) = crate::score_files::ScoreLanguage::from_path(&path) {
                    *params.score_language.lock() = language.id().to_owned();
                }
                mark_dirty(setter, params);
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                file_ui.message = format!("Loaded {name}. Press Evaluate to apply it.");
                file_ui.dialog = None;
            }
            Err(error) => {
                if let Some(dialog) = file_ui.dialog.as_mut() {
                    dialog.error = Some(error);
                }
            }
        },
        Some(ScoreDialogAction::Save(path)) => {
            let draft = params.draft.lock().clone();
            match crate::score_files::write_score_file(&path, &draft) {
                Ok(()) => {
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    file_ui.message = format!("Saved {name}.");
                    file_ui.dialog = None;
                }
                Err(error) => {
                    if let Some(dialog) = file_ui.dialog.as_mut() {
                        dialog.error = Some(format!("Could not save score: {error}"));
                        dialog.confirm_overwrite = false;
                    }
                }
            }
        }
        Some(ScoreDialogAction::Cancel) | None => {}
    }
}

fn toggle(ui: &mut egui::Ui, setter: &ParamSetter, param: &BoolParam, label: &str) {
    let mut value = param.value();
    if ui.checkbox(&mut value, label).changed() {
        setter.begin_set_parameter(param);
        setter.set_parameter(param, value);
        setter.end_set_parameter(param);
    }
}

fn mark_dirty(setter: &ParamSetter, params: &RustelParams) {
    setter.begin_set_parameter(&params.score_revision);
    setter.set_parameter(
        &params.score_revision,
        (params.score_revision.value() + 1) % 1_000_001,
    );
    setter.end_set_parameter(&params.score_revision);
}
