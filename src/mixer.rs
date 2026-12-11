//! Mixer window: master + insert strips (fader, pan, mute, meter).
//! shortcut: only the master strip affects audio; channels are routed to inserts when the mixer gets wired in.
use crate::sampler::{knob, pan_text};
use crate::App;
use eframe::egui::{self, vec2, Color32, Rect, RichText, Sense};

impl App {
    pub(crate) fn mixer_window(&mut self, ctx: &egui::Context) {
        let mut open = true;
        egui::Window::new("Mixer")
            .id(egui::Id::unique("mixer"))
            .open(&mut open)
            .default_pos([250.0, 430.0])
            .default_size([760.0, 300.0])
            .show(ctx, |ui| {
                egui::ScrollArea::horizontal().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for i in 0..self.proj.mixer.len() {
                            self.strip(ui, i);
                        }
                    });
                });
            });
        self.win.mixer = open;
    }

    fn strip(&mut self, ui: &mut egui::Ui, i: usize) {
        let master = i == 0;
        let meter = if master { self.meter } else { [0.0; 2] };
        let t = &mut self.proj.mixer[i];
        let fill = if master { Color32::from_gray(40) } else { Color32::from_gray(32) };
        let mut changed = false;
        egui::Frame::new().fill(fill).corner_radius(3.0).inner_margin(4.0).show(ui, |ui| {
            ui.set_width(if master { 70.0 } else { 54.0 });
            ui.vertical_centered(|ui| {
                ui.label(RichText::new(&t.name).size(10.0).strong());
                changed |= knob(ui, &mut t.pan, -1.0, 1.0, 0.0, 22.0, "", pan_text).changed();
                ui.horizontal(|ui| {
                    // stereo peak meter
                    let (r, _) = ui.allocate_exact_size(vec2(10.0, 150.0), Sense::hover());
                    ui.painter().rect_filled(r, 1.0, Color32::from_gray(15));
                    for (k, m) in meter.iter().enumerate() {
                        let col = Rect::from_min_size(r.min + vec2(k as f32 * 5.0, 0.0), vec2(4.0, r.height()));
                        let h = m.clamp(0.0, 1.0) * col.height();
                        let bar = Rect::from_min_max(egui::pos2(col.left(), col.bottom() - h), col.max);
                        let c = if *m > 0.98 { Color32::from_rgb(240, 70, 60) } else { Color32::from_rgb(110, 220, 90) };
                        ui.painter().rect_filled(bar, 0.0, c);
                    }
                    let r = ui.add_sized([20.0, 150.0], egui::Slider::new(&mut t.vol, 0.0..=1.25).vertical().show_value(false));
                    changed |= r.on_hover_text(format!("{:.0}%", t.vol * 100.0)).changed();
                });
                let led = if t.mute { Color32::from_gray(70) } else { Color32::from_rgb(120, 230, 90) };
                if ui.add(egui::Button::new(RichText::new("●").color(led))).on_hover_text("Mute / unmute").clicked() {
                    t.mute = !t.mute;
                    changed = true;
                }
            });
        });
        if master && changed {
            self.sync_master();
        }
    }
}
