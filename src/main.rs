mod engine;
mod sampler;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui::{self, Color32, RichText, Sense, Vec2};
use engine::{default_channels, Channel, Engine, Msg, Sample, MAX_CHANNELS, STEPS};
use sampler::{knob, pan_text, pct};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;

struct App {
    channels: Vec<Channel>,
    open: Vec<bool>, // sampler window open, per channel
    bpm: f32,
    swing: f32,
    playing: bool,
    tx: Sender<Msg>,
    playhead: Arc<AtomicUsize>,
    error: Option<String>,
    _stream: cpal::Stream, // dropping it stops audio
}

fn start_audio(channels: Vec<Channel>, bpm: f32) -> Result<(cpal::Stream, Sender<Msg>, Arc<AtomicUsize>), String> {
    let device = cpal::default_host().default_output_device().ok_or("no audio output device")?;
    let cfg = device.default_output_config().map_err(|e| e.to_string())?;
    // shortcut: assumes the device accepts f32 output (true for PipeWire/Pulse/ALSA plug), add format conversion if a device rejects it
    let config: cpal::StreamConfig = cfg.into();
    let (tx, rx) = channel();
    let mut eng = Engine::new(config.sample_rate as f32, channels, bpm, rx);
    let playhead = eng.playhead.clone();
    let nch = config.channels as usize;
    let stream = device
        .build_output_stream(config, move |out: &mut [f32], _| eng.process(out, nch), |e| eprintln!("audio error: {e}"), None)
        .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    Ok((stream, tx, playhead))
}

fn pick_wav() -> Option<PathBuf> {
    rfd::FileDialog::new().add_filter("WAV audio", &["wav", "WAV"]).pick_file()
}

impl App {
    fn toggle_play(&mut self) {
        self.playing = !self.playing;
        let _ = self.tx.send(Msg::Play(self.playing));
    }

    fn sync(&self, c: usize) {
        let _ = self.tx.send(Msg::Channel(c, self.channels[c].clone()));
    }

    /// Append a channel; returns its index, or None at the channel limit.
    fn add_channel(&mut self, ch: Channel) -> Option<usize> {
        if self.channels.len() >= MAX_CHANNELS {
            self.error = Some(format!("channel limit ({MAX_CHANNELS}) reached"));
            return None;
        }
        self.channels.push(ch);
        self.open.push(false);
        let c = self.channels.len() - 1;
        self.sync(c);
        Some(c)
    }

    /// Load a WAV into channel `target`, or into a new channel when `None`.
    fn load_sample(&mut self, path: PathBuf, target: Option<usize>) {
        let smp = match Sample::load(&path) {
            Ok(s) => Arc::new(s),
            Err(e) => return self.error = Some(e),
        };
        match target {
            Some(c) => {
                self.channels[c].sample = Some(smp);
                self.sync(c);
            }
            None => {
                self.add_channel(Channel::new(Some(smp)));
            }
        }
    }

    fn transport(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let label = if self.playing { "■ Stop" } else { "▶ Play" };
            if ui.button(RichText::new(label).size(16.0)).clicked() {
                self.toggle_play();
            }
            ui.separator();
            ui.label("Tempo");
            if ui.add(egui::DragValue::new(&mut self.bpm).range(10.0..=522.0).speed(0.5).fixed_decimals(3)).changed() {
                let _ = self.tx.send(Msg::Bpm(self.bpm));
            }
            ui.separator();
            ui.label("Swing");
            if ui.add(egui::Slider::new(&mut self.swing, 0.0..=1.0).show_value(false)).changed() {
                let _ = self.tx.send(Msg::Swing(self.swing));
            }
        });
    }

    /// Draws the rack; returns file loads requested (path, target channel or None for a new one).
    fn channel_rack(&mut self, ui: &mut egui::Ui, dropped: &[PathBuf], pointer: Option<egui::Pos2>) -> Vec<(PathBuf, Option<usize>)> {
        let head = self.playhead.load(Ordering::Relaxed);
        let mut loads = vec![];
        let mut changed = vec![];
        for (c, ch) in self.channels.iter_mut().enumerate() {
            let row = ui.horizontal(|ui| {
                let mut dirty = knob(ui, &mut ch.pan, -1.0, 1.0, 0.0, 20.0, "", pan_text).changed();
                dirty |= knob(ui, &mut ch.vol, 0.0, 1.0, 0.78, 20.0, "", pct).changed();
                let open = &mut self.open[c];
                let name = egui::Button::new(RichText::new(ch.name()).small()).truncate().selected(*open);
                if ui.add_sized([110.0, 22.0], name).on_hover_text("Open channel settings · drop a WAV on this row to replace it").clicked() {
                    *open = !*open;
                }
                for s in 0..STEPS {
                    // FL-style alternating colour per beat (4 steps)
                    let (off, on) = if (s / 4) % 2 == 0 {
                        (Color32::from_gray(70), Color32::from_rgb(230, 120, 120))
                    } else {
                        (Color32::from_gray(50), Color32::from_rgb(200, 90, 90))
                    };
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(20.0, 26.0), Sense::click());
                    let mut fill = if ch.steps[s] { on } else { off };
                    if s == head {
                        fill = fill.gamma_multiply(1.5);
                    }
                    ui.painter().rect_filled(rect.shrink(1.0), 3.0, fill);
                    // left click toggles, right click clears (FL behaviour)
                    let new = if resp.clicked() { Some(!ch.steps[s]) } else if resp.secondary_clicked() { Some(false) } else { None };
                    if let Some(v) = new {
                        ch.steps[s] = v;
                        dirty = true;
                    }
                }
                dirty
            });
            if row.inner {
                changed.push(c);
            }
            // a file dropped on a row replaces that channel's sound (FL behaviour)
            if pointer.is_some_and(|p| row.response.rect.contains(p)) {
                loads.extend(dropped.iter().take(1).map(|p| (p.clone(), Some(c))));
            }
        }
        changed.into_iter().for_each(|c| self.sync(c));
        if ui.button("+ Add sampler").on_hover_text("New empty sampler channel").clicked() {
            if let Some(c) = self.add_channel(Channel::new(None)) {
                self.open[c] = true;
            }
        }
        loads
    }

    /// Draws open sampler windows; returns file loads requested from them.
    fn sampler_windows(&mut self, ctx: &egui::Context, dropped: &[PathBuf], pointer: Option<egui::Pos2>) -> Vec<(PathBuf, Option<usize>)> {
        let mut loads = vec![];
        for c in 0..self.channels.len() {
            if !self.open[c] {
                continue;
            }
            let out = sampler::window(ctx, c, &mut self.channels[c], &mut self.open[c]);
            if out.changed {
                self.sync(c);
            }
            if out.preview {
                let _ = self.tx.send(Msg::Trigger(c));
            }
            if out.load {
                loads.extend(pick_wav().map(|p| (p, Some(c))));
            }
            if out.drop_rect.zip(pointer).is_some_and(|(r, p)| r.contains(p)) {
                loads.extend(dropped.iter().take(1).map(|p| (p.clone(), Some(c))));
            }
        }
        loads
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if ui.input(|i| i.key_pressed(egui::Key::Space)) {
            self.toggle_play();
        }
        let (dropped, pointer, hovering) = ui.input(|i| {
            let paths: Vec<PathBuf> = i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect();
            (paths, i.pointer.hover_pos(), !i.raw.hovered_files.is_empty())
        });
        // windows first: a drop on a sampler's waveform wins over the rack row underneath
        let mut loads = self.sampler_windows(&ui.ctx().clone(), &dropped, pointer);
        egui::Panel::top("transport").show(ui, |ui| self.transport(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Channel rack");
            if let Some(e) = &self.error {
                if ui.colored_label(Color32::LIGHT_RED, format!("⚠ {e} (click to dismiss)")).clicked() {
                    self.error = None;
                }
            }
            if hovering {
                ui.label("Drop on a channel or sampler to replace its sound, anywhere else to add a new channel");
            }
            let rack = egui::ScrollArea::vertical().show(ui, |ui| self.channel_rack(ui, &dropped, pointer)).inner;
            if loads.is_empty() {
                loads = rack;
            }
        });
        if loads.is_empty() {
            loads.extend(dropped.into_iter().map(|p| (p, None)));
        }
        for (p, target) in loads {
            self.load_sample(p, target);
        }
        if self.playing {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(16)); // animate playhead only while playing
        }
    }
}

fn main() -> eframe::Result<()> {
    let channels = default_channels();
    let bpm = 130.0;
    let (stream, tx, playhead) = start_audio(channels.clone(), bpm).unwrap_or_else(|e| {
        eprintln!("could not start audio: {e}");
        std::process::exit(1)
    });
    let open = vec![false; channels.len()];
    let app = App { channels, open, bpm, swing: 0.0, playing: false, tx, playhead, error: None, _stream: stream };
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([900.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native("flrs", opts, Box::new(|_| Ok(Box::new(app))))
}
