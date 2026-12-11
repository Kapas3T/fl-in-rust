mod browser;
mod engine;
mod mixer;
mod piano;
mod playlist;
mod project;
mod rack;
mod sampler;
mod stretch;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui::{self, Color32, Key, KeyboardShortcut, LayerId, Modifiers, Pos2, Rect, RichText};
use engine::{Channel, Engine, Msg, Params, Sample, Shared, StretchKey, StretchMode, MAX_CHANNELS, STEPS};
use project::{Clip, ClipKind, Note, Project};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;

/// Runtime audio for one channel: the loaded sample and its stretched render.
#[derive(Default)]
struct Slot {
    orig: Option<Arc<Sample>>,
    rendered: Option<(StretchKey, Arc<Sample>)>,
    busy: bool,
}

struct RenderDone {
    c: usize,
    key: StretchKey,
    orig: Arc<Sample>,
    out: Result<Arc<Sample>, String>,
}

/// Where a dropped file goes.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Target {
    Channel(usize),
    NewChannel,
    Clip { track: usize, bar: u32 },
}

/// File actions that wait for "save changes?" confirmation.
#[derive(Clone, Copy, PartialEq)]
enum Pending {
    New,
    Open,
    Quit,
}

#[derive(Default)]
struct Windows {
    mixer: bool,
    rack: bool,
    playlist: bool,
    piano: bool,
    browser: bool,
}

struct App {
    proj: Project,
    slots: Vec<Slot>,
    path: Option<PathBuf>,
    saved: String, // project JSON at the last save/open, to detect unsaved changes
    tx: Sender<Msg>,
    shared: Arc<Shared>,
    playing: bool,
    song: bool, // PAT/SONG selector
    win: Windows,
    open: Vec<bool>, // sampler window open, per channel
    selected: usize,
    clipboard: Option<([bool; STEPS], Vec<Note>)>,
    error: Option<String>,
    confirm: Option<Pending>,
    quitting: bool,
    drops: Vec<PathBuf>, // files dropped this frame, not yet claimed by a window
    pointer: Option<Pos2>,
    loads: Vec<(PathBuf, Target)>,
    render_tx: Sender<RenderDone>,
    render_rx: Receiver<RenderDone>,
    meter: [f32; 2],
    browser: browser::Browser,
    piano: piano::PianoState,
    title: String,
    _stream: cpal::Stream, // dropping it stops audio
}

fn start_audio(bpm: f32) -> Result<(cpal::Stream, Sender<Msg>, Arc<Shared>), String> {
    let device = cpal::default_host().default_output_device().ok_or("no audio output device")?;
    let cfg = device.default_output_config().map_err(|e| e.to_string())?;
    // shortcut: assumes the device accepts f32 output (true for PipeWire/Pulse/ALSA plug), add format conversion if a device rejects it
    let config: cpal::StreamConfig = cfg.into();
    let (tx, rx) = channel();
    let mut eng = Engine::new(config.sample_rate as f32, vec![], bpm, rx);
    let shared = eng.shared.clone();
    let nch = config.channels as usize;
    let stream = device
        .build_output_stream(config, move |out: &mut [f32], _| eng.process(out, nch), |e| eprintln!("audio error: {e}"), None)
        .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok((stream, tx, shared))
}

fn pick_wav() -> Option<PathBuf> {
    rfd::FileDialog::new().add_filter("WAV audio", &["wav", "WAV"]).pick_file()
}

impl App {
    fn new(stream: cpal::Stream, tx: Sender<Msg>, shared: Arc<Shared>) -> Self {
        let (render_tx, render_rx) = channel();
        let mut app = App {
            proj: Project::default(),
            slots: vec![],
            path: None,
            saved: String::new(),
            tx,
            shared,
            playing: false,
            song: false,
            win: Windows { rack: true, browser: true, ..Default::default() },
            open: vec![],
            selected: 0,
            clipboard: None,
            error: None,
            confirm: None,
            quitting: false,
            drops: vec![],
            pointer: None,
            loads: vec![],
            render_tx,
            render_rx,
            meter: [0.0; 2],
            browser: browser::Browser::new(),
            piano: piano::PianoState::default(),
            title: String::new(),
            _stream: stream,
        };
        app.set_project(Project::default(), None);
        app
    }

    // ---------- engine sync ----------

    /// The sound channel `c` plays: the stretched render in stretch modes (original until it's ready).
    fn playable(&self, c: usize) -> Option<Arc<Sample>> {
        let s = &self.slots[c];
        match self.proj.channels[c].stretch_key() {
            Some(_) => s.rendered.as_ref().map(|r| r.1.clone()).or(s.orig.clone()),
            None => s.orig.clone(),
        }
    }

    fn sync(&self, c: usize) {
        let ch = Channel { p: self.proj.channels[c].clone(), sample: self.playable(c), steps: self.proj.patterns[self.proj.current].steps[c] };
        let _ = self.tx.send(Msg::Channel(c, ch));
    }

    fn sync_steps(&self) {
        (0..self.proj.channels.len()).for_each(|c| self.sync(c));
    }

    fn sync_master(&self) {
        let m = &self.proj.mixer[0];
        let _ = self.tx.send(Msg::MasterVol(if m.mute { 0.0 } else { m.vol }));
    }

    /// Replace the whole project (new/open) and rebuild engine state.
    fn set_project(&mut self, proj: Project, path: Option<PathBuf>) {
        let mut missing = vec![];
        self.slots = proj
            .channels
            .iter()
            .map(|p| Slot {
                orig: p.source.as_deref().and_then(|s| Sample::from_source(s).map_err(|e| missing.push(e)).ok()),
                ..Default::default()
            })
            .collect();
        self.open = vec![false; proj.channels.len()];
        self.saved = proj.to_json();
        self.proj = proj;
        self.path = path;
        self.selected = 0;
        let _ = self.tx.send(Msg::Stop);
        self.playing = false;
        let _ = self.tx.send(Msg::Truncate(0));
        self.sync_steps();
        for m in [Msg::Bpm(self.proj.bpm), Msg::Swing(self.proj.swing), Msg::Metronome(self.proj.metronome)] {
            let _ = self.tx.send(m);
        }
        self.sync_master();
        if !missing.is_empty() {
            self.error = Some(format!("Could not load {} sample(s): {}", missing.len(), missing.join("; ")));
        }
    }

    // ---------- channels & files ----------

    fn add_channel(&mut self, params: Params, orig: Option<Arc<Sample>>) -> Option<usize> {
        if self.proj.channels.len() >= MAX_CHANNELS {
            self.error = Some(format!("channel limit ({MAX_CHANNELS}) reached"));
            return None;
        }
        let c = self.proj.add_channel(params);
        self.slots.push(Slot { orig, ..Default::default() });
        self.open.push(false);
        self.sync(c);
        Some(c)
    }

    /// Add menu > Sampler: a new empty sampler channel with its window open.
    fn add_sampler(&mut self) {
        if let Some(c) = self.add_channel(Params::default(), None) {
            self.open[c] = true;
            self.selected = c;
        }
    }

    /// A window offers to take this frame's dropped files if the pointer is over `rect` on `layer`.
    fn claim(&mut self, ctx: &egui::Context, rect: Rect, layer: LayerId, target: impl FnOnce(Pos2) -> Target) {
        let Some(p) = self.pointer.filter(|p| !self.drops.is_empty() && rect.contains(*p)) else { return };
        if ctx.layer_id_at(p) != Some(layer) {
            return; // another window is on top here
        }
        let target = target(p);
        let mut files = std::mem::take(&mut self.drops).into_iter();
        self.loads.extend(files.next().map(|f| (f, target)));
        self.loads.extend(files.map(|f| (f, Target::NewChannel))); // extra files become new channels
    }

    fn apply_loads(&mut self) {
        for (path, target) in std::mem::take(&mut self.loads) {
            let smp = match Sample::load(&path) {
                Ok(s) => Arc::new(s),
                Err(e) => {
                    self.error = Some(e);
                    continue;
                }
            };
            let source = Some(path.to_string_lossy().into_owned());
            match target {
                Target::Channel(c) => {
                    self.proj.channels[c].source = source;
                    self.slots[c] = Slot { orig: Some(smp), ..Default::default() };
                    self.sync(c);
                }
                Target::NewChannel => {
                    self.add_channel(Params { source, ..Params::default() }, Some(smp));
                }
                Target::Clip { track, bar } => {
                    if let Some(c) = self.add_channel(Params { source, ..Params::default() }, Some(smp)) {
                        self.proj.playlist.push(Clip { track, bar, kind: ClipKind::Audio(c) });
                    }
                }
            }
        }
    }

    /// Collect finished stretch renders and start new ones (only when no knob is being dragged).
    fn pump_renders(&mut self, ctx: &egui::Context) {
        while let Ok(d) = self.render_rx.try_recv() {
            let current = self.proj.channels.get(d.c).and_then(|p| p.stretch_key());
            if let Some(slot) = self.slots.get_mut(d.c) {
                if slot.orig.as_ref().is_some_and(|o| Arc::ptr_eq(o, &d.orig)) {
                    slot.busy = false;
                    if current == Some(d.key) {
                        // on failure, play the unstretched sample rather than retrying forever
                        let out = d.out.unwrap_or_else(|e| {
                            self.error = Some(format!("Stretching failed: {e}"));
                            d.orig.clone()
                        });
                        slot.rendered = Some((d.key, out));
                        self.sync(d.c);
                    }
                }
            }
        }
        if ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        for c in 0..self.slots.len() {
            let (Some(key), Some(orig)) = (self.proj.channels[c].stretch_key(), self.slots[c].orig.clone()) else { continue };
            let slot = &mut self.slots[c];
            if slot.busy || slot.rendered.as_ref().is_some_and(|(k, _)| *k == key) {
                continue;
            }
            slot.busy = true;
            let (tx, ctx) = (self.render_tx.clone(), ctx.clone());
            std::thread::spawn(move || {
                let formant = (key.mode == StretchMode::StretchPro).then_some(key.formant);
                let out = std::panic::catch_unwind(|| Arc::new(stretch::render(&orig, key.pitch, key.mul, formant)))
                    .map_err(|e| e.downcast_ref::<String>().cloned().or(e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_default());
                let _ = tx.send(RenderDone { c, key, orig, out });
                ctx.request_repaint();
            });
        }
    }

    // ---------- file menu ----------

    fn dirty(&self) -> bool {
        self.proj.to_json() != self.saved
    }

    /// Run a file action, asking to save first if there are unsaved changes.
    fn request(&mut self, action: Pending, ctx: &egui::Context) {
        if self.dirty() {
            self.confirm = Some(action);
        } else {
            self.run(action, ctx);
        }
    }

    fn run(&mut self, action: Pending, ctx: &egui::Context) {
        match action {
            Pending::New => self.set_project(Project::default(), None),
            Pending::Open => {
                let Some(path) = rfd::FileDialog::new().add_filter("flrs project", &["flrs"]).pick_file() else { return };
                match Project::load(&path) {
                    Ok(p) => self.set_project(p, Some(path)),
                    Err(e) => self.error = Some(e),
                }
            }
            Pending::Quit => {
                self.quitting = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    /// Save (or Save as when `ask` or never saved). Returns false if cancelled or failed.
    fn save(&mut self, ask: bool) -> bool {
        let path = match (&self.path, ask) {
            (Some(p), false) => p.clone(),
            _ => match rfd::FileDialog::new().add_filter("flrs project", &["flrs"]).set_file_name("untitled.flrs").save_file() {
                Some(p) if p.extension().is_none() => p.with_extension("flrs"),
                Some(p) => p,
                None => return false,
            },
        };
        match self.proj.save(&path) {
            Ok(()) => {
                self.saved = self.proj.to_json();
                self.path = Some(path);
                true
            }
            Err(e) => {
                self.error = Some(e);
                false
            }
        }
    }

    // ---------- edit menu: works on the selected channel in the current pattern, like FL's channel rack ----------

    fn copy(&mut self) {
        let pat = &self.proj.patterns[self.proj.current];
        if let (Some(s), Some(n)) = (pat.steps.get(self.selected), pat.notes.get(self.selected)) {
            self.clipboard = Some((*s, n.clone()));
        }
    }

    fn cut(&mut self) {
        self.copy();
        let c = self.selected;
        let pat = &mut self.proj.patterns[self.proj.current];
        if c < pat.steps.len() {
            pat.steps[c] = [false; STEPS];
            pat.notes[c].clear();
            self.sync(c);
        }
    }

    fn paste(&mut self) {
        let c = self.selected;
        let Some((s, n)) = self.clipboard.clone() else { return };
        let pat = &mut self.proj.patterns[self.proj.current];
        if c < pat.steps.len() {
            pat.steps[c] = s;
            pat.notes[c] = n;
            self.sync(c);
        }
    }

    fn select_pattern(&mut self, i: usize) {
        self.proj.current = i;
        self.sync_steps();
    }

    // ---------- transport ----------

    fn play_pause(&mut self) {
        self.playing = !self.playing;
        let _ = self.tx.send(if self.playing { Msg::Play } else { Msg::Pause });
    }

    fn stop(&mut self) {
        self.playing = false;
        let _ = self.tx.send(Msg::Stop);
    }

    // ---------- main window ----------

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let cmd = |k| KeyboardShortcut::new(Modifiers::COMMAND, k);
        // consumed so a focused button doesn't also react to Space
        let (space, save_as, save, open, new) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::Space),
                i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND | Modifiers::SHIFT, Key::S)),
                i.consume_shortcut(&cmd(Key::S)),
                i.consume_shortcut(&cmd(Key::O)),
                i.consume_shortcut(&cmd(Key::N)),
            )
        });
        let (copy, cut, paste) = ctx.input(|i| {
            let ev = |f: fn(&egui::Event) -> bool| i.events.iter().any(f);
            (
                ev(|e| matches!(e, egui::Event::Copy)),
                ev(|e| matches!(e, egui::Event::Cut)),
                ev(|e| matches!(e, egui::Event::Paste(_))) || (i.modifiers.command && i.key_pressed(Key::V)),
            )
        });
        if save_as || save {
            self.save(save_as);
        }
        if open {
            self.request(Pending::Open, ctx);
        }
        if new {
            self.request(Pending::New, ctx);
        }
        if space {
            if self.playing { self.stop() } else { self.play_pause() } // FL: space = play/stop
        }
        if copy {
            self.copy();
        }
        if cut {
            self.cut();
        }
        if paste {
            self.paste();
        }
    }

    fn menus(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let item = |ui: &mut egui::Ui, text: &str, sc: &str| ui.add(egui::Button::new(text).shortcut_text(sc)).clicked();
        ui.menu_button("FILE", |ui| {
            if item(ui, "New", "Ctrl+N") {
                self.request(Pending::New, &ctx);
            }
            if item(ui, "Open…", "Ctrl+O") {
                self.request(Pending::Open, &ctx);
            }
            ui.separator();
            if item(ui, "Save", "Ctrl+S") {
                self.save(false);
            }
            if item(ui, "Save as…", "Ctrl+Shift+S") {
                self.save(true);
            }
            ui.separator();
            if item(ui, "Exit", "") {
                self.request(Pending::Quit, &ctx);
            }
        });
        ui.menu_button("EDIT", |ui| {
            if item(ui, "Cut", "Ctrl+X") {
                self.cut();
            }
            if item(ui, "Copy", "Ctrl+C") {
                self.copy();
            }
            if ui.add_enabled(self.clipboard.is_some(), egui::Button::new("Paste").shortcut_text("Ctrl+V")).clicked() {
                self.paste();
            }
        });
        ui.menu_button("ADD", |ui| {
            if ui.button("Sampler").clicked() {
                self.add_sampler();
            }
        });
        ui.menu_button("PATTERNS", |ui| {
            if ui.button("Create new pattern").clicked() {
                self.proj.add_pattern();
                self.sync_steps();
            }
            ui.separator();
            for i in 0..self.proj.patterns.len() {
                if ui.selectable_label(i == self.proj.current, &self.proj.patterns[i].name).clicked() {
                    self.select_pattern(i);
                }
            }
        });
        for name in ["VIEW", "OPTIONS", "TOOLS", "HELP"] {
            ui.menu_button(name, |ui| {
                ui.add_enabled(false, egui::Label::new("Nothing here yet"));
            });
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(12.0);
        // transport island: PAT/SONG | play/pause | stop
        egui::Frame::new().fill(Color32::from_gray(22)).stroke((1.0, Color32::from_gray(70))).corner_radius(4.0).inner_margin(2.0).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let small = |t| RichText::new(t).size(9.0);
                    if ui.selectable_label(!self.song, small("PAT")).on_hover_text("Play the current pattern").clicked() {
                        self.song = false;
                    }
                    if ui.selectable_label(self.song, small("SONG")).on_hover_text("Play the playlist (connects with the playlist later)").clicked() {
                        self.song = true;
                    }
                });
                let icon = if self.playing { "⏸" } else { "▶" };
                if ui.add(egui::Button::new(RichText::new(icon).size(16.0)).selected(self.playing)).on_hover_text("Play / pause").clicked() {
                    self.play_pause();
                }
                if ui.button(RichText::new("⏹").size(16.0)).on_hover_text("Stop (rewind)").clicked() {
                    self.stop();
                }
            });
        });
        ui.add_enabled(false, egui::Button::new(RichText::new("⏺").size(16.0).color(Color32::from_rgb(220, 60, 60)))).on_disabled_hover_text("Record (coming later)");
        let r = ui.add(egui::DragValue::new(&mut self.proj.bpm).range(10.0..=522.0).speed(0.5).fixed_decimals(3)).on_hover_text("Tempo (BPM)");
        if r.changed() {
            let _ = self.tx.send(Msg::Bpm(self.proj.bpm));
        }
        if ui.add(egui::Button::new("𝅘𝅥 Metronome").selected(self.proj.metronome)).clicked() {
            self.proj.metronome = !self.proj.metronome;
            let _ = self.tx.send(Msg::Metronome(self.proj.metronome));
        }
        ui.separator();
        let w = &mut self.win;
        for (flag, icon, tip) in [
            (&mut w.mixer, "🎚", "Mixer"),
            (&mut w.rack, "▦", "Channel rack"),
            (&mut w.playlist, "☰", "Playlist"),
            (&mut w.piano, "🎹", "Piano roll"),
            (&mut w.browser, "📁", "Browser"),
        ] {
            if ui.add(egui::Button::new(RichText::new(icon).size(15.0)).selected(*flag)).on_hover_text(tip).clicked() {
                *flag = !*flag;
            }
        }
    }

    fn sampler_windows(&mut self, ctx: &egui::Context) {
        for c in 0..self.proj.channels.len() {
            if !self.open[c] {
                continue;
            }
            let smp = self.playable(c);
            let busy = self.slots[c].busy;
            let mut open = true;
            let out = sampler::window(ctx, c, &mut self.proj.channels[c], smp.as_ref(), busy, &mut open);
            self.open[c] = open;
            if out.changed {
                self.sync(c);
            }
            if out.preview {
                let _ = self.tx.send(Msg::Trigger(c, 0.0));
            }
            if out.load {
                self.loads.extend(pick_wav().map(|p| (p, Target::Channel(c))));
            }
            if out.clear {
                self.proj.channels[c].source = None;
                self.slots[c] = Slot::default();
                self.sync(c);
            }
            if let Some((rect, layer)) = out.drop_zone {
                self.claim(ctx, rect, layer, |_| Target::Channel(c));
            }
        }
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(action) = self.confirm else { return };
        let mut choice = None;
        let resp = egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
            ui.label("Save changes to the current project?");
            ui.horizontal(|ui| {
                for (i, t) in ["Save", "Don't save", "Cancel"].into_iter().enumerate() {
                    if ui.button(t).clicked() {
                        choice = Some(i);
                    }
                }
            });
        });
        if resp.should_close() && choice.is_none() {
            choice = Some(2);
        }
        match choice {
            Some(0) => {
                if self.save(false) {
                    self.confirm = None;
                    self.run(action, ctx);
                }
            }
            Some(1) => {
                self.confirm = None;
                self.run(action, ctx);
            }
            Some(_) => self.confirm = None,
            None => {}
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting && self.dirty() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm = Some(Pending::Quit);
        }
        self.shortcuts(&ctx);

        // files dropped from the OS, or dragged from the browser and released this frame
        let (mut drops, pointer, released) = ctx.input(|i| {
            let d: Vec<PathBuf> = i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect();
            (d, i.pointer.hover_pos(), i.pointer.any_released())
        });
        if let Some(p) = egui::DragAndDrop::payload::<PathBuf>(&ctx) {
            if released {
                drops.push((*p).clone());
                egui::DragAndDrop::clear_payload(&ctx);
            } else if let Some(pos) = pointer {
                let painter = ctx.layer_painter(LayerId::new(egui::Order::Tooltip, egui::Id::unique("dnd_label")));
                let name = p.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                painter.text(pos + egui::vec2(14.0, 8.0), egui::Align2::LEFT_TOP, format!("🔊 {name}"), egui::FontId::proportional(13.0), Color32::WHITE);
            }
        }
        self.drops = drops;
        self.pointer = pointer;

        let [l, r] = self.shared.take_peaks();
        self.meter = [l.max(self.meter[0] * 0.9), r.max(self.meter[1] * 0.9)];

        egui::Panel::top("main_bar").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                self.menus(ui);
                self.toolbar(ui);
            });
        });
        if self.win.browser {
            self.browser_panel(ui);
        }
        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(e) = &self.error {
                if ui.colored_label(Color32::LIGHT_RED, format!("⚠ {e} (click to dismiss)")).clicked() {
                    self.error = None;
                }
            }
            ui.centered_and_justified(|ui| ui.label(RichText::new("flrs").size(48.0).color(Color32::from_gray(40))));
        });
        if self.win.rack {
            self.rack_window(&ctx);
        }
        if self.win.playlist {
            self.playlist_window(&ctx);
        }
        if self.win.piano {
            self.piano_window(&ctx);
        }
        if self.win.mixer {
            self.mixer_window(&ctx);
        }
        self.sampler_windows(&ctx);
        // a drop nobody claimed becomes a new channel
        self.loads.extend(std::mem::take(&mut self.drops).into_iter().map(|p| (p, Target::NewChannel)));
        self.apply_loads();
        self.pump_renders(&ctx);
        self.confirm_dialog(&ctx);

        let name = self.path.as_ref().and_then(|p| p.file_stem()).map_or("untitled".into(), |s| s.to_string_lossy().into_owned());
        let title = format!("flrs – {name}{}", if self.dirty() { " *" } else { "" });
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
        let busy = self.slots.iter().any(|s| s.busy);
        if self.playing || busy || self.meter.iter().any(|&m| m > 0.001) {
            ctx.request_repaint_after(std::time::Duration::from_millis(16)); // animate only while something moves
        }
    }
}

fn main() -> eframe::Result<()> {
    let (stream, tx, shared) = start_audio(130.0).unwrap_or_else(|e| {
        eprintln!("could not start audio: {e}");
        std::process::exit(1)
    });
    let app = App::new(stream, tx, shared);
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1280.0, 800.0]).with_title("flrs"),
        ..Default::default()
    };
    eframe::run_native("flrs", opts, Box::new(|_| Ok(Box::new(app))))
}
