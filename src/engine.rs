//! Real-time audio engine: tempo clock, step sequencer, built-in drum voices, sampler.
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

pub const STEPS: usize = 16;
/// Channel storage is preallocated so adding channels never allocates on the audio thread.
pub const MAX_CHANNELS: usize = 256;

/// Decoded audio file, stereo frames at the file's own sample rate.
pub struct Sample {
    pub name: String,
    pub frames: Vec<[f32; 2]>,
    pub rate: f32,
}

impl Sample {
    /// shortcut: WAV only (8/16/24/32-bit int, 32-bit float); add symphonia if MP3/FLAC/OGG are wanted.
    pub fn load(path: &Path) -> Result<Sample, String> {
        let mut r = hound::WavReader::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let spec = r.spec();
        let raw: Vec<f32> = match spec.sample_format {
            hound::SampleFormat::Float => r.samples::<f32>().collect::<Result<_, _>>(),
            hound::SampleFormat::Int => {
                let scale = 1.0 / (1u64 << (spec.bits_per_sample - 1)) as f32;
                r.samples::<i32>().map(|s| s.map(|v| v as f32 * scale)).collect()
            }
        }
        .map_err(|e| format!("{}: {e}", path.display()))?;
        let nch = spec.channels.max(1) as usize;
        let frames = raw
            .chunks_exact(nch)
            .map(|f| if nch == 1 { [f[0], f[0]] } else { [f[0], f[1]] })
            .collect();
        let name = path.file_stem().map_or("Sample".into(), |s| s.to_string_lossy().into_owned());
        Ok(Sample { name, frames, rate: spec.sample_rate as f32 })
    }
}

#[derive(Clone)]
pub enum Inst {
    Kick,
    Clap,
    Hat,
    Snare,
    Sample(Arc<Sample>),
}

impl Inst {
    pub fn name(&self) -> &str {
        match self {
            Inst::Kick => "Kick",
            Inst::Clap => "Clap",
            Inst::Hat => "Hat",
            Inst::Snare => "Snare",
            Inst::Sample(s) => &s.name,
        }
    }
}

/// UI -> audio thread commands.
pub enum Msg {
    Step(usize, usize, bool),
    Volume(usize, f32),
    Bpm(f32),
    Swing(f32),
    Play(bool),
    SetInst(usize, Inst),
    AddChannel(Channel),
}

/// Pattern state shared in shape by UI and engine (each keeps its own copy).
#[derive(Clone)]
pub struct Channel {
    pub inst: Inst,
    pub steps: [bool; STEPS],
    pub vol: f32,
}

impl Channel {
    pub fn new(inst: Inst) -> Self {
        Channel { inst, steps: [false; STEPS], vol: 0.78 }
    }
}

pub fn default_channels() -> Vec<Channel> {
    let pat = |s: &[usize]| {
        let mut a = [false; STEPS];
        s.iter().for_each(|&i| a[i] = true);
        a
    };
    vec![
        Channel { inst: Inst::Kick, steps: pat(&[0, 4, 8, 12]), vol: 0.8 },
        Channel { inst: Inst::Clap, steps: pat(&[4, 12]), vol: 0.6 },
        Channel { inst: Inst::Hat, steps: pat(&[2, 6, 10, 14]), vol: 0.4 },
        Channel { inst: Inst::Snare, steps: pat(&[]), vol: 0.6 },
    ]
}

#[derive(Default)]
struct Voice {
    t: f32, // seconds since trigger
    active: bool,
    phase: f32,
    prev_noise: f32,
    pos: f64, // sampler read position, in file frames
}

pub struct Engine {
    sr: f32,
    channels: Vec<Channel>,
    voices: Vec<Voice>,
    bpm: f32,
    swing: f32,
    playing: bool,
    step: usize,
    until_next: f64, // samples until the next step fires
    rng: u32,
    rx: Receiver<Msg>,
    pub playhead: Arc<AtomicUsize>, // step index, usize::MAX when stopped
}

impl Engine {
    pub fn new(sr: f32, mut channels: Vec<Channel>, bpm: f32, rx: Receiver<Msg>) -> Self {
        channels.reserve(MAX_CHANNELS.saturating_sub(channels.len()));
        let mut voices = Vec::with_capacity(MAX_CHANNELS);
        voices.resize_with(channels.len(), Voice::default);
        Engine {
            sr,
            channels,
            voices,
            bpm,
            swing: 0.0,
            playing: false,
            step: 0,
            until_next: 0.0,
            rng: 0x1234_5678,
            rx,
            playhead: Arc::new(AtomicUsize::new(usize::MAX)),
        }
    }

    fn step_len(&self, step: usize) -> f64 {
        let base = self.sr as f64 * 60.0 / self.bpm as f64 / 4.0; // one 16th note
        // swing lengthens even steps and shortens odd ones; pairs keep the grid
        let s = self.swing as f64 / 3.0;
        if step % 2 == 0 { base * (1.0 + s) } else { base * (1.0 - s) }
    }

    fn handle_msgs(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Step(c, s, on) => self.channels[c].steps[s] = on,
                Msg::Volume(c, v) => self.channels[c].vol = v,
                Msg::Bpm(b) => self.bpm = b.clamp(10.0, 522.0),
                Msg::Swing(s) => self.swing = s.clamp(0.0, 1.0),
                Msg::Play(p) => {
                    self.playing = p;
                    self.step = 0;
                    self.until_next = 0.0;
                    if !p {
                        self.playhead.store(usize::MAX, Ordering::Relaxed);
                    }
                }
                Msg::SetInst(c, inst) => {
                    // shortcut: the replaced sample may be freed here on the audio thread; hand it back to the UI if that ever glitches
                    self.channels[c].inst = inst;
                    self.voices[c] = Voice::default();
                }
                Msg::AddChannel(ch) if self.channels.len() < MAX_CHANNELS => {
                    self.channels.push(ch);
                    self.voices.push(Voice::default());
                }
                Msg::AddChannel(_) => {}
            }
        }
    }

    fn noise(&mut self) -> f32 {
        // xorshift32
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        self.rng as f32 / u32::MAX as f32 * 2.0 - 1.0
    }

    /// Fill an interleaved buffer with `nch` channels per frame.
    pub fn process(&mut self, out: &mut [f32], nch: usize) {
        self.handle_msgs();
        let dt = 1.0 / self.sr;
        for frame in out.chunks_mut(nch) {
            if self.playing {
                if self.until_next <= 0.0 {
                    for (c, ch) in self.channels.iter().enumerate() {
                        if ch.steps[self.step] {
                            self.voices[c] = Voice { active: true, ..Voice::default() };
                        }
                    }
                    self.playhead.store(self.step, Ordering::Relaxed);
                    self.until_next += self.step_len(self.step);
                    self.step = (self.step + 1) % STEPS;
                }
                self.until_next -= 1.0;
            }
            let (mut l, mut r) = (0.0, 0.0);
            for c in 0..self.voices.len() {
                if !self.voices[c].active {
                    continue;
                }
                let n = self.noise();
                let ch = &self.channels[c];
                let v = &mut self.voices[c];
                let t = v.t;
                let s = match &ch.inst {
                    Inst::Kick => {
                        let f = 45.0 + 110.0 * (-t * 30.0).exp();
                        v.phase += f * dt;
                        (v.phase * std::f32::consts::TAU).sin() * (-t * 6.0).exp()
                    }
                    Inst::Snare => {
                        v.phase += 185.0 * dt;
                        n * 0.6 * (-t * 18.0).exp()
                            + (v.phase * std::f32::consts::TAU).sin() * 0.5 * (-t * 25.0).exp()
                    }
                    Inst::Hat => {
                        let hp = n - v.prev_noise; // crude highpass
                        v.prev_noise = n;
                        hp * 0.5 * (-t * 70.0).exp()
                    }
                    Inst::Clap => {
                        // three quick bursts, then a tail
                        let burst = (0..3).map(|k| {
                            let tk = t - k as f32 * 0.011;
                            if tk >= 0.0 { (-tk * 180.0).exp() } else { 0.0 }
                        });
                        let env = burst.fold(0.0f32, f32::max).max(0.4 * (-t * 14.0).exp() * (t > 0.022) as u8 as f32);
                        n * env
                    }
                    Inst::Sample(smp) => {
                        let i = v.pos as usize;
                        let Some(a) = smp.frames.get(i) else {
                            v.active = false;
                            continue;
                        };
                        let b = smp.frames.get(i + 1).unwrap_or(a);
                        let f = (v.pos - i as f64) as f32; // linear interpolation between frames
                        v.pos += (smp.rate / self.sr) as f64;
                        l += (a[0] + (b[0] - a[0]) * f) * ch.vol;
                        r += (a[1] + (b[1] - a[1]) * f) * ch.vol;
                        continue;
                    }
                };
                v.t += dt;
                if v.t > 1.5 {
                    v.active = false;
                }
                l += s * ch.vol;
                r += s * ch.vol;
            }
            let (l, r) = (l.tanh(), r.tanh()); // soft-clip master
            match frame {
                [m] => *m = (l + r) * 0.5,
                [fl, fr, rest @ ..] => {
                    (*fl, *fr) = (l, r);
                    rest.fill(0.0);
                }
                [] => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    fn first_sound_after(buf: &[f32], from: usize) -> Option<usize> {
        buf[from..].iter().position(|x| x.abs() > 1e-4).map(|i| i + from)
    }

    #[test]
    fn steps_fire_on_tempo_grid() {
        let (tx, rx) = channel();
        let mut chans = default_channels();
        chans.iter_mut().for_each(|c| c.steps = [false; STEPS]);
        chans[0].steps[4] = true;
        let mut e = Engine::new(48_000.0, chans, 120.0, rx);
        tx.send(Msg::Play(true)).unwrap();
        let mut buf = vec![0.0; 48_000];
        e.process(&mut buf, 1);
        // 120 BPM -> 16th = 6000 samples, step 4 starts at 24000
        assert_eq!(first_sound_after(&buf, 0), Some(24_000));
        assert_eq!(e.playhead.load(Ordering::Relaxed), 7); // 48000 samples = 8 steps
    }

    #[test]
    fn stop_silences_playhead_and_new_notes() {
        let (tx, rx) = channel();
        let mut e = Engine::new(48_000.0, default_channels(), 120.0, rx);
        tx.send(Msg::Play(false)).unwrap();
        let mut buf = vec![0.0; 4800];
        e.process(&mut buf, 2);
        assert!(buf.iter().all(|&x| x == 0.0));
        assert_eq!(e.playhead.load(Ordering::Relaxed), usize::MAX);
    }

    #[test]
    fn swing_keeps_pairs_on_grid() {
        let (_tx, rx) = channel();
        let mut e = Engine::new(48_000.0, default_channels(), 120.0, rx);
        e.swing = 0.7;
        assert!((e.step_len(0) + e.step_len(1) - 12_000.0).abs() < 1e-6);
        assert!(e.step_len(0) > e.step_len(1));
    }

    #[test]
    fn wav_loads_and_plays_resampled_on_added_channel() {
        // 16-bit mono WAV at half the engine rate: 100 frames of 0.5
        let path = std::env::temp_dir().join(format!("flrs_test_{}.wav", std::process::id()));
        let spec = hound::WavSpec { channels: 1, sample_rate: 24_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        (0..100).for_each(|_| w.write_sample(16384i16).unwrap());
        w.finalize().unwrap();
        let smp = Sample::load(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(smp.frames.len(), 100);
        assert_eq!(smp.frames[0], [0.5, 0.5]);

        let (tx, rx) = channel();
        let mut e = Engine::new(48_000.0, vec![], 120.0, rx);
        let mut ch = Channel::new(Inst::Sample(Arc::new(smp)));
        ch.vol = 1.0;
        ch.steps[0] = true;
        tx.send(Msg::AddChannel(ch)).unwrap();
        tx.send(Msg::Play(true)).unwrap();
        let mut buf = vec![0.0; 2 * 400];
        e.process(&mut buf, 2);
        let frames: Vec<&[f32]> = buf.chunks(2).collect();
        assert!((frames[0][0] - 0.5f32.tanh()).abs() < 1e-6);
        assert!((frames[199][1] - 0.5f32.tanh()).abs() < 1e-6); // 100 frames at 24k last 200 at 48k
        assert_eq!(frames[200], [0.0, 0.0]);
    }

    #[test]
    fn missing_file_is_an_error_not_a_panic() {
        assert!(Sample::load(Path::new("/nonexistent/x.wav")).is_err());
    }
}
