//! Helpers shared by the integration tests: a simulated database and a small FFT.
#![allow(dead_code)]

use std::path::Path;

use cepheid::db::{Db, Options};
use cepheid::demo::Sim;
use cepheid::music::{self, PieceSpec, Score, Signals, voices};
use cepheid::scrape;

pub const START: i64 = 1_700_000_000_000;

/// A database holding `secs` seconds of the simulated service, scraped every 2 s.
pub fn simulated_db(dir: &Path, secs: i64, seed: u64) -> Db {
    let db = Db::open(dir, Options::default()).unwrap();
    let mut sim = Sim::new(START, seed);
    let mut t = START;
    while t <= START + secs * 1000 {
        sim.advance_to(t);
        scrape::ingest_text(&db, &sim.render(), "demo", Some("sim"), t, false, 10_000).unwrap();
        t += 2000;
    }
    db
}

/// Composes `bars` bars of default music over `[from, to]` (milliseconds after START).
pub fn compose(db: &Db, from: i64, to: i64, bars: usize, bar_secs: f64) -> Score {
    let signals = Signals::default();
    let spec = PieceSpec {
        from_ms: START + from,
        step_ms: (to - from) / bars as i64,
        bars,
        bar_secs,
        first_bar: 0,
        seed: 0,
        baseline: Some((START + from, START + to)),
    };
    music::compose(db, &voices::default_voices(&signals), &signals, &spec).unwrap()
}

/// In-place radix-2 FFT. `re.len()` must be a power of two.
pub fn fft(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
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
        let ang = -2.0 * std::f64::consts::PI / len as f64;
        for start in (0..n).step_by(len) {
            for k in 0..len / 2 {
                let (wr, wi) = ((ang * k as f64).cos(), (ang * k as f64).sin());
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
}

/// Average power spectrum of `x` over Hann-windowed frames of `size` samples, 50% overlap.
/// Returns power for bins `0..size/2`.
pub fn spectrum(x: &[f32], size: usize) -> Vec<f64> {
    let mut acc = vec![0.0; size / 2];
    let mut frames = 0;
    let mut start = 0;
    while start + size <= x.len() {
        let mut re: Vec<f64> = (0..size)
            .map(|i| {
                let w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / size as f64).cos();
                f64::from(x[start + i]) * w
            })
            .collect();
        let mut im = vec![0.0; size];
        fft(&mut re, &mut im);
        for (k, a) in acc.iter_mut().enumerate() {
            *a += re[k] * re[k] + im[k] * im[k];
        }
        frames += 1;
        start += size / 2;
    }
    let f = f64::from(frames.max(1));
    acc.iter().map(|a| a / f).collect()
}

/// Frequency of the strongest bin between `lo` and `hi` hertz, refined by parabolic interpolation.
pub fn peak_hz(power: &[f64], rate: f64, lo: f64, hi: f64) -> f64 {
    let size = power.len() * 2;
    let bin = |f: f64| (f * size as f64 / rate) as usize;
    let (a, b) = (bin(lo).max(1), bin(hi).min(power.len() - 2));
    let k = (a..=b)
        .max_by(|x, y| power[*x].total_cmp(&power[*y]))
        .unwrap();
    let (l, c, r) = (power[k - 1].ln(), power[k].ln(), power[k + 1].ln());
    let shift = 0.5 * (l - r) / (l - 2.0 * c + r);
    (k as f64 + shift) * rate / size as f64
}

pub fn db(x: f64) -> f64 {
    20.0 * x.max(1e-12).log10()
}

pub fn rms(x: &[f32]) -> f64 {
    (x.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt()
}
