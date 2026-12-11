//! Real-time audio engine: tempo clock, step sequencer, sampler voices, metronome, master meter.
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;

pub const STEPS: usize = 16;
/// Channel storage is preallocated so adding channels never allocates on the audio thread.
pub const MAX_CHANNELS: usize = 256;
const PEAK_BUCKETS: usize = 2048;

/// Decoded audio, stereo frames at the file's own sample rate.
pub struct Sample {
    pub name: String,
    pub frames: Vec<[f32; 2]>,
    pub rate: f32,
    /// (min, max) of the mono mix per bucket, for drawing the waveform without scanning every frame.
    pub peaks: Vec<[f32; 2]>,
}

impl Sample {
    pub fn from_frames(name: String, frames: Vec<[f32; 2]>, rate: f32) -> Sample {
        let per = frames.len().div_ceil(PEAK_BUCKETS).max(1);
        let peaks = frames
            .chunks(per)
            .map(|c| {
                c.iter().fold([f32::MAX, f32::MIN], |[lo, hi], f| {
                    let m = (f[0] + f[1]) * 0.5;
                    [lo.min(m), hi.max(m)]
                })
            })
            .collect();
        Sample { name, frames, rate, peaks }
    }

    pub fn secs(&self) -> f32 {
        self.frames.len() as f32 / self.rate
    }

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
        Ok(Sample::from_frames(name, frames, spec.sample_rate as f32))
    }

    /// Load from a project source: a file path, or "builtin:<Name>" for a generated drum.
    pub fn from_source(src: &str) -> Result<Arc<Sample>, String> {
        match src.strip_prefix("builtin:") {
            Some(name) => builtin_drums().into_iter().find(|s| s.name == name).ok_or(format!("unknown built-in sound {name}")),
            None => Sample::load(Path::new(src)).map(Arc::new),
        }
    }
}

/// Built-in one-shots so a fresh project makes sound with no sample files.
pub fn builtin_drums() -> [Arc<Sample>; 4] {
    const SR: f32 = 44_100.0;
    const DT: f32 = 1.0 / SR;
    let render = |name: &str, secs: f32, mut f: Box<dyn FnMut(f32) -> f32 + '_>| {
        let frames = (0..(secs * SR) as usize)
            .map(|i| {
                let s = f(i as f32 * DT);
                [s, s]
            })
            .collect();
        Arc::new(Sample::from_frames(name.into(), frames, SR))
    };
    let mut rng = 0x1234_5678u32;
    let mut noise = move || {
        rng ^= rng << 13;
        rng ^= rng >> 17;
        rng ^= rng << 5;
        rng as f32 / u32::MAX as f32 * 2.0 - 1.0
    };
    let tau = std::f32::consts::TAU;
    let mut ph = 0.0;
    let kick = render("Kick", 1.2, Box::new(|t| {
        ph += (45.0 + 110.0 * (-t * 30.0).exp()) * DT;
        (ph * tau).sin() * (-t * 6.0).exp()
    }));
    let clap = render("Clap", 0.5, Box::new(|t| {
        // three quick bursts, then a tail
        let burst = (0..3).map(|k| t - k as f32 * 0.011).filter(|&tk| tk >= 0.0).map(|tk| (-tk * 180.0).exp());
        let tail = if t > 0.022 { 0.4 * (-t * 14.0).exp() } else { 0.0 };
        noise() * burst.fold(tail, f32::max)
    }));
    let mut prev = 0.0;
    let hat = render("Hat", 0.15, Box::new(|t| {
        let n = noise();
        let hp = n - prev; // crude highpass
        prev = n;
        hp * 0.5 * (-t * 70.0).exp()
    }));
    let mut ph = 0.0;
    let snare = render("Snare", 0.4, Box::new(|t| {
        ph += 185.0 * DT;
        noise() * 0.6 * (-t * 18.0).exp() + (ph * tau).sin() * 0.5 * (-t * 25.0).exp()
    }));
    [kick, clap, hat, snare]
}

/// Resampling quality used when the sample is played at a different rate.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum Interp {
    None,
    Linear,
    Hermite,
}

impl Interp {
    pub const ALL: [Interp; 3] = [Interp::None, Interp::Linear, Interp::Hermite];
    pub fn name(self) -> &'static str {
        match self {
            Interp::None => "None",
            Interp::Linear => "Linear",
            Interp::Hermite => "4-point Hermite",
        }
    }
}

/// How the sampler's time-stretching PITCH and MUL are applied.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub enum StretchMode {
    /// Speed change: pitch and length move together (live, no rendering).
    Resample,
    /// Pitch and length independent; formants move with the pitch.
    Stretch,
    /// Like Stretch, but formants are kept and can be shifted with the FORMANT knob.
    StretchPro,
}

impl StretchMode {
    pub const ALL: [StretchMode; 3] = [StretchMode::Resample, StretchMode::Stretch, StretchMode::StretchPro];
    pub fn name(self) -> &'static str {
        match self {
            StretchMode::Resample => "Resample",
            StretchMode::Stretch => "Stretch",
            StretchMode::StretchPro => "Stretch pro",
        }
    }
}

/// Sampler plugin settings: everything the project file stores for a channel.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Params {
    pub source: Option<String>, // file path or "builtin:<Name>"
    pub vol: f32,
    pub pan: f32,         // -1 left .. 1 right
    pub pitch: f32,       // header pitch knob, semitones, always resamples live
    pub pitch_range: f32, // header pitch knob range, ± semitones
    pub track: usize,     // mixer insert (0 = master)
    pub start: f32,       // trim, fraction of the sample
    pub end: f32,
    pub reverse: bool,
    pub invert: bool, // polarity
    pub interp: Interp,
    pub mode: StretchMode,
    pub st_pitch: f32, // time-stretching pitch, semitones
    pub mul: f32,      // time-stretching length multiplier
    pub formant: f32,  // semitones, Stretch pro only
}

impl Default for Params {
    fn default() -> Self {
        Params {
            source: None,
            vol: 0.78,
            pan: 0.0,
            pitch: 0.0,
            pitch_range: 2.0,
            track: 0,
            start: 0.0,
            end: 1.0,
            reverse: false,
            invert: false,
            interp: Interp::Hermite,
            mode: StretchMode::Resample,
            st_pitch: 0.0,
            mul: 1.0,
            formant: 0.0,
        }
    }
}

/// Settings that require re-rendering the stretched sample.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct StretchKey {
    pub mode: StretchMode,
    pub pitch: f32,
    pub mul: f32,
    pub formant: f32,
}

impl Params {
    pub fn stretch_key(&self) -> Option<StretchKey> {
        (self.mode != StretchMode::Resample).then_some(StretchKey { mode: self.mode, pitch: self.st_pitch, mul: self.mul, formant: self.formant })
    }

    /// Playback speed relative to the sample's own rate.
    pub fn speed(&self) -> f64 {
        let st = self.pitch + if self.mode == StretchMode::Resample { self.st_pitch } else { 0.0 };
        let mul = if self.mode == StretchMode::Resample { self.mul.max(0.01) } else { 1.0 };
        2f64.powf(st as f64 / 12.0) / mul as f64
    }

    /// Trimmed frame range [s0, s1), never empty for a non-empty sample.
    pub fn region(&self, n: usize) -> (usize, usize) {
        let s0 = ((self.start.clamp(0.0, 1.0) * n as f32) as usize).min(n.saturating_sub(1));
        let s1 = ((self.end.clamp(0.0, 1.0) * n as f32) as usize).clamp(s0 + 1, n.max(1));
        (s0, s1)
    }
}

/// Read a fractional position, clamping neighbours to the slice edges.
fn read(frames: &[[f32; 2]], x: f64, mode: Interp) -> [f32; 2] {
    let n = frames.len() as isize;
    let i = x.floor() as isize;
    let f = (x - i as f64) as f32;
    let at = |k: isize| frames[k.clamp(0, n - 1) as usize];
    match mode {
        Interp::None => at(i),
        Interp::Linear => {
            let (a, b) = (at(i), at(i + 1));
            [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f]
        }
        Interp::Hermite => {
            let (xm, x0, x1, x2) = (at(i - 1), at(i), at(i + 1), at(i + 2));
            let h = |k: usize| {
                let c1 = 0.5 * (x1[k] - xm[k]);
                let c2 = xm[k] - 2.5 * x0[k] + 2.0 * x1[k] - 0.5 * x2[k];
                let c3 = 0.5 * (x2[k] - xm[k]) + 1.5 * (x0[k] - x1[k]);
                ((c3 * f + c2) * f + c1) * f + x0[k]
            };
            [h(0), h(1)]
        }
    }
}

/// UI -> audio thread commands.
pub enum Msg {
    Bpm(f32),
    Swing(f32),
    /// Start or resume from the current position.
    Play,
    /// Stop, keeping the position.
    Pause,
    /// Stop and rewind.
    Stop,
    /// Replace channel `i`, or append when `i` == channel count.
    Channel(usize, Channel),
    /// Drop channels from index `n` on.
    Truncate(usize),
    /// Play channel `i` once now, transposed by the given semitones.
    Trigger(usize, f32),
    Metronome(bool),
    MasterVol(f32),
    /// Browser preview: play this sample once (None stops it).
    Preview(Option<Arc<Sample>>),
}

/// What the engine needs to play one channel: plugin settings, the sound to play, and the current pattern's steps.
#[derive(Clone)]
pub struct Channel {
    pub p: Params,
    pub sample: Option<Arc<Sample>>,
    pub steps: [bool; STEPS],
}

#[derive(Default)]
struct Voice {
    active: bool,
    pos: f64, // frames played since trigger, in sample frames
    transpose: f64,
}

/// Engine -> UI state, read lock-free.
#[derive(Default)]
pub struct Shared {
    pub playhead: AtomicUsize, // step index, usize::MAX when stopped
    peak: [AtomicU32; 2],      // f32 bits; max |sample| since the UI last read it
}

impl Shared {
    /// Peak level (L, R) since the last call.
    pub fn take_peaks(&self) -> [f32; 2] {
        self.peak.each_ref().map(|p| f32::from_bits(p.swap(0, Ordering::Relaxed)))
    }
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
    metronome: bool,
    click_t: f32, // seconds since the last metronome click
    click_hz: f32,
    master: f32,
    preview: Option<(Arc<Sample>, f64)>,
    rx: Receiver<Msg>,
    pub shared: Arc<Shared>,
}

impl Engine {
    pub fn new(sr: f32, mut channels: Vec<Channel>, bpm: f32, rx: Receiver<Msg>) -> Self {
        channels.truncate(MAX_CHANNELS);
        channels.reserve(MAX_CHANNELS - channels.len());
        let mut voices = Vec::with_capacity(MAX_CHANNELS);
        voices.resize_with(channels.len(), Voice::default);
        let shared = Arc::new(Shared::default());
        shared.playhead.store(usize::MAX, Ordering::Relaxed);
        Engine {
            sr,
            channels,
            voices,
            bpm,
            swing: 0.0,
            playing: false,
            step: 0,
            until_next: 0.0,
            metronome: false,
            click_t: 1.0,
            click_hz: 1000.0,
            master: 0.8,
            preview: None,
            rx,
            shared,
        }
    }

    fn step_len(&self, step: usize) -> f64 {
        let base = self.sr as f64 * 60.0 / self.bpm as f64 / 4.0; // one 16th note
        // swing lengthens even steps and shortens odd ones; pairs keep the grid
        let s = self.swing as f64 / 3.0;
        if step % 2 == 0 { base * (1.0 + s) } else { base * (1.0 - s) }
    }

    // shortcut: messages that replace channels/samples may free memory here on the audio thread; hand old data back to the UI if that ever glitches
    fn handle_msgs(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Bpm(b) => self.bpm = b.clamp(10.0, 522.0),
                Msg::Swing(s) => self.swing = s.clamp(0.0, 1.0),
                Msg::Play => self.playing = true,
                Msg::Pause => self.playing = false,
                Msg::Stop => {
                    self.playing = false;
                    self.step = 0;
                    self.until_next = 0.0;
                    self.shared.playhead.store(usize::MAX, Ordering::Relaxed);
                }
                Msg::Channel(c, ch) if c < self.channels.len() => {
                    let same = match (&ch.sample, &self.channels[c].sample) {
                        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                        (a, b) => a.is_none() && b.is_none(),
                    };
                    if !same {
                        self.voices[c] = Voice::default(); // new sound: stop the old one
                    }
                    self.channels[c] = ch;
                }
                Msg::Channel(c, ch) if c == self.channels.len() && c < MAX_CHANNELS => {
                    self.channels.push(ch);
                    self.voices.push(Voice::default());
                }
                Msg::Channel(..) => {}
                Msg::Truncate(n) => {
                    self.channels.truncate(n);
                    self.voices.truncate(n);
                }
                Msg::Trigger(c, st) if c < self.voices.len() => {
                    self.voices[c] = Voice { active: true, pos: 0.0, transpose: 2f64.powf(st as f64 / 12.0) }
                }
                Msg::Trigger(..) => {}
                Msg::Metronome(on) => self.metronome = on,
                Msg::MasterVol(v) => self.master = v.clamp(0.0, 2.0),
                Msg::Preview(s) => self.preview = s.map(|s| (s, 0.0)),
            }
        }
    }

    /// Fill an interleaved buffer with `nch` channels per frame.
    pub fn process(&mut self, out: &mut [f32], nch: usize) {
        self.handle_msgs();
        let mut peak = [0.0f32; 2];
        for frame in out.chunks_mut(nch) {
            if self.playing {
                if self.until_next <= 0.0 {
                    for (c, ch) in self.channels.iter().enumerate() {
                        if ch.steps[self.step] {
                            self.voices[c] = Voice { active: true, pos: 0.0, transpose: 1.0 };
                        }
                    }
                    if self.step % 4 == 0 {
                        self.click_t = 0.0;
                        self.click_hz = if self.step == 0 { 1600.0 } else { 1000.0 }; // accent the bar
                    }
                    self.shared.playhead.store(self.step, Ordering::Relaxed);
                    self.until_next += self.step_len(self.step);
                    self.step = (self.step + 1) % STEPS;
                }
                self.until_next -= 1.0;
            }
            let (mut l, mut r) = (0.0, 0.0);
            for (v, ch) in self.voices.iter_mut().zip(&self.channels) {
                if !v.active {
                    continue;
                }
                let Some(smp) = ch.sample.as_ref().filter(|s| !s.frames.is_empty()) else {
                    v.active = false;
                    continue;
                };
                let p = &ch.p;
                let (s0, s1) = p.region(smp.frames.len());
                if v.pos >= (s1 - s0) as f64 {
                    v.active = false;
                    continue;
                }
                let x = if p.reverse { (s1 - s0) as f64 - 1.0 - v.pos } else { v.pos };
                let [a, b] = read(&smp.frames[s0..s1], x, p.interp);
                v.pos += (smp.rate / self.sr) as f64 * p.speed() * v.transpose;
                let g = if p.invert { -p.vol } else { p.vol };
                l += a * g * (1.0 - p.pan).min(1.0);
                r += b * g * (1.0 + p.pan).min(1.0);
            }
            if let Some((smp, pos)) = &mut self.preview {
                match smp.frames.get(*pos as usize) {
                    Some(f) => {
                        l += f[0] * 0.8;
                        r += f[1] * 0.8;
                        *pos += (smp.rate / self.sr) as f64;
                    }
                    None => self.preview = None,
                }
            }
            if self.metronome && self.click_t < 0.05 {
                let c = (std::f32::consts::TAU * self.click_hz * self.click_t).sin() * (-self.click_t * 80.0).exp() * 0.4;
                l += c;
                r += c;
            }
            self.click_t += 1.0 / self.sr;
            let (l, r) = ((l * self.master).tanh(), (r * self.master).tanh()); // soft-clip master
            peak = [peak[0].max(l.abs()), peak[1].max(r.abs())];
            match frame {
                [m] => *m = (l + r) * 0.5,
                [fl, fr, rest @ ..] => {
                    (*fl, *fr) = (l, r);
                    rest.fill(0.0);
                }
                [] => {}
            }
        }
        // positive f32 bit patterns order like the floats, so fetch_max works on the bits
        for (a, p) in self.shared.peak.iter().zip(peak) {
            a.fetch_max(p.to_bits(), Ordering::Relaxed);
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

    fn drums() -> Vec<Channel> {
        builtin_drums().into_iter().map(|s| Channel { p: Params { vol: 1.0, ..Params::default() }, sample: Some(s), steps: [false; STEPS] }).collect()
    }

    fn engine(chans: Vec<Channel>) -> (Engine, std::sync::mpsc::Sender<Msg>) {
        let (tx, rx) = channel();
        let mut e = Engine::new(48_000.0, chans, 120.0, rx);
        e.master = 1.0;
        (e, tx)
    }

    #[test]
    fn steps_fire_on_tempo_grid() {
        let mut chans = drums();
        chans[0].steps[4] = true;
        let (mut e, tx) = engine(chans);
        tx.send(Msg::Play).unwrap();
        let mut buf = vec![0.0; 48_000];
        e.process(&mut buf, 1);
        // 120 BPM -> 16th = 6000 samples, step 4 starts at 24000
        assert_eq!(first_sound_after(&buf, 0), Some(24_000));
        assert_eq!(e.shared.playhead.load(Ordering::Relaxed), 7); // 48000 samples = 8 steps
    }

    #[test]
    fn pause_keeps_position_and_stop_rewinds() {
        let (mut e, tx) = engine(drums());
        tx.send(Msg::Play).unwrap();
        let mut buf = vec![0.0; 6000 * 3 + 10];
        e.process(&mut buf, 1);
        tx.send(Msg::Pause).unwrap();
        e.process(&mut buf, 1);
        assert_eq!(e.shared.playhead.load(Ordering::Relaxed), 3);
        tx.send(Msg::Play).unwrap();
        e.process(&mut buf[..6000], 1);
        assert_eq!(e.shared.playhead.load(Ordering::Relaxed), 4);
        tx.send(Msg::Stop).unwrap();
        e.process(&mut buf, 1);
        assert_eq!(e.shared.playhead.load(Ordering::Relaxed), usize::MAX);
        assert_eq!(e.step, 0);
    }

    #[test]
    fn stopped_engine_is_silent_and_metronome_clicks_on_beats() {
        let (mut e, tx) = engine(drums());
        let mut buf = vec![0.0; 4800];
        e.process(&mut buf, 2);
        assert!(buf.iter().all(|&x| x == 0.0));
        tx.send(Msg::Metronome(true)).unwrap();
        tx.send(Msg::Play).unwrap();
        let mut buf = vec![0.0; 30_000];
        e.process(&mut buf, 1);
        assert!(buf[1..100].iter().any(|x| x.abs() > 0.05)); // beat 1
        assert!(buf[10_000..20_000].iter().all(|x| x.abs() < 1e-3)); // between beats
        assert!(buf[24_001..24_100].iter().any(|x| x.abs() > 0.05)); // beat 2
    }

    #[test]
    fn swing_keeps_pairs_on_grid() {
        let (mut e, _tx) = engine(drums());
        e.swing = 0.7;
        assert!((e.step_len(0) + e.step_len(1) - 12_000.0).abs() < 1e-6);
        assert!(e.step_len(0) > e.step_len(1));
    }

    /// Play channel `ch` once (via preview trigger) and return the left channel.
    fn play_once(ch: Channel, frames: usize) -> Vec<f32> {
        let (mut e, tx) = engine(vec![]);
        tx.send(Msg::Channel(0, ch)).unwrap();
        tx.send(Msg::Trigger(0, 0.0)).unwrap();
        let mut buf = vec![0.0; 2 * frames];
        e.process(&mut buf, 2);
        buf.chunks(2).map(|f| f[0]).collect()
    }

    fn ramp(p: Params) -> Channel {
        // 0.0, 0.01, 0.02 ... at the engine rate, so frame k plays value k/100 (pre-tanh)
        let frames = (0..100).map(|k| [k as f32 / 100.0; 2]).collect();
        Channel { p: Params { vol: 1.0, interp: Interp::None, ..p }, sample: Some(Arc::new(Sample::from_frames("r".into(), frames, 48_000.0))), steps: [false; STEPS] }
    }

    #[test]
    fn wav_loads_and_plays_resampled() {
        // 16-bit mono WAV at half the engine rate: 100 frames of 0.5
        let path = std::env::temp_dir().join(format!("flrs_test_{}.wav", std::process::id()));
        let spec = hound::WavSpec { channels: 1, sample_rate: 24_000, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        (0..100).for_each(|_| w.write_sample(16384i16).unwrap());
        w.finalize().unwrap();
        let smp = Sample::from_source(path.to_str().unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(smp.frames.len(), 100);
        assert_eq!(smp.frames[0], [0.5, 0.5]);

        for interp in Interp::ALL {
            let ch = Channel { p: Params { vol: 1.0, interp, ..Params::default() }, sample: Some(smp.clone()), steps: [false; STEPS] };
            let out = play_once(ch, 400);
            let want = 0.5f32.tanh();
            assert!((out[0] - want).abs() < 1e-6, "{interp:?}");
            assert!((out[199] - want).abs() < 1e-6, "{interp:?}"); // 100 frames at 24k last 200 at 48k
            assert_eq!(out[200], 0.0, "{interp:?}");
        }
    }

    #[test]
    fn trim_reverse_polarity_pitch_and_resample_mul() {
        let t = |x: f32| x.tanh();
        let out = play_once(ramp(Params { start: 0.2, end: 0.4, ..Params::default() }), 50);
        assert_eq!((out[0], out[19], out[20]), (t(0.2), t(0.39), 0.0));
        let out = play_once(ramp(Params { start: 0.2, end: 0.4, reverse: true, ..Params::default() }), 50);
        assert_eq!((out[0], out[19], out[20]), (t(0.39), t(0.2), 0.0));
        let out = play_once(ramp(Params { invert: true, ..Params::default() }), 10);
        assert_eq!(out[5], t(-0.05));
        // +12 semitones plays twice as fast: 100 frames in 50
        let out = play_once(ramp(Params { pitch: 12.0, ..Params::default() }), 60);
        assert_eq!((out[1], out[49], out[50]), (t(0.02), t(0.98), 0.0));
        // resample mode: MUL 2 plays at half speed
        let out = play_once(ramp(Params { mul: 2.0, ..Params::default() }), 210);
        assert_eq!((out[2], out[199], out[200]), (t(0.01), t(0.99), 0.0));
        // stretch modes don't resample live: the rendered sample already carries pitch/length
        let out = play_once(ramp(Params { mode: StretchMode::Stretch, st_pitch: 12.0, mul: 2.0, ..Params::default() }), 110);
        assert_eq!((out[99], out[100]), (t(0.99), 0.0));
    }

    #[test]
    fn pan_and_master_meter() {
        let (mut e, tx) = engine(vec![]);
        tx.send(Msg::Channel(0, ramp(Params { pan: -1.0, ..Params::default() }))).unwrap();
        tx.send(Msg::Trigger(0, 0.0)).unwrap();
        let mut buf = vec![0.0; 2 * 100];
        e.process(&mut buf, 2);
        assert!(buf[2] > 0.0 && buf[3] == 0.0);
        let [pl, pr] = e.shared.take_peaks();
        assert!((pl - 0.99f32.tanh()).abs() < 1e-6 && pr == 0.0);
        assert_eq!(e.shared.take_peaks(), [0.0, 0.0]); // reading resets
    }

    #[test]
    fn hermite_passes_through_points_and_region_is_never_empty() {
        let f: Vec<[f32; 2]> = [0.0, 1.0, 0.0, -1.0].iter().map(|&v| [v, v]).collect();
        assert_eq!(read(&f, 1.0, Interp::Hermite), [1.0, 1.0]);
        assert_eq!(read(&f, 1.5, Interp::Linear), [0.5, 0.5]);
        let p = Params { start: 0.9, end: 0.1, ..Params::default() };
        assert_eq!(p.region(10), (9, 10));
    }

    #[test]
    fn sources_resolve_or_error() {
        assert_eq!(Sample::from_source("builtin:Hat").unwrap().name, "Hat");
        assert!(Sample::from_source("builtin:Nope").is_err());
        assert!(Sample::from_source("/nonexistent/x.wav").is_err());
    }
}
