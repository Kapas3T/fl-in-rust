//! Playlist window: tracks × bars. Click to place the current pattern, drag clips to move, right-click to delete.
//! Dropping a WAV here makes a sampler channel and an audio clip, like FL.
use crate::project::{Clip, ClipKind, PLAYLIST_TRACKS};
use crate::sampler::draw_peaks;
use crate::{App, Target};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke};

const BAR_W: f32 = 64.0;
const TRACK_H: f32 = 40.0;
const HEAD_W: f32 = 90.0;
const RULER_H: f32 = 18.0;
const BARS: u32 = 128;

impl App {
    pub(crate) fn playlist_window(&mut self, ctx: &egui::Context) {
        let mut open = true;
        egui::Window::new("Playlist – Arrangement")
            .id(egui::Id::unique("playlist"))
            .open(&mut open)
            .default_pos([300.0, 120.0])
            .default_size([820.0, 440.0])
            .show(ctx, |ui| {
                egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| self.playlist_ui(ui));
            });
        self.win.playlist = open;
    }

    /// Clip length in bars (fractional for audio clips).
    fn clip_bars(&self, kind: ClipKind) -> f32 {
        match kind {
            ClipKind::Pattern(i) => self.proj.patterns[i].bars() as f32,
            ClipKind::Audio(c) => {
                let p = &self.proj.channels[c];
                let secs = self.playable(c).map_or(1.0, |s| s.secs()) * (p.end - p.start) / p.speed() as f32;
                (secs * self.proj.bpm / 240.0).max(0.25) // 4 beats per bar
            }
        }
    }

    fn playlist_ui(&mut self, ui: &mut egui::Ui) {
        let size = vec2(HEAD_W + BARS as f32 * BAR_W, RULER_H + PLAYLIST_TRACKS as f32 * TRACK_H);
        let (rect, bg) = ui.allocate_exact_size(size, Sense::click());
        let grid = Rect::from_min_max(rect.min + vec2(HEAD_W, RULER_H), rect.max);
        let cell = move |p: Pos2| {
            let t = ((p.y - grid.top()) / TRACK_H).floor().clamp(0.0, PLAYLIST_TRACKS as f32 - 1.0) as usize;
            let b = ((p.x - grid.left()) / BAR_W).floor().clamp(0.0, BARS as f32 - 1.0) as u32;
            (t, b)
        };
        let painter = ui.painter().clone();
        painter.rect_filled(rect, 0.0, Color32::from_rgb(34, 40, 44));
        for t in 0..PLAYLIST_TRACKS {
            let y = grid.top() + t as f32 * TRACK_H;
            let row = Rect::from_min_size(pos2(grid.left(), y), vec2(grid.width(), TRACK_H));
            if t % 2 == 1 {
                painter.rect_filled(row, 0.0, Color32::from_rgb(38, 45, 50));
            }
            let head = Rect::from_min_size(pos2(rect.left(), y), vec2(HEAD_W, TRACK_H)).shrink(1.0);
            painter.rect_filled(head, 2.0, Color32::from_gray(48));
            painter.text(head.left_center() + vec2(6.0, 0.0), Align2::LEFT_CENTER, format!("Track {}", t + 1), FontId::proportional(12.0), Color32::from_gray(200));
        }
        for b in 0..=BARS * 4 {
            let x = grid.left() + b as f32 * BAR_W / 4.0;
            let bar = b % 4 == 0;
            painter.vline(x, grid.y_range(), Stroke::new(1.0, Color32::from_gray(if bar { 70 } else { 50 })));
            if bar && b < BARS * 4 {
                painter.text(pos2(x + 3.0, rect.top() + 2.0), Align2::LEFT_TOP, format!("{}", b / 4 + 1), FontId::proportional(11.0), Color32::from_gray(170));
            }
        }

        // clips (drawn and interacted after the background, so they win the clicks)
        let mut remove = None;
        for i in 0..self.proj.playlist.len() {
            let clip = self.proj.playlist[i];
            let len = self.clip_bars(clip.kind);
            let r = Rect::from_min_size(grid.min + vec2(clip.bar as f32 * BAR_W, clip.track as f32 * TRACK_H), vec2(len * BAR_W, TRACK_H)).shrink(1.0);
            let resp = ui.interact(r, ui.scope_id().with(("clip", i)), Sense::click_and_drag());
            let grab = resp.id.with("grab");
            if resp.drag_started() {
                if let Some(p) = resp.interact_pointer_pos() {
                    ui.data_mut(|d| d.insert_temp(grab, p - r.min));
                }
            }
            if resp.dragged() {
                if let (Some(p), Some(off)) = (resp.interact_pointer_pos(), ui.data(|d| d.get_temp::<egui::Vec2>(grab))) {
                    let (t, b) = cell(p - off + vec2(BAR_W * 0.5, TRACK_H * 0.5));
                    self.proj.playlist[i].track = t;
                    self.proj.playlist[i].bar = b;
                }
            }
            if resp.secondary_clicked() {
                remove = Some(i);
            }
            let (fill, label) = match clip.kind {
                ClipKind::Pattern(p) => (Color32::from_rgb(70, 110, 150), self.proj.patterns[p].name.clone()),
                ClipKind::Audio(c) => (Color32::from_rgb(60, 120, 90), self.playable(c).map_or("(empty)".into(), |s| s.name.clone())),
            };
            painter.rect_filled(r, 3.0, fill);
            painter.rect_stroke(r, 3.0, Stroke::new(1.0, fill.gamma_multiply(1.6)), egui::StrokeKind::Inside);
            if let ClipKind::Audio(c) = clip.kind {
                if let Some(s) = self.playable(c) {
                    let p = &self.proj.channels[c];
                    let wave = Rect::from_min_max(r.min + vec2(0.0, 14.0), r.max);
                    draw_peaks(&painter.with_clip_rect(r.intersect(ui.clip_rect())), wave, &s.peaks, p.reverse, p.invert, Color32::from_rgb(200, 240, 200));
                }
            }
            painter.with_clip_rect(r.intersect(ui.clip_rect())).text(r.min + vec2(4.0, 2.0), Align2::LEFT_TOP, label, FontId::proportional(11.0), Color32::WHITE);
            resp.on_hover_text("Drag to move · right-click to delete");
        }
        if let Some(i) = remove {
            self.proj.playlist.remove(i);
        }

        // click on empty space: place the current pattern there (FL's default "paint" behaviour)
        if bg.clicked() {
            if let Some(p) = bg.interact_pointer_pos().filter(|p| grid.contains(*p)) {
                let (track, bar) = cell(p);
                let taken = self.proj.playlist.iter().any(|c| c.track == track && (c.bar as f32..c.bar as f32 + self.clip_bars(c.kind)).contains(&(bar as f32)));
                if !taken {
                    self.proj.playlist.push(Clip { track, bar, kind: ClipKind::Pattern(self.proj.current) });
                }
            }
        }
        let (ctx, layer) = (ui.ctx().clone(), ui.layer_id());
        self.claim(&ctx, grid.intersect(ui.clip_rect()), layer, |p| {
            let (track, bar) = cell(p);
            Target::Clip { track, bar }
        });
    }
}
