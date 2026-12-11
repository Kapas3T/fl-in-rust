//! Channel rack window: one row per channel with pan/vol knobs, name (opens its plugin) and 16 steps.
use crate::sampler::{knob, pan_text, pct};
use crate::{App, Target};
use eframe::egui::{self, Color32, RichText, Sense, Vec2};
use crate::engine::STEPS;
use std::sync::atomic::Ordering;

impl App {
    pub(crate) fn rack_window(&mut self, ctx: &egui::Context) {
        let mut open = true;
        let title = format!("Channel rack – {}", self.proj.patterns[self.proj.current].name);
        egui::Window::new(title)
            .id(egui::Id::unique("rack"))
            .open(&mut open)
            .default_pos([250.0, 70.0])
            .resizable(false)
            .show(ctx, |ui| self.rack_ui(ui));
        self.win.rack = open;
    }

    fn rack_ui(&mut self, ui: &mut egui::Ui) {
        let head = self.shared.playhead.load(Ordering::Relaxed);
        let cur = self.proj.current;
        let mut rows = vec![];
        for c in 0..self.proj.channels.len() {
            let row = ui.horizontal(|ui| {
                // selection LED: the channel Edit menu and the piano roll work on
                let (led, resp) = ui.allocate_exact_size(Vec2::new(8.0, 22.0), Sense::click());
                let on = self.selected == c;
                ui.painter().rect_filled(led.shrink2(egui::vec2(1.0, 5.0)), 2.0, if on { Color32::from_rgb(120, 230, 90) } else { Color32::from_gray(55) });
                if resp.on_hover_text("Select").clicked() {
                    self.selected = c;
                }
                let p = &mut self.proj.channels[c];
                let mut dirty = knob(ui, &mut p.pan, -1.0, 1.0, 0.0, 20.0, "", pan_text).changed();
                dirty |= knob(ui, &mut p.vol, 0.0, 1.0, 0.78, 20.0, "", pct).changed();
                let name = self.slots[c].orig.as_ref().map_or("Sampler".to_string(), |s| s.name.clone());
                let btn = egui::Button::new(RichText::new(name).small()).truncate().selected(self.open[c]);
                if ui.add_sized([110.0, 22.0], btn).on_hover_text("Open the plugin · drop a WAV on this row to replace its sample").clicked() {
                    self.open[c] = !self.open[c];
                    self.selected = c;
                }
                let steps = &mut self.proj.patterns[cur].steps[c];
                for s in 0..STEPS {
                    // FL-style alternating colour per beat (4 steps)
                    let (off, on) = if (s / 4) % 2 == 0 {
                        (Color32::from_gray(70), Color32::from_rgb(230, 120, 120))
                    } else {
                        (Color32::from_gray(50), Color32::from_rgb(200, 90, 90))
                    };
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(20.0, 26.0), Sense::click());
                    let mut fill = if steps[s] { on } else { off };
                    if s == head {
                        fill = fill.gamma_multiply(1.5);
                    }
                    ui.painter().rect_filled(rect.shrink(1.0), 3.0, fill);
                    // left click toggles, right click clears (FL behaviour)
                    let new = if resp.clicked() { Some(!steps[s]) } else if resp.secondary_clicked() { Some(false) } else { None };
                    if let Some(v) = new {
                        steps[s] = v;
                        dirty = true;
                    }
                }
                dirty
            });
            if row.inner {
                self.sync(c);
            }
            rows.push((row.response.rect, c));
        }
        let (ctx, layer) = (ui.ctx().clone(), ui.layer_id());
        for (rect, c) in rows {
            self.claim(&ctx, rect, layer, |_| Target::Channel(c));
        }
        if ui.button("+ Add sampler").clicked() {
            self.add_sampler();
        }
        // anywhere else in the rack: new channel
        self.claim(&ctx, ui.min_rect(), layer, |_| Target::NewChannel);
    }
}
