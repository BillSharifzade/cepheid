//! The worked example in `examples/queue_voice.rs` does what its comments say.

#[path = "../examples/queue_voice.rs"]
#[allow(dead_code)]
mod example;

mod common;

use cepheid::music::{self, PieceSpec, Signals, voices};
use common::*;

#[test]
fn the_queue_voice_is_silent_when_the_queue_is_empty_and_busy_when_it_builds() {
    let dir = tempfile::tempdir().unwrap();
    let db = simulated_db(dir.path(), 240, 1);
    let signals = Signals::default();
    let mut all = voices::default_voices(&signals);
    all.push(Box::new(example::QueueVoice));
    let spec = PieceSpec {
        from_ms: START + 20_000,
        step_ms: 10_000,
        bars: 20,
        bar_secs: 4.0,
        first_bar: 0,
        seed: 0,
        baseline: None,
    };
    let score = music::compose(&db, &all, &signals, &spec).unwrap();
    let queue: Vec<_> = score.events.iter().filter(|e| e.voice == "queue").collect();
    assert!(!queue.is_empty());
    // The queue builds during the incident (bars 6 to 10, 60 to 120 s of data) and not before.
    assert!(
        queue.iter().all(|e| e.t >= 5.0 * 4.0),
        "the calm start has queue notes"
    );
    let pcs = music::Scale::d_dorian().pitch_classes();
    assert!(
        queue
            .iter()
            .all(|e| pcs.contains(&((e.midi.round() as i32).rem_euclid(12))))
    );
    // Other voices are still there.
    assert!(score.events.iter().any(|e| e.voice == "bells"));
    assert!(score.events.iter().any(|e| e.voice == "pad"));
}
