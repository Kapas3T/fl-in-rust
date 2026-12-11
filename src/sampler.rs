//! Sampler UI: knob widget, waveform editor and the per-channel settings window (modelled on FL's Channel settings).
use crate::engine::{Channel, Interp};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Rect, Response, RichText, Sense, Shape, Stroke, Ui};

pub const ACCENT: Color32 = Color32::from_rgb(255, 160, 70);
const WAVE: Color32 = Color32::from_rgb(150, 225, 130);

/// FL-style knob: drag up/down (Shift = fine), double-click resets to `default`.
/// The arc is drawn from 0 for bipolar ranges, from the minimum otherwise.
pub fn knob(ui: &mut Ui, v: &mut f32, lo: f32, hi: f32, default: f32, size: f32, label: &str, fmt: impl Fn(f32) -> String) -> Response {
    let mut r = ui
        .vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            let (rect, mut r) = ui.allocate_exact_size(vec2(size, size), Sense::click_and_drag());
            if r.dragged() {
                let fine = if ui.input(|i| i.modifiers.shift) { 0.1 } else { 1.0 };
                *v = (*v - r.drag_delta().y * (hi - lo) / 200.0 * fine).clamp(lo, hi);
                r.mark_changed();
            }
            if r.double_clicked() {
                *v = default;
                r.mark_changed();
            }
            let p = ui.painter();
            let (c, rad) = (rect.center(), size * 0.5 - 1.0);
            let ang = |x: f32| (-135.0 + 270.0 * (x - lo) / (hi - lo)).to_radians();
            let at = |a: f32, rr: f32| c + vec2(a.sin(), -a.cos()) * rr;
            p.circle_filled(c, rad, Color32::from_gray(38));
            p.circle_stroke(c, rad, Stroke::new(1.0, Color32::from_gray(85)));
            let (a0, a1) = (ang(if lo < 0.0 { 0.0 } else { lo }), ang(*v));
            let arc: Vec<_> = (0..=24).map(|k| at(a0 + (a1 - a0) * k as f32 / 24.0, rad - 2.0)).collect();
            p.add(Shape::line(arc, Stroke::new(2.5, ACCENT)));
            p.line_segment([c, at(a1, rad - 3.0)], Stroke::new(2.0, Color32::WHITE));
            if !label.is_empty() {
                ui.label(RichText::new(label).size(9.0).color(Color32::from_gray(170)));
            }
            r
        })
        .inner;
    r = r.on_hover_text(format!("{label} {}", fmt(*v)).trim().to_string());
    r
}

pub fn pct(v: f32) -> String {
    format!("{:.0}%", v * 100.0)
}

pub fn pan_text(v: f32) -> String {
    match (v * 100.0).round() as i32 {
        0 => "Centered".into(),
        p if p < 0 => format!("{}% left", -p),
        p => format!("{p}% right"),
    }
}

fn section(ui: &mut Ui, title: &str, body: impl FnOnce(&mut Ui)) {
    ui.add_space(4.0);
    ui.label(RichText::new(title).size(10.0).strong().color(ACCENT));
    egui::Frame::group(ui.style()).fill(Color32::from_gray(30)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        body(ui)
    });
}

/// Waveform with trim markers. Click/drag moves whichever marker is closer.
fn waveform(ui: &mut Ui, ch: &mut Channel) -> Response {
    let (rect, mut r) = ui.allocate_exact_size(vec2(ui.available_width(), 110.0), Sense::click_and_drag());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 2.0, Color32::from_rgb(18, 24, 22));
    p.hline(rect.x_range(), rect.center().y, Stroke::new(1.0, Color32::from_gray(50)));
    let Some(smp) = ch.sample.clone().filter(|s| !s.peaks.is_empty()) else {
        p.text(rect.center(), Align2::CENTER_CENTER, "Drop a WAV here or click Load", FontId::proportional(13.0), Color32::GRAY);
        return r;
    };
    // sample-time fraction <-> screen x; reverse mirrors the display like FL
    let to_x = |f: f32| rect.left() + rect.width() * if ch.reverse { 1.0 - f } else { f };
    let from_x = |x: f32| {
        let t = ((x - rect.left()) / rect.width()).clamp(0.0, 1.0);
        if ch.reverse { 1.0 - t } else { t }
    };

    if let Some(pos) = r.interact_pointer_pos() {
        let f = from_x(pos.x);
        let id = r.id.with("grab_end");
        if r.drag_started() || r.clicked() {
            let end = (f - ch.end).abs() < (f - ch.start).abs();
            ui.data_mut(|d| d.insert_temp(id, end));
        }
        if r.dragged() || r.clicked() {
            if ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false) {
                ch.end = f.max(ch.start + 0.001);
            } else {
                ch.start = f.min(ch.end - 0.001);
            }
            r.mark_changed();
        }
    }

    let (n, w) = (smp.peaks.len(), rect.width() as usize);
    let (mid, h) = (rect.center().y, rect.height() * 0.46);
    for px in 0..w {
        // fold every peak bucket under this pixel so nothing is skipped when zoomed out
        let (fa, fb) = (from_x(rect.left() + px as f32), from_x(rect.left() + px as f32 + 1.0));
        let b0 = ((fa.min(fb) * n as f32) as usize).min(n - 1);
        let b1 = ((fa.max(fb) * n as f32).ceil() as usize).clamp(b0 + 1, n);
        let [mut lo, mut hi] = smp.peaks[b0..b1].iter().fold([f32::MAX, f32::MIN], |[a, b], q| [a.min(q[0]), b.max(q[1])]);
        if ch.invert {
            (lo, hi) = (-hi, -lo);
        }
        let x = rect.left() + px as f32 + 0.5;
        p.line_segment([pos2(x, mid - hi.min(1.0) * h), pos2(x, mid - lo.max(-1.0) * h - 0.5)], Stroke::new(1.0, WAVE));
    }

    let (xs, xe) = (to_x(ch.start), to_x(ch.end));
    let shade = Color32::from_black_alpha(160);
    p.rect_filled(Rect::from_x_y_ranges(rect.left()..=xs.min(xe), rect.y_range()), 0.0, shade);
    p.rect_filled(Rect::from_x_y_ranges(xs.max(xe)..=rect.right(), rect.y_range()), 0.0, shade);
    p.vline(xs, rect.y_range(), Stroke::new(1.5, Color32::from_rgb(120, 200, 255)));
    p.vline(xe, rect.y_range(), Stroke::new(1.5, Color32::from_rgb(255, 110, 110)));
    r.on_hover_text("Click or drag to move the start (blue) or end (red) marker")
}

#[derive(Default)]
pub struct WindowOut {
    pub changed: bool,
    pub load: bool,
    pub preview: bool,
    /// Where the waveform was drawn, so files dropped on it load into this channel.
    pub drop_rect: Option<Rect>,
}

/// One sampler instance (Channel settings window) for channel `c`.
pub fn window(ctx: &egui::Context, c: usize, ch: &mut Channel, open: &mut bool) -> WindowOut {
    let mut out = WindowOut::default();
    let secs = ch.sample.as_ref().map_or(0.0, |s| s.frames.len() as f32 / s.rate);
    let ms = move |f: f32| format!("{:.0} ms", f * secs * 1000.0);
    egui::Window::new(format!("{} – Channel settings", ch.name()))
        .id(egui::Id::unique(("sampler", c)))
        .open(open)
        .resizable(false)
        .default_pos(pos2(260.0 + 28.0 * (c % 10) as f32, 70.0 + 28.0 * (c % 10) as f32)) // cascade like FL
        .default_width(440.0)
        .show(ctx, |ui| {
            ui.set_width(440.0);
            // header: the channel's main knobs, as at the top of FL's Channel settings
            ui.horizontal(|ui| {
                out.changed |= knob(ui, &mut ch.pan, -1.0, 1.0, 0.0, 34.0, "PAN", pan_text).changed();
                out.changed |= knob(ui, &mut ch.vol, 0.0, 1.0, 0.78, 34.0, "VOL", pct).changed();
                out.changed |= knob(ui, &mut ch.pitch, -24.0, 24.0, 0.0, 34.0, "PITCH", |v| format!("{:+.0} cents", v * 100.0)).changed();
                ui.separator();
                ui.vertical(|ui| {
                    ui.label(RichText::new(ch.name()).size(16.0).strong());
                    ui.label(RichText::new(format!("Sampler · {:+.2} st", ch.pitch)).size(10.0).color(Color32::GRAY));
                });
            });

            section(ui, "SAMPLE", |ui| {
                ui.horizontal(|ui| {
                    out.load = ui.button("📂 Load…").on_hover_text("Browse for a WAV file").clicked();
                    out.preview = ui.add_enabled(ch.sample.is_some(), egui::Button::new("▶")).on_hover_text("Preview").clicked();
                    let info = ch.sample.as_ref().map_or("(empty)".into(), |s| format!("{} · {:.2} s · {} Hz", s.name, secs, s.rate));
                    ui.label(RichText::new(info).size(11.0));
                });
                let r = waveform(ui, ch);
                out.changed |= r.changed();
                out.drop_rect = Some(r.rect);
            });

            section(ui, "PRECOMPUTED EFFECTS", |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        out.changed |= ui.checkbox(&mut ch.reverse, "Reverse").changed();
                        out.changed |= ui.checkbox(&mut ch.invert, "Reverse polarity").changed();
                    });
                    ui.separator();
                    out.changed |= knob(ui, &mut ch.start, 0.0, 1.0, 0.0, 30.0, "START", ms).changed();
                    out.changed |= knob(ui, &mut ch.end, 0.0, 1.0, 1.0, 30.0, "END", ms).changed();
                    ch.start = ch.start.min(ch.end - 0.001).max(0.0);
                    ch.end = ch.end.max(ch.start + 0.001).min(1.0);
                });
            });

            section(ui, "RESAMPLING", |ui| {
                ui.horizontal(|ui| {
                    ui.label("Interpolation");
                    egui::ComboBox::from_id_salt(("interp", c)).selected_text(ch.interp.name()).show_ui(ui, |ui| {
                        for m in Interp::ALL {
                            out.changed |= ui.selectable_value(&mut ch.interp, m, m.name()).changed();
                        }
                    });
                });
            });
        });
    out
}
