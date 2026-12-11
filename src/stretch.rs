//! Offline time-stretch / pitch-shift (phase vocoder), optionally formant-preserving.
//! Runs on a background thread when sampler settings change, like FL's precomputed stretching.
use crate::engine::Sample;
use std::f64::consts::PI;

const N: usize = 2048;
const HS: usize = N / 4; // synthesis hop
const LIFTER: usize = 30; // cepstral order for the spectral envelope
const TRUE_ENV_PASSES: usize = 8;

/// In-place radix-2 complex FFT. `inverse` scales by 1/n.
pub fn fft(re: &mut [f32], im: &mut [f32], inverse: bool) {
    let n = re.len();
    assert!(n.is_power_of_two() && im.len() == n);
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = 2.0 * PI / len as f64 * if inverse { 1.0 } else { -1.0 };
        for k in 0..len / 2 {
            let (wr, wi) = ((ang * k as f64).cos() as f32, (ang * k as f64).sin() as f32);
            for start in (0..n).step_by(len) {
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
            }
        }
        len <<= 1;
    }
    if inverse {
        let s = 1.0 / n as f32;
        re.iter_mut().chain(im.iter_mut()).for_each(|x| *x *= s);
    }
}

/// Cepstrally smoothed copy of a half log-spectrum (n/2+1 bins).
fn smooth_log(log: &[f32]) -> Vec<f32> {
    let mut re: Vec<f32> = (0..N).map(|k| log[if k <= N / 2 { k } else { N - k }]).collect();
    let mut im = vec![0.0; N];
    fft(&mut re, &mut im, true);
    for q in LIFTER..=N - LIFTER {
        re[q] = 0.0;
        im[q] = 0.0;
    }
    fft(&mut re, &mut im, false);
    re.truncate(N / 2 + 1);
    re
}

/// Spectral envelope through the harmonic peaks ("true envelope": repeated cepstral smoothing,
/// each pass lifted to at least the spectrum, so the gaps between harmonics don't drag it down).
fn envelope(mag: &[f32]) -> Vec<f32> {
    let floor = mag.iter().cloned().fold(0.0, f32::max) * 1e-3 + 1e-9;
    let log: Vec<f32> = mag.iter().map(|m| (m + floor).ln()).collect();
    let mut cur = log.clone();
    let mut env = smooth_log(&cur);
    for _ in 0..TRUE_ENV_PASSES {
        cur.iter_mut().zip(&log).zip(&env).for_each(|((c, l), e)| *c = l.max(*e));
        env = smooth_log(&cur);
    }
    env.iter().map(|v| v.exp()).collect()
}

/// Shift pitch by `pitch` (ratio) and change length by `stretch` (ratio).
/// `formant`: None = formants move with the pitch; Some(ratio) = keep the envelope, shifted by ratio.
pub fn process(input: &[f32], pitch: f32, stretch: f32, formant: Option<f32>) -> Vec<f32> {
    if input.is_empty() {
        return vec![];
    }
    let r = stretch as f64 * pitch as f64; // vocoder stretch; the final resample by `pitch` restores length
    let ha = HS as f64 / r;
    let win: Vec<f32> = (0..N).map(|i| (0.5 - 0.5 * (2.0 * PI * i as f64 / N as f64).cos()) as f32).collect();
    let pv_len = (input.len() as f64 * r).ceil() as usize;
    // frames run while their start (centre - N/2) is inside the input, so the last one lands near (len + N/2) * r
    let out_len = ((input.len() + N) as f64 * r).ceil() as usize + 2 * N;
    let mut out = vec![0.0f32; out_len];
    let mut norm = vec![0.0f32; out_len];
    let half = N / 2 + 1;
    let (mut prev_phase, mut syn_phase) = (vec![0.0f64; half], vec![0.0f64; half]);
    let (mut re, mut im, mut mag) = (vec![0.0f32; N], vec![0.0f32; N], vec![0.0f32; half]);
    let mut prev_a: Option<isize> = None;
    for frame in 0.. {
        // frame centres start at sample 0, so the first output frame is centred at N/2
        let a0 = (frame as f64 * ha).round() as isize - (N / 2) as isize;
        if a0 >= input.len() as isize {
            break;
        }
        for i in 0..N {
            let idx = a0 + i as isize;
            re[i] = if idx >= 0 && (idx as usize) < input.len() { input[idx as usize] * win[i] } else { 0.0 };
            im[i] = 0.0;
        }
        fft(&mut re, &mut im, false);
        let adv = prev_a.map(|p| (a0 - p).max(1) as f64);
        for k in 0..half {
            mag[k] = re[k].hypot(im[k]);
            let phase = (im[k] as f64).atan2(re[k] as f64);
            syn_phase[k] = match adv {
                None => phase,
                Some(adv) => {
                    let omega = 2.0 * PI * k as f64 / N as f64;
                    let d = phase - prev_phase[k] - omega * adv;
                    let d = d - 2.0 * PI * (d / (2.0 * PI)).round();
                    syn_phase[k] + (omega + d / adv) * HS as f64
                }
            };
            prev_phase[k] = phase;
        }
        prev_a = Some(a0);
        if let Some(f) = formant {
            // after resampling by `pitch`, bin k lands at k*pitch; give it the envelope value from k*pitch/f
            let env = envelope(&mag);
            for k in 0..half {
                let src = k as f32 * pitch / f;
                let i = (src as usize).min(half - 1);
                let j = (i + 1).min(half - 1);
                let e = env[i] + (env[j] - env[i]) * (src - i as f32).min(1.0);
                mag[k] *= (e / env[k]).min(1000.0);
            }
        }
        for k in 0..half {
            re[k] = mag[k] * syn_phase[k].cos() as f32;
            im[k] = mag[k] * syn_phase[k].sin() as f32;
        }
        for k in half..N {
            re[k] = re[N - k];
            im[k] = -im[N - k];
        }
        fft(&mut re, &mut im, true);
        let s0 = frame * HS;
        for i in 0..N {
            out[s0 + i] += re[i] * win[i];
            norm[s0 + i] += win[i] * win[i];
        }
    }
    let pv: Vec<f32> = (N / 2..N / 2 + pv_len).map(|i| if norm[i] > 1e-3 { out[i] / norm[i] } else { 0.0 }).collect();
    let len = (input.len() as f64 * stretch as f64).round() as usize;
    (0..len)
        .map(|j| {
            let x = j as f64 * pitch as f64;
            let i = x as usize;
            let a = pv.get(i).copied().unwrap_or(0.0);
            let b = pv.get(i + 1).copied().unwrap_or(0.0);
            a + (b - a) * (x - i as f64) as f32
        })
        .collect()
}

/// Render a stretched copy of a stereo sample. Identical channels are processed once.
pub fn render(src: &Sample, pitch_st: f32, mul: f32, formant_st: Option<f32>) -> Sample {
    let p = 2f32.powf(pitch_st / 12.0);
    let f = formant_st.map(|st| 2f32.powf(st / 12.0));
    let l: Vec<f32> = src.frames.iter().map(|x| x[0]).collect();
    let ol = process(&l, p, mul, f);
    let frames = if src.frames.iter().all(|x| x[0] == x[1]) {
        ol.into_iter().map(|v| [v, v]).collect()
    } else {
        let r: Vec<f32> = src.frames.iter().map(|x| x[1]).collect();
        ol.into_iter().zip(process(&r, p, mul, f)).map(|(a, b)| [a, b]).collect()
    };
    Sample::from_frames(src.name.clone(), frames, src.rate)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f32 = 44_100.0;

    fn crossings(x: &[f32]) -> f32 {
        let mid = &x[x.len() / 4..x.len() * 3 / 4];
        mid.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count() as f32 / mid.len() as f32
    }

    fn sine(f: f32, secs: f32) -> Vec<f32> {
        (0..(SR * secs) as usize).map(|i| (2.0 * std::f32::consts::PI * f * i as f32 / SR).sin() * 0.5).collect()
    }

    /// 200 Hz harmonics under a formant bump centred at 1 kHz, over a small floor like a real voice.
    fn voice() -> Vec<f32> {
        (0..SR as usize)
            .map(|i| {
                let t = i as f32 / SR;
                (1..40).map(|h| {
                    let f = 200.0 * h as f32;
                    (0.02 + (-((f - 1000.0) / 300.0).powi(2)).exp()) * (2.0 * std::f32::consts::PI * f * t).sin()
                }).sum::<f32>() * 0.2
            })
            .collect()
    }

    /// Frequency of the strongest spectral bin: where the formant peak sits.
    fn peak_hz(x: &[f32]) -> f32 {
        let n = 8192;
        let s = x.len() / 2 - n / 2;
        let mut re: Vec<f32> = (0..n).map(|i| x[s + i] * (0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos())).collect();
        let mut im = vec![0.0; n];
        fft(&mut re, &mut im, false);
        let k = (1..n / 2).max_by(|&a, &b| re[a].hypot(im[a]).total_cmp(&re[b].hypot(im[b]))).unwrap();
        k as f32 * SR / n as f32
    }

    #[test]
    fn fft_matches_dft_and_round_trips() {
        let n = 64;
        let x: Vec<f32> = (0..n).map(|i| ((i * 7919) % 13) as f32 - 6.0).collect();
        let (mut re, mut im) = (x.clone(), vec![0.0; n]);
        fft(&mut re, &mut im, false);
        for k in [0, 1, 5, 31, 63] {
            let (mut dr, mut di) = (0.0f64, 0.0f64);
            for (t, &v) in x.iter().enumerate() {
                let a = -2.0 * PI * (k * t) as f64 / n as f64;
                dr += v as f64 * a.cos();
                di += v as f64 * a.sin();
            }
            assert!((re[k] as f64 - dr).abs() < 1e-3 && (im[k] as f64 - di).abs() < 1e-3, "bin {k}");
        }
        fft(&mut re, &mut im, true);
        assert!(re.iter().zip(&x).all(|(a, b)| (a - b).abs() < 1e-4));
    }

    #[test]
    fn stretch_changes_length_not_pitch() {
        let x = sine(440.0, 1.0);
        let y = process(&x, 1.0, 2.0, None);
        assert_eq!(y.len(), x.len() * 2);
        assert!((crossings(&y) / crossings(&x) - 1.0).abs() < 0.02);
    }

    #[test]
    fn pitch_changes_pitch_not_length() {
        let x = sine(440.0, 1.0);
        let y = process(&x, 2.0, 1.0, None);
        assert_eq!(y.len(), x.len());
        assert!((crossings(&y) / crossings(&x) - 2.0).abs() < 0.04);
        let y = process(&x, 0.5, 1.0, Some(1.0));
        assert_eq!(y.len(), x.len());
        assert!((crossings(&y) / crossings(&x) - 0.5).abs() < 0.02);
    }

    #[test]
    fn extreme_settings_and_odd_lengths_stay_in_bounds() {
        for len in [1, 7, 1000, 2047, 2049, 9999] {
            let x: Vec<f32> = (0..len).map(|i| ((i * 31) % 17) as f32 / 17.0 - 0.5).collect();
            for (p, t) in [(2.0, 4.0), (0.5, 0.25), (2.0, 0.25), (0.5, 4.0), (1.0, 1.0)] {
                for f in [None, Some(0.5), Some(2.0)] {
                    let y = process(&x, p, t, f);
                    assert_eq!(y.len(), (len as f64 * t as f64).round() as usize, "len {len} p {p} t {t}");
                    assert!(y.iter().all(|v| v.is_finite()));
                }
            }
        }
    }

    #[test]
    fn formants_follow_pitch_in_stretch_but_not_in_pro() {
        let x = voice();
        assert!((950.0..1050.0).contains(&peak_hz(&x)));
        let plain = peak_hz(&process(&x, 2.0, 1.0, None));
        let kept = peak_hz(&process(&x, 2.0, 1.0, Some(1.0)));
        let shifted = peak_hz(&process(&x, 1.0, 1.0, Some(2.0)));
        assert!((1900.0..2100.0).contains(&plain), "stretch: formant should follow pitch to 2 kHz: {plain}");
        assert!((750.0..1250.0).contains(&kept), "pro: formant should stay near 1 kHz: {kept}");
        assert!((1700.0..2300.0).contains(&shifted), "pro formant +12: formant should move to 2 kHz: {shifted}");
    }
}
