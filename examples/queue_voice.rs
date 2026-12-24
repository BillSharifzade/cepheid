//! A worked example of the `Voice` trait: give a metric its own sound.
//!
//! This voice listens to `max(queue_depth)` and plays a rising run of glass notes in each bar
//! while the queue is non-empty. The deeper the queue, the longer the run. It is added to the
//! standard arrangement, so the queue is heard on top of the pulse, the chord and the bass.
//!
//! Run it with `cargo run --release --example queue_voice -- queue.wav`.

use cepheid::db::{Db, Options};
use cepheid::demo::Sim;
use cepheid::music::{self, Ctx, Event, Inst, PieceSpec, Signals, Voice, synth, voices, wav};
use cepheid::query::Series;
use cepheid::scrape;

/// Plays one glass note per five jobs waiting, climbing the scale, at most six per bar.
#[derive(Debug)]
pub struct QueueVoice;

impl Voice for QueueVoice {
    fn name(&self) -> &str {
        "queue"
    }

    fn queries(&self) -> Vec<String> {
        vec!["max(queue_depth)".to_owned()]
    }

    fn events(&self, results: &[Vec<Series>], ctx: &Ctx<'_>) -> Vec<Event> {
        // One result per query, in the order of `queries`; each holds the series the query
        // returned, evaluated at the end of every bar.
        let Some(series) = results.first().and_then(|r| r.first()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (bar, depth) in ctx.per_bar(series).into_iter().enumerate() {
            // A bar without data stays silent.
            let Some(depth) = depth else { continue };
            let notes = (depth / 5.0).floor().clamp(0.0, 6.0) as i32;
            for k in 0..notes {
                out.push(Event {
                    t: ctx.bar_start(bar) + 0.15 * f64::from(k) + 1.5,
                    dur: 0.2,
                    // Stay inside the scale: degrees 9, 11, 13, ... of D dorian.
                    midi: f64::from(ctx.scale.midi(9 + 2 * k)),
                    vel: 0.14,
                    inst: Inst::Glass,
                    pan: 0.5,
                    voice: String::new(), // filled in with the voice's name
                });
            }
        }
        out
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "queue.wav".into());
    // Four minutes of the simulated service, which has an incident from 75 s to about 120 s.
    let dir = std::env::temp_dir().join(format!("cepheid-queue-example-{}", std::process::id()));
    let db = Db::open(&dir, Options::default())?;
    let (start, mut sim) = (1_700_000_000_000, Sim::new(1_700_000_000_000, 1));
    for k in 0..=120 {
        let t = start + k * 2000;
        sim.advance_to(t);
        scrape::ingest_text(&db, &sim.render(), "demo", Some("sim"), t, false, 10_000)?;
    }

    let signals = Signals::default();
    let mut all = voices::default_voices(&signals);
    all.push(Box::new(QueueVoice));
    let spec = PieceSpec {
        from_ms: start + 40_000,
        step_ms: 10_000,
        bars: 16,
        bar_secs: 4.0,
        first_bar: 0,
        seed: 0,
        baseline: Some((start, start + 240_000)),
    };
    let score = music::compose(&db, &all, &signals, &spec)?;
    let queue_notes = score.events.iter().filter(|e| e.voice == "queue").count();
    let audio = synth::render(
        &score.events,
        &synth::RenderOpts {
            rate: 22_050,
            length: None,
            reverb: true,
        },
    )?;
    wav::write(
        std::io::BufWriter::new(std::fs::File::create(&out)?),
        22_050,
        1,
        &audio.to_pcm16(true),
    )?;
    println!(
        "wrote {out}: {:.0} s, {} notes, {queue_notes} of them from the queue voice",
        audio.seconds(),
        score.events.len()
    );
    drop(db);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}
