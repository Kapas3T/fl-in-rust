//! Browser panel (docked left, like FL): folder tree of WAV files. Click to preview, drag onto the
//! channel rack, a sampler or the playlist to load.
use crate::engine::{Msg, Sample};
use crate::App;
use eframe::egui::{self, RichText, Sense};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct Browser {
    roots: Vec<PathBuf>,
    cache: HashMap<PathBuf, Vec<(PathBuf, bool)>>, // dir -> (entry, is_dir), read once on first expand
}

impl Browser {
    pub fn new() -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
        let roots = [home.join("Music"), home].into_iter().filter(|p| p.is_dir()).collect();
        Browser { roots, cache: HashMap::new() }
    }

    fn list(&mut self, dir: &Path) -> Vec<(PathBuf, bool)> {
        self.cache
            .entry(dir.to_path_buf())
            .or_insert_with(|| {
                let mut v: Vec<(PathBuf, bool)> = std::fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                    .filter_map(|e| {
                        let p = e.path();
                        let is_dir = p.is_dir();
                        let wav = p.extension().is_some_and(|x| x.eq_ignore_ascii_case("wav"));
                        (is_dir || wav).then_some((p, is_dir))
                    })
                    .collect();
                v.sort_by_key(|(p, d)| (!d, p.file_name().map(|n| n.to_string_lossy().to_lowercase())));
                v
            })
            .clone()
    }
}

fn name(p: &Path) -> String {
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

impl App {
    pub(crate) fn browser_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::left("browser").resizable(true).default_size(230.0).show(ui, |ui| {
            ui.label(RichText::new("Browser").strong());
            ui.separator();
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                for root in self.browser.roots.clone() {
                    self.dir_tree(ui, &root, true);
                }
            });
        });
    }

    fn dir_tree(&mut self, ui: &mut egui::Ui, dir: &Path, open: bool) {
        egui::CollapsingHeader::new(format!("📁 {}", name(dir))).id_salt(dir).default_open(open).show(ui, |ui| {
            for (p, is_dir) in self.browser.list(dir) {
                if is_dir {
                    self.dir_tree(ui, &p, false);
                    continue;
                }
                let resp = ui.add(egui::Label::new(format!("🔊 {}", name(&p))).truncate().sense(Sense::click_and_drag()));
                resp.dnd_set_drag_payload(p.clone());
                if resp.clicked() {
                    match Sample::load(&p) {
                        Ok(s) => {
                            let _ = self.tx.send(Msg::Preview(Some(Arc::new(s))));
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                resp.on_hover_text("Click to preview · drag to the channel rack, a sampler or the playlist");
            }
        });
    }
}
