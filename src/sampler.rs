//! Sampler plugin window (layout follows FL's Sampler): knob widget, waveform editor, settings.
use crate::engine::{Interp, Params, Sample, StretchMode};
use crate::project::MIXER_INSERTS;
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, LayerId, Rect, Response, RichText, Sense, Shape, Stroke, Ui};
use std::sync::Arc;

pub const ACCENT: Color32 = Color32::from_rgb(255, 160, 70);
const WAVE: Color32 = Color32::from_rgb(150, 225, 130);

/// FL-style knob: drag up/down (Shift = fine), double-click resets to `default`.
/// The arc is drawn from 0 for bipolar ranges, from the minimum otherwise.
pub fn knob(ui: &mut Ui, v: &mut f32, lo: f32, hi: f32, default: f32, size: f32, label: &str, fmt: impl Fn(f32) -> String) -> Response {
    let r = ui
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
    r.on_hover_text(format!("{label} {}", fmt(*v)).trim().to_string())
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

fn cents(v: f32) -> String {
    format!("{:+.0} cents", v * 100.0)
}

pub fn section(ui: &mut Ui, title: &str, body: impl FnOnce(&mut Ui)) {
    ui.label(RichText::new(title).size(11.0).strong().color(Color32::from_gray(210)));
    egui::Frame::group(ui.style()).fill(Color32::from_gray(30)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        body(ui)
    });
    ui.add_space(4.0);
}

/// Waveform with trim markers. Click/drag moves whichever marker is closer.
fn waveform(ui: &mut Ui, p: &mut Params, smp: Option<&Arc<Sample>>) -> Response {
    let (rect, mut r) = ui.allocate_exact_size(vec2(ui.available_width(), 120.0), Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, Color32::from_rgb(18, 24, 22));
    let Some(smp) = smp.filter(|s| !s.peaks.is_empty()) else {
        painter.text(rect.center(), Align2::CENTER_CENTER, "DROP SAMPLE HERE", FontId::proportional(22.0), Color32::from_gray(70));
        return r;
    };
    painter.hline(rect.x_range(), rect.center().y, Stroke::new(1.0, Color32::from_gray(50)));
    // sample-time fraction <-> screen x; reverse mirrors the display like FL
    let to_x = |f: f32| rect.left() + rect.width() * if p.reverse { 1.0 - f } else { f };
    let from_x = |x: f32| {
        let t = ((x - rect.left()) / rect.width()).clamp(0.0, 1.0);
        if p.reverse { 1.0 - t } else { t }
    };

    if let Some(pos) = r.interact_pointer_pos() {
        let f = from_x(pos.x);
        let id = r.id.with("grab_end");
        if r.drag_started() || r.clicked() {
            let end = (f - p.end).abs() < (f - p.start).abs();
            ui.data_mut(|d| d.insert_temp(id, end));
        }
        if r.dragged() || r.clicked() {
            if ui.data(|d| d.get_temp::<bool>(id)).unwrap_or(false) {
                p.end = f.max(p.start + 0.001);
            } else {
                p.start = f.min(p.end - 0.001);
            }
            r.mark_changed();
        }
    }

    draw_peaks(&painter, rect, &smp.peaks, p.reverse, p.invert, WAVE);
    let (xs, xe) = (to_x(p.start), to_x(p.end));
    let shade = Color32::from_black_alpha(160);
    painter.rect_filled(Rect::from_x_y_ranges(rect.left()..=xs.min(xe), rect.y_range()), 0.0, shade);
    painter.rect_filled(Rect::from_x_y_ranges(xs.max(xe)..=rect.right(), rect.y_range()), 0.0, shade);
    painter.vline(xs, rect.y_range(), Stroke::new(1.5, Color32::from_rgb(120, 200, 255)));
    painter.vline(xe, rect.y_range(), Stroke::new(1.5, Color32::from_rgb(255, 110, 110)));
    r.on_hover_text("Click or drag to move the start (blue) or end (red) marker")
}

/// Draw min/max peaks into `rect`, folding every bucket under each pixel so nothing is skipped when zoomed out.
pub fn draw_peaks(p: &egui::Painter, rect: Rect, peaks: &[[f32; 2]], reverse: bool, invert: bool, color: Color32) {
    let (n, w) = (peaks.len(), rect.width().max(0.0) as usize);
    if n == 0 {
        return;
    }
    let (mid, h) = (rect.center().y, rect.height() * 0.46);
    for px in 0..w {
        let (mut fa, mut fb) = (px as f32 / w as f32, (px + 1) as f32 / w as f32);
        if reverse {
            (fa, fb) = (1.0 - fb, 1.0 - fa);
        }
        let b0 = ((fa * n as f32) as usize).min(n - 1);
        let b1 = ((fb * n as f32).ceil() as usize).clamp(b0 + 1, n);
        let [mut lo, mut hi] = peaks[b0..b1].iter().fold([f32::MAX, f32::MIN], |[a, b], q| [a.min(q[0]), b.max(q[1])]);
        if invert {
            (lo, hi) = (-hi, -lo);
        }
        let x = rect.left() + px as f32 + 0.5;
        p.line_segment([pos2(x, mid - hi.min(1.0) * h), pos2(x, mid - lo.max(-1.0) * h - 0.5)], Stroke::new(1.0, color));
    }
}

#[derive(Default)]
pub struct WindowOut {
    pub changed: bool,
    pub load: bool,
    pub clear: bool,
    pub preview: bool,
    /// Where the waveform was drawn (and on which layer), so files dropped on it load into this sampler.
    pub drop_zone: Option<(Rect, LayerId)>,
}

/// One Sampler plugin window for channel `c`. `smp` is the sound as it will play (stretched if rendered).
pub fn window(ctx: &egui::Context, c: usize, p: &mut Params, smp: Option<&Arc<Sample>>, rendering: bool, open: &mut bool) -> WindowOut {
    let mut out = WindowOut::default();
    let name = smp.map_or("(none)".to_string(), |s| s.name.clone());
    let secs = smp.map_or(0.0, |s| s.secs());
    let ms = move |f: f32| format!("{:.0} ms", f * secs * 1000.0);
    egui::Window::new(format!("Sampler ({name})"))
        .id(egui::Id::unique(("sampler", c)))
        .open(open)
        .resizable(false)
        .default_pos(pos2(260.0 + 28.0 * (c % 10) as f32, 90.0 + 28.0 * (c % 10) as f32)) // cascade like FL
        .show(ctx, |ui| {
            ui.set_width(560.0);
            // header bar: channel knobs on the right, as in FL
            egui::Frame::new().fill(Color32::from_gray(24)).inner_margin(6.0).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&name).size(15.0).strong());
                    ui.add_space((ui.available_width() - 250.0).max(0.0)); // push the knobs to the right edge
                    out.changed |= knob(ui, &mut p.pan, -1.0, 1.0, 0.0, 30.0, "PAN", pan_text).changed();
                    out.changed |= knob(ui, &mut p.vol, 0.0, 1.0, 0.78, 30.0, "VOL", pct).changed();
                    p.pitch = p.pitch.clamp(-p.pitch_range, p.pitch_range);
                    out.changed |= knob(ui, &mut p.pitch, -p.pitch_range, p.pitch_range, 0.0, 30.0, "PITCH", cents).changed();
                    ui.vertical(|ui| {
                        let r = ui.add(egui::DragValue::new(&mut p.pitch_range).range(1.0..=48.0).speed(0.1).fixed_decimals(0));
                        out.changed |= r.on_hover_text("Pitch knob range, ± semitones").changed();
                        ui.label(RichText::new("RANGE").size(9.0).color(Color32::from_gray(170)));
                    });
                    ui.vertical(|ui| {
                        let mut t = p.track as u32;
                        let r = ui.add(egui::DragValue::new(&mut t).range(0..=MIXER_INSERTS as u32).custom_formatter(|v, _| if v == 0.0 { "M".into() } else { format!("{v}") }));
                        out.changed |= r.on_hover_text("Mixer track (M = master). Routing comes with the mixer.").changed();
                        p.track = t as usize;
                        ui.label(RichText::new("TRACK").size(9.0).color(Color32::from_gray(170)));
                    });
                });
            });
            ui.add_space(4.0);
            ui.columns(2, |cols| {
                let ui = &mut cols[0];
                section(ui, "File", |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&name).size(12.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            out.clear = ui.add_enabled(smp.is_some(), egui::Button::new("✕")).on_hover_text("Remove sample").clicked();
                            out.load = ui.button("📂").on_hover_text("Browse for a WAV file").clicked();
                            out.preview = ui.add_enabled(smp.is_some(), egui::Button::new("▶")).on_hover_text("Preview").clicked();
                        });
                    });
                });
                section(ui, "Playback", |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Interpolation");
                        egui::ComboBox::from_id_salt(("interp", c)).selected_text(p.interp.name()).show_ui(ui, |ui| {
                            for m in Interp::ALL {
                                out.changed |= ui.selectable_value(&mut p.interp, m, m.name()).changed();
                            }
                        });
                    });
                });

                let ui = &mut cols[1];
                section(ui, "Time stretching", |ui| {
                    ui.horizontal(|ui| {
                        out.changed |= knob(ui, &mut p.st_pitch, -12.0, 12.0, 0.0, 30.0, "PITCH", cents).changed();
                        let mut l = p.mul.log2();
                        if knob(ui, &mut l, -2.0, 2.0, 0.0, 30.0, "MUL", |v| format!("×{:.2}", 2f32.powf(v))).changed() {
                            p.mul = 2f32.powf(l);
                            out.changed = true;
                        }
                        if p.mode == StretchMode::StretchPro {
                            out.changed |= knob(ui, &mut p.formant, -12.0, 12.0, 0.0, 30.0, "FORMANT", |v| format!("{v:+.1} st")).changed();
                        }
                        ui.vertical(|ui| {
                            ui.label(RichText::new("Mode").size(10.0));
                            egui::ComboBox::from_id_salt(("mode", c)).width(100.0).selected_text(p.mode.name()).show_ui(ui, |ui| {
                                for m in StretchMode::ALL {
                                    out.changed |= ui.selectable_value(&mut p.mode, m, m.name()).changed();
                                }
                            });
                            if rendering {
                                ui.label(RichText::new("rendering…").size(10.0).color(ACCENT));
                            }
                        });
                    });
                });
                section(ui, "Precomputed effects", |ui| {
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            out.changed |= ui.checkbox(&mut p.invert, "Reverse polarity").changed();
                            out.changed |= ui.checkbox(&mut p.reverse, "Reverse").changed();
                        });
                        out.changed |= knob(ui, &mut p.start, 0.0, 1.0, 0.0, 30.0, "SMP START", ms).changed();
                        out.changed |= knob(ui, &mut p.end, 0.0, 1.0, 1.0, 30.0, "END", ms).changed();
                        p.start = p.start.min(p.end - 0.001).max(0.0);
                        p.end = p.end.max(p.start + 0.001).min(1.0);
                    });
                });
            });
            let r = waveform(ui, p, smp);
            out.changed |= r.changed();
            out.drop_zone = Some((r.rect, ui.layer_id()));
        });
    out
}
