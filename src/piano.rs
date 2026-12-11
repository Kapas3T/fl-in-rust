//! Piano roll window: notes of the selected channel in the current pattern.
//! Click to add, drag to move, drag the right edge to resize, right-click to delete. Keys preview the sound.
use crate::engine::{Msg, STEPS};
use crate::project::Note;
use crate::App;
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Rect, Sense, Stroke};

const KEY_H: f32 = 12.0;
const STEP_W: f32 = 18.0;
const KB_W: f32 = 48.0;
const KEYS: i32 = 120; // C0 .. B9
const SHOWN_STEPS: u32 = 4 * STEPS as u32; // four bars

pub struct PianoState {
    last_len: u32, // new notes take the length of the last one touched, like FL
    scrolled: bool,
}

impl Default for PianoState {
    fn default() -> Self {
        PianoState { last_len: 4, scrolled: false }
    }
}

fn is_black(key: i32) -> bool {
    matches!(key % 12, 1 | 3 | 6 | 8 | 10)
}

#[derive(Clone, Copy)]
enum Grab {
    Move { dstep: f32, dkey: i32 },
    Resize,
}

impl App {
    pub(crate) fn piano_window(&mut self, ctx: &egui::Context) {
        let mut open = true;
        let c = self.selected;
        let name = self.slots.get(c).and_then(|s| s.orig.as_ref()).map_or("Sampler".to_string(), |s| s.name.clone());
        egui::Window::new(format!("Piano roll – {name}"))
            .id(egui::Id::unique("piano"))
            .open(&mut open)
            .default_pos([360.0, 330.0])
            .default_size([760.0, 420.0])
            .show(ctx, |ui| {
                if c >= self.proj.channels.len() {
                    ui.label("Add a channel first (ADD > Sampler).");
                    return;
                }
                let mut area = egui::ScrollArea::both().auto_shrink(false);
                if !self.piano.scrolled {
                    area = area.vertical_scroll_offset((KEYS - 1 - 84) as f32 * KEY_H); // open showing C7 down to C4
                    self.piano.scrolled = true;
                }
                area.show(ui, |ui| self.piano_ui(ui, c));
            });
        self.win.piano = open;
    }

    fn piano_ui(&mut self, ui: &mut egui::Ui, c: usize) {
        let (rect, bg) = ui.allocate_exact_size(vec2(KB_W + SHOWN_STEPS as f32 * STEP_W, KEYS as f32 * KEY_H), Sense::click());
        let grid = Rect::from_min_max(rect.min + vec2(KB_W, 0.0), rect.max);
        let key_y = |k: i32| rect.top() + (KEYS - 1 - k) as f32 * KEY_H;
        let painter = ui.painter().clone();
        let clip = ui.clip_rect();

        // rows and keyboard (only the visible keys)
        for k in 0..KEYS {
            let y = key_y(k);
            if y > clip.bottom() || y + KEY_H < clip.top() {
                continue;
            }
            let row = Rect::from_min_size(pos2(grid.left(), y), vec2(grid.width(), KEY_H));
            painter.rect_filled(row, 0.0, if is_black(k) { Color32::from_rgb(36, 42, 46) } else { Color32::from_rgb(46, 54, 58) });
            painter.hline(grid.x_range(), y + KEY_H, Stroke::new(1.0, Color32::from_gray(if k % 12 == 0 { 75 } else { 40 })));
            let key = Rect::from_min_size(pos2(rect.left(), y), vec2(KB_W, KEY_H)).shrink2(vec2(0.0, 0.5));
            let resp = ui.interact(key, ui.scope_id().with(("key", k)), Sense::click());
            let fill = match (is_black(k), resp.is_pointer_button_down_on()) {
                (_, true) => Color32::from_rgb(255, 170, 90),
                (true, false) => Color32::from_gray(25),
                (false, false) => Color32::from_gray(225),
            };
            painter.rect_filled(key, 1.0, fill);
            if k % 12 == 0 {
                painter.text(key.right_center() - vec2(3.0, 0.0), Align2::RIGHT_CENTER, format!("C{}", k / 12), FontId::proportional(9.0), Color32::from_gray(60));
            }
            if resp.clicked() {
                let _ = self.tx.send(Msg::Trigger(c, (k - 60) as f32));
            }
        }
        for s in 0..=SHOWN_STEPS {
            let x = grid.left() + s as f32 * STEP_W;
            let shade = if s % STEPS as u32 == 0 { 90 } else if s % 4 == 0 { 62 } else { 44 };
            painter.vline(x, grid.y_range(), Stroke::new(1.0, Color32::from_gray(shade)));
        }

        let at = move |p: egui::Pos2| {
            let step = ((p.x - grid.left()) / STEP_W).clamp(0.0, SHOWN_STEPS as f32 - 1.0);
            let key = (KEYS - 1 - ((p.y - grid.top()) / KEY_H).floor() as i32).clamp(0, KEYS - 1);
            (step, key)
        };

        // notes
        let notes = &mut self.proj.patterns[self.proj.current].notes[c];
        let mut remove = None;
        let mut preview = None;
        for i in 0..notes.len() {
            let n = notes[i];
            let r = Rect::from_min_size(pos2(grid.left() + n.start as f32 * STEP_W, key_y(n.key)), vec2(n.len as f32 * STEP_W, KEY_H)).shrink(0.5);
            let resp = ui.interact(r, ui.scope_id().with(("note", i)), Sense::click_and_drag());
            let gid = resp.id.with("grab");
            if resp.drag_started() {
                if let Some(p) = resp.interact_pointer_pos() {
                    let (step, key) = at(p);
                    let g = if p.x > r.right() - 5.0 { Grab::Resize } else { Grab::Move { dstep: step - n.start as f32, dkey: key - n.key } };
                    ui.data_mut(|d| d.insert_temp(gid, g));
                }
            }
            if resp.dragged() {
                if let (Some(p), Some(g)) = (resp.interact_pointer_pos(), ui.data(|d| d.get_temp::<Grab>(gid))) {
                    let (step, key) = at(p);
                    let note = &mut notes[i];
                    match g {
                        Grab::Resize => note.len = ((step - note.start as f32).round() as i64).max(1) as u32,
                        Grab::Move { dstep, dkey } => {
                            note.start = (step - dstep).round().clamp(0.0, SHOWN_STEPS as f32 - 1.0) as u32;
                            let k = (key - dkey).clamp(0, KEYS - 1);
                            if k != note.key {
                                preview = Some(k);
                            }
                            note.key = k;
                        }
                    }
                    self.piano.last_len = note.len;
                }
            }
            if resp.secondary_clicked() {
                remove = Some(i);
            }
            let hover_edge = resp.hover_pos().is_some_and(|p| p.x > r.right() - 5.0);
            if hover_edge || matches!(ui.data(|d| d.get_temp::<Grab>(gid)), Some(Grab::Resize)) && resp.dragged() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            let n = notes[i];
            let r = Rect::from_min_size(pos2(grid.left() + n.start as f32 * STEP_W, key_y(n.key)), vec2(n.len as f32 * STEP_W, KEY_H)).shrink(0.5);
            painter.rect_filled(r, 2.0, Color32::from_rgb(130, 220, 120));
            painter.rect_stroke(r, 2.0, Stroke::new(1.0, Color32::from_rgb(40, 90, 40)), egui::StrokeKind::Inside);
        }
        if let Some(i) = remove {
            notes.remove(i);
        }
        if bg.clicked() {
            if let Some(p) = bg.interact_pointer_pos().filter(|p| grid.contains(*p)) {
                let (step, key) = at(p);
                notes.push(Note { key, start: step.floor() as u32, len: self.piano.last_len });
                preview = Some(key);
            }
        }
        if let Some(k) = preview {
            let _ = self.tx.send(Msg::Trigger(c, (k - 60) as f32));
        }
    }
}
