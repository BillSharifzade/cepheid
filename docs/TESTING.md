# Testing

`cargo test` runs 119 tests: 100 unit tests, 8 audio tests, 2 crash tests, 2 query-reference tests, 6 server tests and 1 test of the example voice. Once built they take about half a minute on a quiet machine.

## Codec

Property tests round-trip random samples, including NaNs with payloads, infinities, -0.0, extreme values and irregular timestamps. Hostile and truncated bytes must return an error. They must not panic or allocate without bound.

## Queries against a reference

`tests/query_reference.rs` evaluates random queries with the engine and with a slow loop written separately that shares no code with it. The data has counter resets, irregular timestamps and histograms, spread across blocks, the log and the head.

## Crash recovery

`tests/crash.rs` starts a writer process, kills it with SIGKILL after a varying number of acknowledged batches, reopens the database, and checks that every acknowledged batch is present exactly as written and that no batch is partial. It does this 12 times in a row on the same directory. A block is written every 20 batches, so some kills land near a flush, though no single kill is guaranteed to. A second test cuts the tail off a log segment.

SIGKILL tests process death, not power loss. A power-loss test needs a different setup.

## Storage

The log is truncated at every byte and must recover a prefix. Every truncation and bit flip in a block is detected. Retention and the series, label and batch limits have tests.

## Server

The API is called over a real socket: queries, push, oversized and malformed requests, `HEAD`, and the page. The page must carry a fresh nonce and no inline style attributes or event handlers, which its content security policy would block. The score and the WAV returned by the server are compared with the library's output for the same period. The CLI runs as a child process, and `serve` runs against a `demo-target` process.

## Audio

`tests/audio.rs` renders the simulated incident and analyses the samples.

| check | result |
|---|---|
| Peak of the test piece | at most 0.95 of full scale (the limiter ceiling) |
| Excerpt in `assets/` | peak -5.7 dBFS, RMS -20.0 dBFS |
| Clicks | largest third-difference outlier 4.1 times its surroundings (limit 12). The detector flags a 0.05 step added to the same signal. |
| Pitch | single notes and chords show their fundamentals at the asked pitch in an FFT. A pair 30 cents apart shows two peaks 30 ± 4 cents apart. |
| Calm against incident | energy outside the D dorian scale: 0.4% in calm bars, 33% in incident bars, 0.4% in recovery |
| Level | calm bars -22.0 dBFS, incident bars -16.5 dBFS (louder, as intended) |
| Determinism | rendering the same period twice gives identical samples. A checksum of a fixed piece is pinned, so any change to the synthesiser fails a test. |


The tests check measurable properties of the audio. Whether it is pleasant is for the listener to judge. The committed excerpt is `assets/excerpt.wav`.
