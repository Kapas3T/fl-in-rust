//! Project document: channels (sampler plugins), patterns, playlist, mixer. Saved as JSON (.flrs).
use crate::engine::{Params, MAX_CHANNELS, STEPS};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const MIXER_INSERTS: usize = 16;
pub const PLAYLIST_TRACKS: usize = 16;

/// A piano-roll note. Positions and lengths are in steps (16th notes); key 60 = C5, the sample's own pitch.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct Note {
    pub key: i32,
    pub start: u32,
    pub len: u32,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Pattern {
    pub name: String,
    pub steps: Vec<[bool; STEPS]>, // per channel
    pub notes: Vec<Vec<Note>>,     // per channel
}

impl Pattern {
    /// Length in bars: at least one, longer if piano-roll notes run past it.
    pub fn bars(&self) -> u32 {
        let end = self.notes.iter().flatten().map(|n| n.start + n.len).max().unwrap_or(0);
        end.div_ceil(STEPS as u32).max(1)
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum ClipKind {
    Pattern(usize),
    /// An audio clip plays a sampler channel.
    Audio(usize),
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct Clip {
    pub track: usize,
    pub bar: u32,
    pub kind: ClipKind,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct MixerTrack {
    pub name: String,
    pub vol: f32,
    pub pan: f32,
    pub mute: bool,
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Project {
    pub bpm: f32,
    pub swing: f32,
    pub metronome: bool,
    pub channels: Vec<Params>,
    pub patterns: Vec<Pattern>,
    pub current: usize,
    pub playlist: Vec<Clip>,
    pub mixer: Vec<MixerTrack>, // [0] is the master
}

impl Default for Project {
    fn default() -> Self {
        let mut p = Project { bpm: 130.0, swing: 0.0, metronome: false, channels: vec![], patterns: vec![], current: 0, playlist: vec![], mixer: vec![] };
        p.add_pattern();
        let beats: [(&str, &[usize], f32); 4] =
            [("Kick", &[0, 4, 8, 12], 0.8), ("Clap", &[4, 12], 0.6), ("Hat", &[2, 6, 10, 14], 0.4), ("Snare", &[], 0.6)];
        for (name, steps, vol) in beats {
            let c = p.add_channel(Params { source: Some(format!("builtin:{name}")), vol, ..Params::default() });
            steps.iter().for_each(|&s| p.patterns[0].steps[c][s] = true);
        }
        p.validate();
        p
    }
}

impl Project {
    /// Append a channel (and its empty steps/notes in every pattern) and return its index. Callers check MAX_CHANNELS first.
    pub fn add_channel(&mut self, params: Params) -> usize {
        assert!(self.channels.len() < MAX_CHANNELS, "caller checks the channel limit");
        self.channels.push(params);
        for pat in &mut self.patterns {
            pat.steps.push([false; STEPS]);
            pat.notes.push(vec![]);
        }
        self.channels.len() - 1
    }

    /// Append an empty pattern, make it current, and return its index.
    pub fn add_pattern(&mut self) -> usize {
        let n = self.channels.len();
        self.patterns.push(Pattern { name: format!("Pattern {}", self.patterns.len() + 1), steps: vec![[false; STEPS]; n], notes: vec![vec![]; n] });
        self.current = self.patterns.len() - 1;
        self.current
    }

    /// Repair anything a hand-edited or older file could get wrong, so indices are always valid.
    fn validate(&mut self) {
        self.bpm = if self.bpm.is_finite() { self.bpm.clamp(10.0, 522.0) } else { 130.0 };
        self.swing = self.swing.clamp(0.0, 1.0);
        self.channels.truncate(MAX_CHANNELS);
        let n = self.channels.len();
        if self.patterns.is_empty() {
            self.add_pattern();
        }
        for pat in &mut self.patterns {
            pat.steps.resize(n, [false; STEPS]);
            pat.notes.resize(n, vec![]);
            pat.notes.iter_mut().flatten().for_each(|note| {
                note.key = note.key.clamp(0, 119);
                note.len = note.len.max(1);
            });
        }
        self.current = self.current.min(self.patterns.len() - 1);
        let np = self.patterns.len();
        self.playlist.retain(|c| {
            c.track < PLAYLIST_TRACKS
                && match c.kind {
                    ClipKind::Pattern(i) => i < np,
                    ClipKind::Audio(i) => i < n,
                }
        });
        let names = std::iter::once("Master".to_string()).chain((1..=MIXER_INSERTS).map(|i| format!("Insert {i}")));
        for (i, name) in names.enumerate() {
            if i >= self.mixer.len() {
                self.mixer.push(MixerTrack { name, vol: 0.8, pan: 0.0, mute: false });
            }
        }
        self.mixer.truncate(MIXER_INSERTS + 1);
        for ch in &mut self.channels {
            ch.track = ch.track.min(MIXER_INSERTS);
            ch.pitch_range = ch.pitch_range.clamp(1.0, 48.0);
            ch.pitch = ch.pitch.clamp(-ch.pitch_range, ch.pitch_range);
            ch.st_pitch = ch.st_pitch.clamp(-12.0, 12.0);
            ch.mul = ch.mul.clamp(0.25, 4.0);
            ch.formant = ch.formant.clamp(-12.0, 12.0);
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("project always serializes")
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        // write then rename, so a failed save never destroys the previous file
        let tmp = path.with_extension("flrs.tmp");
        std::fs::write(&tmp, self.to_json()).and_then(|_| std::fs::rename(&tmp, path)).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn load(path: &Path) -> Result<Project, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut p: Project = serde_json::from_str(&text).map_err(|e| format!("{}: not a valid project ({e})", path.display()))?;
        p.validate();
        Ok(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_load_round_trip() {
        let mut p = Project::default();
        let c = p.add_channel(Params { source: Some("/x/y.wav".into()), pitch: 1.5, ..Params::default() });
        let pat = p.add_pattern();
        p.patterns[pat].steps[c][3] = true;
        p.patterns[pat].notes[c].push(Note { key: 64, start: 20, len: 4 });
        p.playlist.push(Clip { track: 2, bar: 5, kind: ClipKind::Pattern(pat) });
        p.playlist.push(Clip { track: 3, bar: 0, kind: ClipKind::Audio(c) });
        let path = std::env::temp_dir().join(format!("flrs_proj_{}.flrs", std::process::id()));
        p.save(&path).unwrap();
        let q = Project::load(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(p, q);
        assert_eq!(q.patterns[pat].bars(), 2); // note ends at step 24
    }

    #[test]
    fn load_repairs_bad_indices() {
        let json = r#"{"channels":[{"vol":0.5}],"patterns":[{"name":"P","steps":[],"notes":[]}],"current":7,
            "playlist":[{"track":0,"bar":0,"kind":{"Pattern":3}},{"track":99,"bar":0,"kind":{"Audio":0}},{"track":1,"bar":2,"kind":{"Audio":0}}]}"#;
        let path = std::env::temp_dir().join(format!("flrs_bad_{}.flrs", std::process::id()));
        std::fs::write(&path, json).unwrap();
        let p = Project::load(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(p.current, 0);
        assert_eq!(p.patterns[0].steps.len(), 1);
        assert_eq!(p.playlist, vec![Clip { track: 1, bar: 2, kind: ClipKind::Audio(0) }]);
        assert_eq!(p.mixer.len(), MIXER_INSERTS + 1);
        assert_eq!(p.channels[0].mul, 1.0); // missing fields take defaults
    }

    #[test]
    fn garbage_file_is_an_error() {
        let path = std::env::temp_dir().join(format!("flrs_garbage_{}.flrs", std::process::id()));
        std::fs::write(&path, "not json").unwrap();
        assert!(Project::load(&path).is_err());
        std::fs::remove_file(&path).unwrap();
    }
}
