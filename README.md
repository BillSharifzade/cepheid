# cepheid

A metrics database that scrapes Prometheus metrics, answers queries in a small query language, and plays the last few minutes of your service as music.

![The score of the excerpt: three signals above a piano roll. The harmony goes out of tune while errors are high.](assets/excerpt.svg)

[`assets/excerpt.wav`](assets/excerpt.wav) is 23 seconds of the same render: calm, then an incident, then recovery (12 kHz, mono, 552 KB). The picture and the sound come from one run of `scripts/excerpt.sh`. The incident is simulated by the built-in demo service, so it is the same every time.

The music is a way to notice change without looking at a screen. Calm traffic is a steady pulse in tune. Higher traffic quickens the pulse. Higher latency lowers the register and thickens the chord. Errors pull the harmony out of tune. Everything the sound says is also written on the page.

## Try it

You need Rust 1.89 or later (it is built and tested with 1.100) and a Unix system. Nothing else is installed or downloaded at run time.

```
cargo run --release -- demo
```

Open <http://127.0.0.1:41700/>. The demo starts a fake service on port 41701 and scrapes it every two seconds. About 75 seconds after you start it, the service has an incident that lasts about a minute, and it repeats every four minutes. The page shows live charts, the notes as they are scheduled, and a sentence for each bar of music. Press **listen** to hear it. Nothing makes a sound until you do, and there is a volume control.

![The web page during an incident, with the sound off.](assets/page.png)

To make a WAV file without a server (this is how the excerpt above was made):

```
scripts/excerpt.sh
```

Or by hand, from simulated history:

```
cargo run --release -- simulate --dir /tmp/cep --start 1700000000000 --duration 4m --interval 2s --seed 1
cargo run --release -- render --dir /tmp/cep --from 1700000020000 --to 1700000180000 \
    --duration 20 --bar 2 --rate 12000 --mono --tail 3 --out piece.wav --svg piece.svg
cargo run --release -- query --dir /tmp/cep 'sum by (route) (rate(http_requests_total[30s]))' --time 1700000100000
```

To run it against your own services, write a configuration and start `serve`:

```toml
[server]
listen = "127.0.0.1:41700"

[storage]
dir = "data"
retention = "15d"

[[scrape]]
job = "api"
url = "http://127.0.0.1:9100/metrics"
interval = "5s"
```

```
cargo run --release -- serve --config cepheid.toml
```

Services can also push text-format metrics with `POST /api/v1/push?job=NAME&instance=HOST`. The `[music]` section of the configuration names the three queries that drive the sound. By default they expect `http_requests_total`, `http_request_duration_seconds_bucket` and a `code` label, as in the demo.

## How it works

```
 scrape targets ─┐
 POST /push ─────┼─> parse ─> Db::append ─┬─> WAL (fsync)
                 │                        └─> head (Gorilla chunks) ─ every 2 h ─> block files
                 │
 web page <── HTTP API <── query engine <── Db ──> music::compose ──> synth ──> WAV file
 (plays the score)                                        └─> score JSON for the page
```

* **Storage.** Samples are compressed in chunks of 120 with the Gorilla scheme: delta-of-delta timestamps and XOR-coded values. Every append goes to a checksummed write-ahead log first. When the in-memory head covers two hours it is written as an immutable block file with a checksum per chunk. A label index maps selectors to series. Retention, series count and label size are limited.
* **Queries.** A small language with selectors, `rate`, `increase`, `sum/avg/min/max/count by`, `histogram_quantile` and arithmetic. The full specification is [docs/QUERY.md](docs/QUERY.md).
* **Music.** `compose` runs three queries once per bar and turns the results into notes. The mapping from metrics to notes is in `src/music/` and nowhere else. The WAV renderer and the web page play the same score. See [docs/DESIGN.md](docs/DESIGN.md).
* **Your own voice.** The `Voice` trait turns query results into notes. [`examples/queue_voice.rs`](examples/queue_voice.rs) adds a voice for a queue-depth gauge to the standard arrangement.

## What the sound means

| You hear | The metric |
|---|---|
| The pulse speeds up, from 1 to 8 bell notes in a bar | Requests per second, compared with its typical value |
| The register drops by up to an octave and the chord gains notes | 95th percentile latency, compared with its typical value |
| Chord notes get a detuned twin that beats against them, then a minor second, then a tritone, and bells leave the scale | Share of responses with a 5xx code |
| Silence | No traffic |

The chords are a fixed four-chord loop in D dorian, so calm music is always consonant and any dissonance is data. "Typical" is the median of the rendered period (30 minutes for the live page).

## Measured results

Everything in this section comes from `scripts/bench.sh`, which runs `cargo run --release --example bench` and prints these tables. The measurement takes about two minutes (108 seconds in one run), plus the release build the first time.

Machine: 13th Gen Intel Core i7-13620H laptop, 15 GiB of memory, Linux 7.3.9, Rust 1.100.1. The run used 6 threads (cores 10 to 15) and the data was on a btrfs NVMe partition.

**Read the timings with the load in mind.** The machine was shared with other builds and tests the whole time. The load average was 23.2, 23.3 and 23.5 before the run reported below and 17.7, 22.0 and 23.0 after it. The sizes and the memory figure do not depend on load. The timings do. A run two hours earlier, from the same code, gave 1.19 million samples per second by label set (this run: 3.53 million) and 1.78 ms for the first query (this run: 0.60 ms). A third run, started at a lower priority while other jobs were busy, was 40 times slower. Treat the timings as rough, and rerun `scripts/bench.sh` on your own machine.

**Storage.** Data set A is the demo service, scraped every 2 seconds for 2 hours: 52 series, 187,252 samples. Data set B is 10,000 synthetic series (half counters that grow by 0 to 40 per scrape, half gauges that move by hundredths) with 360 samples each at 10 seconds.

| data set | bytes per sample |
|---|---|
| A, in block files, including the index | 2.38 |
| A, last hour, encoded chunks in memory only | 2.00 |
| B, in block files, including the index | 4.48 |

A is smooth and regular, which is the good case for this encoding. B is noisier and shows a more typical cost. The raw size of a sample is 16 bytes.

**Ingest.** 120 scrapes of data set B (20 minutes of data, so no block is written during the measurement).

| path | batch size | samples per second |
|---|---|---|
| by label set, no fsync | 10,000 | 3,534,000 |
| by series reference, no fsync | 10,000 | 15,720,000 |
| by label set, fsync after every batch | 10,000 | 1,881,000 |
| by label set, fsync after every batch | 500 | 651,000 |
| by label set, no fsync | 500 | 3,036,000 |

"By label set" looks each series up from its labels, which is what a scraper does. "By series reference" skips that lookup, which is what a client that keeps ids can do. Recovery replayed a log of 1.2 million samples in 0.11 seconds.

**Queries.** Median and 99th percentile of repeated runs, with the data in memory or in block files already written.

| query | points returned | p50 ms | p99 ms |
|---|---|---|---|
| `sum(rate(http_requests_total[1m]))`, 1 h at 15 s, set A | 241 | 0.60 | 0.77 |
| `sum by (route) (rate(http_requests_total[1m]))`, 1 h at 15 s, set A | 723 | 0.59 | 0.73 |
| `histogram_quantile(0.95, sum by (le) (rate(..._bucket[1m])))`, 1 h at 15 s, set A | 241 | 2.68 | 2.85 |
| `http_requests_total{code="500"}`, 2 h at 60 s, set A | 363 | 0.30 | 0.37 |
| `sum(rate(bench_requests_total[5m]))`, 5,000 series, last 10 min at 30 s, set B | 21 | 32.43 | 34.91 |
| `bench_temperature{id="7"}`, one series, 1 h at 30 s, set B | 121 | 0.02 | 0.03 |

**Memory.** 100,000 series with five labels each and ten samples each: resident memory grew by 56 MiB, which is 583 bytes per series. The series count limit is 500,000 by default, which would be about 280 MiB at this size. Longer label values and more samples cost more.

**Audio.** These come from the tests in `tests/audio.rs`, which render the simulated incident and analyse the samples.

| check | result |
|---|---|
| Peak of the test piece | at most 0.95 of full scale (the limiter ceiling) |
| Excerpt in `assets/` | peak -5.7 dBFS, RMS -20.0 dBFS |
| Clicks | largest third-difference outlier 4.1 times its surroundings (limit 12). The detector flags a 0.05 step added to the same signal. |
| Pitch | single notes and chords show their fundamentals at the asked pitch in an FFT. A pair 30 cents apart shows two peaks 30 ± 4 cents apart. |
| Calm against incident | energy outside the D dorian scale: 0.4% in calm bars, 33% in incident bars, 0.4% in recovery |
| Level | calm bars -22.0 dBFS, incident bars -16.5 dBFS (louder, as intended) |
| Determinism | rendering the same period twice gives identical samples. A checksum of a fixed piece is pinned, so any change to the synthesiser fails a test. |

The tests analyse the sound. I have not listened to it, because this was built on a machine where I was asked not to play audio, so "good music" here means measured properties and not taste. Please listen to the excerpt yourself.

## Tests

`cargo test` runs 118 tests. Once built, they take about 25 seconds of run time on this machine when it is not busy (5 s for the 100 unit tests and 7 to 14 s for the audio tests in the runs I saw). A fresh clone passed all of them, plus `cargo fmt --check` and `cargo clippy --all-targets --all-features -- -D warnings`.

* **Codec.** Property tests round-trip random samples, including NaNs with payloads, infinities, -0.0, extreme values and irregular timestamps. Hostile and truncated bytes must return an error and never panic or allocate without bound.
* **Queries against a reference.** `tests/query_reference.rs` evaluates random queries with the engine and with a slow loop written separately, over data with counter resets, irregular timestamps and histograms, spread across blocks, the log and the head.
* **Crash recovery.** `tests/crash.rs` starts a writer process, kills it with SIGKILL after a varying number of acknowledged batches, reopens the database, and checks that every acknowledged batch is present, exactly as written, and that no batch is partial. It does this 12 times in a row on the same directory, with a block written every 20 batches so that some kills land near a flush. A second test cuts the tail off a log segment. SIGKILL tests process death, not power loss. A power-loss test would need a different setup.
* **Storage.** Truncating the log at every byte, flipping bytes in blocks, and retention and limit behaviour.
* **Server.** The API is called over a real socket: queries, push, oversized or malformed requests, and the page. The score and the WAV it returns are compared with the library's output for the same period. The CLI is run as a child process, and `serve` is run against a `demo-target` process.
* **Audio.** See above.

## Design decisions

* **Gorilla, not something cleverer.** The Gorilla scheme is simple, fast, and gives about 2 bytes per sample on regular scrapes. It works on bit patterns, so NaN payloads and -0.0 survive.
* **Little code between the socket and the data.** The HTTP server and client are about 1,000 lines on `std::net`. They do one request per connection and have no TLS. This keeps the dependency list to eight crates and makes every limit visible.
* **The log is the source of truth until a block is complete.** A block records which log segments it covers, so a crash between writing a block and deleting old log files is harmless.
* **The music is computed, not played back.** The mapping from metrics to notes is a function in Rust with a seed per bar number. The web page asks the server for the score and plays it, instead of reimplementing the mapping in JavaScript.
* **Own sine, exponential and logarithm.** The standard library's maths functions may differ in the last bits across platforms. The audio path and the simulator use `src/music/math.rs`, which uses only `+ - * /` and bit operations. That makes the rendered WAV, and the committed excerpt, reproducible.
* **Limits first.** Series count, label count and size, query length, depth, steps, samples touched and time, request sizes, connection count and request time all have a limit, and most limits have a test.

## Limits

* **No TLS and no authentication.** It binds to 127.0.0.1 by default and prints a warning for any other address. Scrape targets must be `http://`.
* **No audit.** See the threat model below. This has had no independent security review.
* **Unix only.** Blocks are read with positioned reads from `std::os::unix`.
* **A flush blocks everything.** Writing a block holds the database lock, so ingest and queries wait while the head is written.
* **No compaction.** Blocks are never merged, so many small blocks slow queries. Retention deletes whole blocks.
* **No graceful shutdown.** Stopping the process with SIGINT or SIGTERM is treated like a crash and recovered from the log on the next start. `crash` tests show this is safe, but startup replays the log.
* **One process owns a data directory.** `query` and `render` on the command line need the server to be stopped. Use the HTTP API (`/api/query`, `/api/render.wav`) against a running server.
* **Out-of-order samples are dropped.** Each series accepts timestamps in increasing order. An equal timestamp counts as a duplicate and is ignored; an older one is counted and dropped.
* **`rate` is not extrapolated.** It is the increase between the first and last sample in the window divided by the time between them. Prometheus extrapolates to the window edges, so results differ slightly. Series that stop reporting stay in the index until retention removes their last block.
* **The page and the WAV sound alike, not identical.** They play the same notes with the same envelopes. The page uses a convolution room and a compressor from the browser, while the renderer uses its own reverb and limiter. Sound begins at the next bar after you press listen.
* **Query language.** No subqueries, no `offset`, no `without`, no `topk`, and no functions beyond those in the specification.

## Threat model

The server is meant to run on a trusted network or behind a reverse proxy. All input from outside is untrusted: scrape responses, pushed bodies, HTTP requests, query strings, configuration files and the data directory. Sizes, counts, nesting depth and time are limited at every boundary, parsers return errors and do not panic, and the crate has `#![forbid(unsafe_code)]`. Requests with an unexpected `Host` or a cross-site `Origin` are refused, to stop DNS rebinding and cross-site posts. The page is served with a per-request nonce and a content security policy and makes no requests to other sites.

Not protected: anyone who can reach the port can push data and run queries within the limits. Anyone who can write to the data directory can alter data in ways the checksums will not catch. There is no rate limiting beyond the connection cap. There has been no independent audit.

## Layout

```
src/codec     Gorilla chunks
src/wal.rs    write-ahead log          src/block.rs  immutable blocks
src/db.rs     head, recovery, retention src/index.rs  label index
src/query     parser and evaluator     src/textfmt.rs  Prometheus text format
src/music     mapping, voices, synth, WAV, SVG
src/api.rs    routes                   src/web       the page
src/scrape.rs src/demo.rs src/http.rs src/config.rs src/main.rs
docs          DESIGN.md, QUERY.md      examples      queue_voice.rs, bench.rs
```

## Licence

MIT or Apache-2.0, at your option.
