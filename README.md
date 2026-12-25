# cepheid

A metrics database that scrapes Prometheus metrics, answers queries in a small query language, and plays the last few minutes of your service as music.

![The score of the excerpt: three signals above a piano roll. The harmony goes out of tune while errors are high.](assets/excerpt.svg)

[`assets/excerpt.wav`](assets/excerpt.wav) is 23 seconds of the same render: calm, then an incident, then recovery (12 kHz, mono, 552 KB). The picture and the sound come from one run of `scripts/excerpt.sh`, using the built-in demo service, so they are the same every time.

The music is a way to notice change without looking at a screen. Everything the sound says is also written on the page.

## Try it

You need Rust 1.89 or later and a Unix system.

```
cargo run --release -- demo
```

Open <http://127.0.0.1:41700/>. The demo runs a fake service on port 41701 and scrapes it every two seconds. About 75 seconds in, the service has an incident that lasts about a minute, and it repeats every four minutes. The page shows live charts, the scheduled notes and a sentence for each bar. Press **listen** to hear it. Nothing sounds until you do, and there is a volume control.

![The web page during an incident, with the sound off.](assets/page.png)

To make the excerpt above without a server, run `scripts/excerpt.sh`. It simulates four minutes of history, renders ten bars, and writes the WAV and the score. To query stored data from the command line, stop the server first and run `cargo run --release -- query --dir DATA 'sum(rate(http_requests_total[1m]))'`.

To run it against your own services, write a configuration and start `serve`:

```toml
[server]
listen = "127.0.0.1:41700"

[storage]
dir = "data"

[[scrape]]
job = "api"
url = "http://127.0.0.1:9100/metrics"
interval = "5s"
```

```
cargo run --release -- serve --config cepheid.toml
```

Services can also push text-format metrics with `POST /api/v1/push?job=NAME&instance=HOST`. The `[music]` section names the three queries that drive the sound. The defaults expect `http_requests_total` with a `code` label and `http_request_duration_seconds_bucket`, as in the demo.

## How it works

```
 scrape targets ─┐
 POST /push ─────┼─> parse ─> Db::append ─┬─> WAL (fsync)
                 │                        └─> head (Gorilla chunks) ─ every 2 h ─> block files
                 │
 web page <── HTTP API <── query engine <── Db ──> music::compose ──> synth ──> WAV file
 (plays the score)                                        └─> score JSON for the page
```

* **Storage.** Gorilla-compressed chunks of 120 samples. Every append goes to a checksummed write-ahead log first. When the in-memory head covers two hours it becomes an immutable block file with a checksum per chunk. A label index maps selectors to series.
* **Queries.** Selectors, `rate`, `increase`, `sum/avg/min/max/count by`, `histogram_quantile` and arithmetic. The specification is [docs/QUERY.md](docs/QUERY.md).
* **Music.** `compose` runs three queries once per bar and turns the results into notes. The WAV renderer and the web page play the same score. See [docs/DESIGN.md](docs/DESIGN.md).
* **Your own voice.** The `Voice` trait turns query results into notes. [`examples/queue_voice.rs`](examples/queue_voice.rs) adds a queue-depth voice to the standard arrangement.

## What the sound means

| You hear | The metric |
|---|---|
| The pulse speeds up, from 1 to 8 bell notes in a bar | Requests per second, compared with its typical value |
| The register drops by up to an octave and the chord gains notes | 95th percentile latency, compared with its typical value |
| Chord notes get a detuned twin that beats against them, then a minor second, then a tritone, and bells leave the scale | Share of responses with a 5xx code |
| Silence | No traffic |

The chords are a fixed four-chord loop in D dorian, so calm music is always consonant and any dissonance is data. "Typical" is the median of the rendered period (30 minutes for the live page).

## Measured results

From `scripts/bench.sh`. Machine: i7-13620H laptop, 6 threads, shared with other work (load average about 23), data on btrfs over NVMe. Timings vary with load. Full tables and conditions are in [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

| what | result |
|---|---|
| Storage, regular demo data (52 series, 2 h at 2 s) | 2.38 bytes per sample, including the index |
| Storage, noisier synthetic data (10,000 series) | 4.48 bytes per sample |
| Ingest, 10,000 samples per batch, by label set | 3.5 million samples per second |
| Ingest, 500 samples per batch, fsync after every batch | 651,000 samples per second |
| `sum by (route) (rate(...[1m]))` over 1 h at 15 s | 0.6 ms median |
| `histogram_quantile` over 1 h at 15 s | 2.7 ms median |
| Memory | 583 bytes per series (five labels, ten samples) |
| Recovery, log of 1.2 million samples | 0.11 s |

The audio is checked by analysis: peak at most 0.95 of full scale, no clicks, correct pitches in an FFT, and 33% of the energy outside the scale during an incident against 0.4% when calm. The tests check measurable properties. Whether the music is pleasant is for you to judge.

## Tests

`cargo test` runs 119 tests ([docs/TESTING.md](docs/TESTING.md)): codec property tests with NaN payloads and hostile bytes, a query engine compared with a slow reference, and a crash test that kills a writer with SIGKILL 12 times. SIGKILL covers process death, not power loss.

## Design decisions

* **Gorilla chunks.** Simple, fast, about 2 bytes per sample on regular scrapes. It works on bit patterns, so NaN payloads and -0.0 survive.
* **Little code between the socket and the data.** The HTTP server and client are about 1,000 lines on `std::net`, with one request per connection and no TLS. The crate has eight dependencies and every limit is visible.
* **A block records which log segments it covers,** so a crash between writing a block and deleting old log files is harmless.
* **The mapping from metrics to notes lives in Rust only.** The page fetches the score and plays it. The audio path uses its own sine, exponential and logarithm (`src/music/math.rs`, no libm), so the WAV and the committed excerpt are reproducible across platforms.
* **Every external size, count, depth and time has a limit.**

## Limits

* No TLS and no authentication. It binds to 127.0.0.1 by default and warns for any other address. Scrape targets must be `http://`.
* Unix only: blocks are read with positioned reads from `std::os::unix`.
* A flush holds the database lock, so ingest and queries wait while a block is written.
* No compaction. Retention deletes whole blocks.
* No graceful shutdown. SIGINT and SIGTERM are treated like a crash and the log is replayed on the next start.
* One process owns a data directory, so command-line `query` and `render` need the server stopped. Use `/api/query` and `/api/render.wav` against a running server.
* Each series accepts increasing timestamps. Equal ones are ignored as duplicates, older ones are dropped and counted.
* `rate` is not extrapolated to the window edges as Prometheus does, so results differ slightly. Series that stop reporting stay in the index until retention removes their last block.
* The page and the WAV play the same notes with the same envelopes, but the page uses the browser's convolution room and compressor, so they are not sample-identical. Sound starts at the next bar after you press listen.
* No subqueries, `offset`, `without` or `topk`.

## Threat model

Run it on a trusted network or behind a reverse proxy. All outside input is untrusted: scrape responses, pushed bodies, HTTP requests, queries, configuration and the data directory. Sizes, counts, depth and time are limited at every boundary, parsers return errors instead of panicking, and the crate has `#![forbid(unsafe_code)]`. Requests with an unexpected `Host` or a cross-site `Origin` are refused. The page has a per-request nonce, a content security policy, and makes no requests to other sites.

Not protected: anyone who can reach the port can push data and run queries within the limits. Anyone who can write to the data directory can alter data in ways the checksums will not catch. There is no rate limiting beyond the connection cap. **There has been no independent security audit.**

## Licence

MIT or Apache-2.0, at your option.
