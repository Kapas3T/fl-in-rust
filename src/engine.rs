//! Real-time audio engine: tempo clock, step sequencer, sampler channels.
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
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
}

/// Built-in one-shots so a fresh project makes sound with no sample files.
fn builtin_drums() -> [Arc<Sample>; 4] {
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
#[derive(Clone, Copy, PartialEq, Debug)]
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
    Play(bool),
    /// Replace channel `i`, or append when `i` == channel count.
    Channel(usize, Channel),
    /// Preview: play channel `i` once now.
    Trigger(usize),
}

/// A sampler channel. The UI and the engine each keep a copy; the UI sends the whole channel on every edit.
#[derive(Clone)]
pub struct Channel {
    pub sample: Option<Arc<Sample>>,
    pub steps: [bool; STEPS],
    pub vol: f32,
    pub pan: f32,   // -1 left .. 1 right
    pub pitch: f32, // semitones
    pub start: f32, // trim, fraction of the sample
    pub end: f32,
    pub reverse: bool,
    pub invert: bool, // polarity
    pub interp: Interp,
}

impl Channel {
    pub fn new(sample: Option<Arc<Sample>>) -> Self {
        Channel {
            sample,
            steps: [false; STEPS],
            vol: 0.78,
            pan: 0.0,
            pitch: 0.0,
            start: 0.0,
            end: 1.0,
            reverse: false,
            invert: false,
            interp: Interp::Hermite,
        }
    }

    pub fn name(&self) -> &str {
        self.sample.as_ref().map_or("Sampler", |s| &s.name)
    }

    /// Trimmed frame range [s0, s1), never empty for a non-empty sample.
    pub fn region(&self, n: usize) -> (usize, usize) {
        let s0 = ((self.start.clamp(0.0, 1.0) * n as f32) as usize).min(n.saturating_sub(1));
        let s1 = ((self.end.clamp(0.0, 1.0) * n as f32) as usize).clamp(s0 + 1, n.max(1));
        (s0, s1)
    }
}

pub fn default_channels() -> Vec<Channel> {
    let pats: [&[usize]; 4] = [&[0, 4, 8, 12], &[4, 12], &[2, 6, 10, 14], &[]];
    let vols = [0.8, 0.6, 0.4, 0.6];
    builtin_drums()
        .into_iter()
        .zip(pats)
        .zip(vols)
        .map(|((s, p), vol)| {
            let mut ch = Channel { vol, ..Channel::new(Some(s)) };
            p.iter().for_each(|&i| ch.steps[i] = true);
            ch
        })
        .collect()
}

#[derive(Default)]
struct Voice {
    active: bool,
    pos: f64, // frames played since trigger, in sample frames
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
                Msg::Channel(c, ch) if c < self.channels.len() => {
                    let same = match (&ch.sample, &self.channels[c].sample) {
                        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                        (a, b) => a.is_none() && b.is_none(),
                    };
                    if !same {
                        self.voices[c] = Voice::default(); // new sound: stop the old one
                    }
                    // shortcut: a replaced sample may be freed here on the audio thread; hand it back to the UI if that ever glitches
                    self.channels[c] = ch;
                }
                Msg::Channel(c, ch) if c == self.channels.len() && c < MAX_CHANNELS => {
                    self.channels.push(ch);
                    self.voices.push(Voice::default());
                }
                Msg::Channel(..) => {}
                Msg::Trigger(c) if c < self.voices.len() => self.voices[c] = Voice { active: true, pos: 0.0 },
                Msg::Trigger(_) => {}
            }
        }
    }

    /// Fill an interleaved buffer with `nch` channels per frame.
    pub fn process(&mut self, out: &mut [f32], nch: usize) {
        self.handle_msgs();
        for frame in out.chunks_mut(nch) {
            if self.playing {
                if self.until_next <= 0.0 {
                    for (c, ch) in self.channels.iter().enumerate() {
                        if ch.steps[self.step] {
                            self.voices[c] = Voice { active: true, pos: 0.0 };
                        }
                    }
                    self.playhead.store(self.step, Ordering::Relaxed);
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
                let (s0, s1) = ch.region(smp.frames.len());
                if v.pos >= (s1 - s0) as f64 {
                    v.active = false;
                    continue;
                }
                let x = if ch.reverse { (s1 - s0) as f64 - 1.0 - v.pos } else { v.pos };
                let [a, b] = read(&smp.frames[s0..s1], x, ch.interp);
                v.pos += (smp.rate / self.sr) as f64 * 2f64.powf(ch.pitch as f64 / 12.0);
                let g = if ch.invert { -ch.vol } else { ch.vol };
                l += a * g * (1.0 - ch.pan).min(1.0);
                r += b * g * (1.0 + ch.pan).min(1.0);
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

    /// Play channel `ch` once (via preview trigger) and return the left channel.
    fn play_once(ch: Channel, frames: usize) -> Vec<f32> {
        let (tx, rx) = channel();
        let mut e = Engine::new(48_000.0, vec![], 120.0, rx);
        tx.send(Msg::Channel(0, ch)).unwrap();
        tx.send(Msg::Trigger(0)).unwrap();
        let mut buf = vec![0.0; 2 * frames];
        e.process(&mut buf, 2);
        buf.chunks(2).map(|f| f[0]).collect()
    }

    fn ramp_channel(n: usize) -> Channel {
        // 0.0, 0.01, 0.02 ... at the engine rate, so frame k plays value k/100 (pre-tanh)
        let frames = (0..n).map(|k| [k as f32 / 100.0; 2]).collect();
        Channel { vol: 1.0, interp: Interp::None, ..Channel::new(Some(Arc::new(Sample::from_frames("r".into(), frames, 48_000.0)))) }
    }

    #[test]
    fn wav_loads_and_plays_resampled() {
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

        for interp in Interp::ALL {
            let out = play_once(Channel { vol: 1.0, interp, ..Channel::new(Some(Arc::new(Sample::from_frames("t".into(), smp.frames.clone(), smp.rate)))) }, 400);
            let want = 0.5f32.tanh();
            assert!((out[0] - want).abs() < 1e-6, "{interp:?}");
            assert!((out[199] - want).abs() < 1e-6, "{interp:?}"); // 100 frames at 24k last 200 at 48k
            assert_eq!(out[200], 0.0, "{interp:?}");
        }
    }

    #[test]
    fn trim_reverse_polarity_and_pitch() {
        let t = |x: f32| x.tanh();
        // trim to frames 20..40
        let out = play_once(Channel { start: 0.2, end: 0.4, ..ramp_channel(100) }, 50);
        assert_eq!((out[0], out[19], out[20]), (t(0.2), t(0.39), 0.0));
        // reverse plays the trimmed region backwards
        let out = play_once(Channel { start: 0.2, end: 0.4, reverse: true, ..ramp_channel(100) }, 50);
        assert_eq!((out[0], out[19], out[20]), (t(0.39), t(0.2), 0.0));
        // polarity flips the sign
        let out = play_once(Channel { invert: true, ..ramp_channel(100) }, 10);
        assert_eq!(out[5], t(-0.05));
        // +12 semitones plays twice as fast: 100 frames in 50
        let out = play_once(Channel { pitch: 12.0, ..ramp_channel(100) }, 60);
        assert_eq!((out[1], out[49], out[50]), (t(0.02), t(0.98), 0.0));
        // pan hard left silences the right side
        let (tx, rx) = channel();
        let mut e = Engine::new(48_000.0, vec![], 120.0, rx);
        tx.send(Msg::Channel(0, Channel { pan: -1.0, ..ramp_channel(100) })).unwrap();
        tx.send(Msg::Trigger(0)).unwrap();
        let mut buf = vec![0.0; 20];
        e.process(&mut buf, 2);
        assert!(buf[2] > 0.0 && buf[3] == 0.0);
    }

    #[test]
    fn hermite_passes_through_points_and_region_is_never_empty() {
        let f: Vec<[f32; 2]> = [0.0, 1.0, 0.0, -1.0].iter().map(|&v| [v, v]).collect();
        assert_eq!(read(&f, 1.0, Interp::Hermite), [1.0, 1.0]);
        assert_eq!(read(&f, 1.5, Interp::Linear), [0.5, 0.5]);
        let ch = Channel { start: 0.9, end: 0.1, ..Channel::new(None) };
        assert_eq!(ch.region(10), (9, 10));
    }

    #[test]
    fn missing_file_is_an_error_not_a_panic() {
        assert!(Sample::load(Path::new("/nonexistent/x.wav")).is_err());
    }
}
