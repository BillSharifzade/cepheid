//! Verifies the rendered audio by analysis rather than by ear: levels, clicks, pitches and
//! the difference between a calm period and an incident.

mod common;

use cepheid::music::synth::{self, Audio, RenderOpts};
use cepheid::music::{Event, Inst, Scale};
use common::*;

const RATE: u32 = 12_000;

fn render(events: &[Event], length: f64, reverb: bool) -> Audio {
    synth::render(
        events,
        &RenderOpts {
            rate: RATE,
            length: Some(length),
            reverb,
        },
    )
    .unwrap()
}

fn event(t: f64, dur: f64, midi: f64, vel: f64, inst: Inst) -> Event {
    Event {
        t,
        dur,
        midi,
        vel,
        inst,
        pan: 0.0,
        voice: "test".into(),
    }
}

fn hz(midi: f64) -> f64 {
    440.0 * 2f64.powf((midi - 69.0) / 12.0)
}

/// Calm for the first minutes, an incident from 75 s, recovery after 121 s.
fn piece() -> (cepheid::music::Score, Audio) {
    let dir = tempfile::tempdir().unwrap();
    let db = simulated_db(dir.path(), 240, 1);
    let score = compose(&db, 20_000, 230_000, 20, 4.0);
    let audio = render(&score.events, score.length() + 4.0, true);
    (score, audio)
}

#[test]
fn single_notes_sound_at_the_pitch_that_was_asked_for() {
    for (inst, midi) in [
        (Inst::Pad, 57.0),
        (Inst::Bell, 74.0),
        (Inst::Sub, 38.0),
        (Inst::Pad, 69.3),
    ] {
        let a = render(&[event(0.0, 6.0, midi, 0.5, inst)], 7.0, false);
        let p = spectrum(&a.left[2 * RATE as usize..6 * RATE as usize], 32_768);
        let found = peak_hz(&p, f64::from(RATE), 30.0, 3000.0);
        let want = hz(midi);
        assert!(
            (found / want - 1.0).abs() < 0.002,
            "{inst:?} {midi}: wanted {want:.2} Hz, found {found:.2} Hz"
        );
    }
}

#[test]
fn a_chord_shows_every_chord_tone_and_a_detuned_twin_shows_its_offset() {
    // D minor: D3 A3 F4 over four seconds.
    let chord: Vec<Event> = [50.0, 57.0, 65.0]
        .iter()
        .map(|m| event(0.0, 8.0, *m, 0.4, Inst::Pad))
        .collect();
    let a = render(&chord, 9.0, false);
    let p = spectrum(&a.left[3 * RATE as usize..8 * RATE as usize], 32_768);
    let max = p.iter().copied().fold(0.0, f64::max);
    for m in [50.0, 57.0, 65.0] {
        let bin = (hz(m) * 32_768.0 / f64::from(RATE)).round() as usize;
        let local = p[bin - 2..=bin + 2].iter().copied().fold(0.0, f64::max);
        assert!(
            db(local.sqrt()) - db(max.sqrt()) > -12.0,
            "tone {m} is missing"
        );
    }
    // A note and a twin 30 cents sharp show two peaks about 30 cents apart.
    let twin = [
        event(0.0, 8.0, 57.0, 0.4, Inst::Pad),
        event(0.0, 8.0, 57.3, 0.4, Inst::Pad),
    ];
    let a = render(&twin, 9.0, false);
    let p = spectrum(&a.left[3 * RATE as usize..8 * RATE as usize], 32_768);
    let lo = peak_hz(&p, f64::from(RATE), 215.0, 220.5);
    let hi = peak_hz(&p, f64::from(RATE), 221.5, 228.0);
    let cents = 1200.0 * (hi / lo).log2();
    assert!((cents - 30.0).abs() < 4.0, "twin is {cents:.1} cents away");
}

/// Largest ratio between the third difference of a sample and the typical third difference
/// around it. A smooth signal has no outliers (ratios stay near 1 to 4). A step or a cut-off
/// waveform produces a spike. Quiet stretches are ignored.
fn click_score(x: &[f32]) -> f64 {
    let d3: Vec<f64> = x
        .windows(4)
        .map(|w| f64::from(w[3]) - 3.0 * f64::from(w[2]) + 3.0 * f64::from(w[1]) - f64::from(w[0]))
        .collect();
    let half = 256;
    let mut worst = 0.0f64;
    let mut energy: f64 = d3.iter().take(2 * half).map(|v| v * v).sum();
    for i in half..d3.len().saturating_sub(half) {
        let local = (energy / (2 * half) as f64).sqrt();
        if local > 1e-5 {
            worst = worst.max(d3[i].abs() / local);
        }
        // Slide the window one sample.
        energy += d3[i + half].powi(2) - d3[i - half].powi(2);
        energy = energy.max(0.0);
    }
    worst
}

#[test]
fn the_click_detector_finds_a_click_when_there_is_one() {
    let (_, a) = piece();
    let clean = click_score(&a.left);
    let mut bad = a.left.clone();
    let at = 20 * RATE as usize;
    for v in &mut bad[at..] {
        *v += 0.05; // a step of 0.05 FS, much smaller than the step that sounds like a pop
    }
    let stepped = click_score(&bad);
    assert!(
        stepped > 2.0 * clean && stepped > 12.0,
        "clean {clean:.1}, with a step {stepped:.1}"
    );
}

#[test]
fn no_clipping_no_clicks_and_a_sensible_level() {
    let (score, a) = piece();
    assert!(score.events.len() > 100);
    assert!(a.peak() <= 0.95, "peak {}", a.peak());
    let pcm = a.to_pcm16(false);
    assert!(
        pcm.iter().all(|s| s.unsigned_abs() < 32_000),
        "a sample is at or near full scale"
    );
    for ch in [&a.left, &a.right] {
        let worst = click_score(ch);
        eprintln!("click score {worst:.1}");
        assert!(
            worst < 12.0,
            "a click: third difference {worst:.1} times its surroundings"
        );
    }
    // Loudness of the stretch that has music in it, in 1-second windows.
    let win = RATE as usize;
    let levels: Vec<f64> = a
        .left
        .chunks(win)
        .filter(|c| c.len() == win)
        .map(|c| db(rms(c)))
        .collect();
    let loud = levels.iter().copied().fold(f64::MIN, f64::max);
    let median = {
        let mut s = levels.clone();
        s.sort_by(f64::total_cmp);
        s[s.len() / 2]
    };
    assert!(
        (-30.0..-12.0).contains(&median),
        "median level {median:.1} dBFS"
    );
    assert!(loud < -9.0, "loudest second {loud:.1} dBFS");
    assert!(
        db(f64::from(a.peak())) > -14.0,
        "the piece never gets above -14 dBFS"
    );
}

fn off_scale_share(x: &[f32]) -> f64 {
    let p = spectrum(x, 16_384);
    let scale = Scale::d_dorian();
    let pcs = scale.pitch_classes();
    let (mut off, mut all) = (0.0, 0.0);
    for (k, power) in p.iter().enumerate().skip(1) {
        let f = k as f64 * f64::from(RATE) / 16_384.0;
        if !(100.0..2000.0).contains(&f) {
            continue;
        }
        let midi = 69.0 + 12.0 * (f / 440.0).log2();
        let nearest = (midi.round() as i64 - 2..=midi.round() as i64 + 2)
            .filter(|m| pcs.contains(&(m.rem_euclid(12) as i32)))
            .map(|m| (midi - m as f64).abs())
            .fold(f64::MAX, f64::min);
        all += power;
        if nearest > 0.3 {
            off += power;
        }
    }
    off / all
}

#[test]
fn an_incident_is_measurably_different_from_calm() {
    let (score, a) = piece();
    let per_bar = RATE as usize * 4;
    let seg = |from: usize, to: usize| &a.left[from * per_bar..to * per_bar];
    let (calm, incident, recovery) = (seg(0, 5), seg(7, 10), seg(16, 20));
    let sour: Vec<f64> = score.bars.iter().map(|b| b.sour).collect();
    assert!(
        sour[..5].iter().all(|s| *s < 0.05),
        "calm bars are in tune: {sour:?}"
    );
    assert!(
        sour[7..10].iter().all(|s| *s > 0.8),
        "incident bars are badly out of tune: {sour:?}"
    );
    assert!(
        sour[17..].iter().all(|s| *s < 0.35),
        "recovery returns to tune: {sour:?}"
    );

    let (c, i, r) = (
        off_scale_share(calm),
        off_scale_share(incident),
        off_scale_share(recovery),
    );
    eprintln!("off-scale energy share: calm {c:.3}, incident {i:.3}, recovery {r:.3}");
    assert!(i > 2.0 * c, "incident {i:.3} vs calm {c:.3}");
    assert!(r < i * 0.6, "recovery {r:.3} vs incident {i:.3}");

    let (lc, li) = (db(rms(calm)), db(rms(incident)));
    eprintln!("level: calm {lc:.1} dBFS, incident {li:.1} dBFS");
    assert!(
        li - lc > 1.5,
        "the incident is not louder: {li:.1} vs {lc:.1}"
    );

    let notes = |from: f64, to: f64| {
        score
            .events
            .iter()
            .filter(|e| e.t >= from && e.t < to && e.inst == Inst::Bell)
            .count()
    };
    assert!(
        notes(28.0, 40.0) > notes(0.0, 12.0),
        "bells quicken during the incident"
    );
}

#[test]
fn silence_when_nothing_happens() {
    let dir = tempfile::tempdir().unwrap();
    let db = cepheid::db::Db::open(dir.path(), cepheid::db::Options::default()).unwrap();
    let score = compose(&db, 0, 120_000, 8, 4.0);
    assert!(score.events.is_empty());
    assert!(
        score
            .bars
            .iter()
            .all(|b| !b.active && b.text == "Silence: no traffic.")
    );
    let a = render(&score.events, 5.0, true);
    assert_eq!(a.peak(), 0.0);
}

#[test]
fn rendering_a_stored_period_twice_gives_identical_samples() {
    let dir = tempfile::tempdir().unwrap();
    let db = simulated_db(dir.path(), 120, 3);
    let one = compose(&db, 10_000, 110_000, 8, 4.0);
    let two = compose(&db, 10_000, 110_000, 8, 4.0);
    assert_eq!(one.events, two.events);
    let (a, b) = (
        render(&one.events, 40.0, true),
        render(&two.events, 40.0, true),
    );
    assert_eq!(a.to_pcm16(false), b.to_pcm16(false));
}

/// Pins the exact output of the synthesiser. If this changes, the audio changed.
#[test]
fn the_synthesiser_output_is_pinned() {
    let events = vec![
        event(0.0, 2.0, 50.0, 0.4, Inst::Pad),
        event(0.5, 1.0, 74.3, 0.3, Inst::Bell),
        event(1.0, 1.5, 38.0, 0.45, Inst::Sub),
        event(1.5, 0.5, 86.0, 0.2, Inst::Glass),
    ];
    let pcm = render(&events, 6.0, true).to_pcm16(false);
    let mut crc = crc32fast_like(&pcm);
    crc ^= pcm.len() as u32;
    eprintln!("pinned checksum: {crc:#010x}");
    assert_eq!(crc, PINNED, "synthesiser output changed");
}

const PINNED: u32 = 0x097b_3335;

fn crc32fast_like(pcm: &[i16]) -> u32 {
    // FNV-1a over the little-endian bytes: simple, and independent of the code under test.
    let mut h: u32 = 0x811c_9dc5;
    for s in pcm {
        for b in s.to_le_bytes() {
            h ^= u32::from(b);
            h = h.wrapping_mul(0x0100_0193);
        }
    }
    h
}
