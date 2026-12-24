# Design

cepheid is one process with four parts that share a database: storage, collection, a query
engine, and a music engine that turns query results into notes. This document describes how each
works and why it was built that way.

```
 scrape targets ─┐                          ┌─> HTTP API ─> web page (plays the score)
 POST /push ─────┼─> parse ─> Db::append ───┤
                 │            │             └─> query engine ─> music::compose ─> synth ─> WAV
                 │            ├─> WAL (fsync)
                 │            └─> head (Gorilla encoders)
                 │                    └─ every 2 h ─> immutable block files, retention
```

## Storage

### Chunks

A chunk holds up to 120 samples of one series (`CHUNK_SAMPLES`). Timestamps are 64-bit
milliseconds, values are `f64`. The encoding follows the Gorilla paper:

* The first sample is stored raw: 64 bits of time, 64 bits of value.
* Each later timestamp stores the delta-of-delta `dod = (t - t_prev) - (delta_prev)`, zigzag
  encoded, with a unary prefix choosing the width: `0` for zero, `10` + 7 bits, `110` + 12 bits,
  `1110` + 20 bits, `1111` + 64 bits. All arithmetic wraps, so every `i64` sequence round-trips,
  even absurd ones.
* Each later value stores the XOR with the previous value's bits: `0` if equal; otherwise `1`
  and then either `0` plus the meaningful bits when they fall inside the previous window of
  leading and trailing zeros, or `1`, 5 bits of leading zeros (capped at 31), 6 bits of
  length minus one, and the meaningful bits.

Working on bit patterns means NaN payloads, infinities and negative zero survive unchanged.
The sample count is stored beside the chunk, not inside it, so a chunk that is still being
written can be read by copying its bytes.

The decoder is the part that sees hostile bytes (a corrupted file that still has a valid
checksum is unlikely, but the decoder should not rely on that). It checks every read against the
end of the data, rejects a count above 4096, and rejects a count that the data is too short to
hold (the first sample needs 128 bits and each later one at least 2), so a forged count cannot
make it allocate more than a small multiple of the input.

### Write-ahead log

Records are `u32 length | u32 crc32 | payload`, in segments of up to 32 MiB (`wal/00000001.wal`).
A segment begins with a magic and defines every series it uses before first use, so segments
are independent. Recovery reads segments in order. On the first bad record of the final segment
(short read, oversized length, checksum mismatch, undecodable payload) it truncates the file to
the last good record. A bad record in an earlier segment is an error, because dropping it would
silently lose data that was once acknowledged.

`SyncMode::Always` (the default) calls `fdatasync` after every append, so a batch the caller saw
succeed survives power loss. `SyncMode::Never` leaves flushing to the kernel; a killed process
still loses nothing, because the data is already in the page cache.

### Blocks

When the head spans two hours (or holds 20 million samples) it is written as a block:

```
magic | chunk bytes | series table | table offset, table length, table crc32 | magic
```

The table lists each series' labels and, per chunk, its time range, count, file offset, length
and crc32. Opening a block reads the footer and the table, and nothing else; queries read the
chunks they need with positioned reads and check each chunk's crc. A block is written to a
temporary file, synced, renamed, and the directory synced, so a crash leaves no block or a whole
one. The block records `wal_upto`, the first log segment it does not contain. Recovery deletes
older segments, which closes the window between "block renamed" and "log segments deleted".

Retention deletes blocks whose newest sample is older than the newest sample in the database
minus the retention period. It uses the data's own clock, not the wall clock, so replaying old
data behaves the same as live data. Series that exist in no remaining block and not in the head
are removed from the index.

### Index and limits

The label index keeps each series' sorted label pairs, a map from label set to id, and for every
label name a sorted map from value to a sorted list of series ids. Strings are interned.
A selector intersects the smallest equality lists first, expands regular expressions over the
values of one label, and filters the rest. Regular expressions use the `regex` crate, which runs
in linear time, with a 1 MiB compiled size limit and a 1024-byte pattern limit.

Limits (all configurable): 500,000 series, 32 labels per series, 128-byte label names,
1024-byte label values, 1,000,000 samples per batch. A sample that would break one is counted in
the append report and dropped; it does not fail the batch. Per query: 20,000 series, 5,000,000
samples decoded plus points produced, 11,000 steps, 20 seconds.

### Concurrency

One `RwLock` guards the head, index and block list. Appends take it for writing, including the
log write and fsync. Queries take it for reading to resolve series and copy chunk bytes, then
decode with the lock released. Writing a block also holds the lock, so a flush pauses ingest and
queries for as long as it takes to write the head to disk. This is the simplest design that is
correct, and it is the first thing to change if flush pauses matter (see Limits in the README).

## Collection

`scrape` runs one thread per target with drift-free timing. It fetches over a small HTTP client
(`http://` only, no redirects, a deadline for the whole exchange, a body size cap, chunked
decoding bounded by the same cap), parses the Prometheus text format (all errors name a line),
adds `job` and `instance`, stamps samples with the scrape time, and appends. It also stores `up`,
`scrape_duration_seconds` and `scrape_samples_scraped`. Pushed text takes the same path, and
honours timestamps in the body.

The HTTP server handles one request per connection. It limits the head to 16 KiB, the body to
8 MiB, the whole request to 10 seconds, and connections to 64. It rejects requests whose `Host`
is not a configured name (against DNS rebinding) and requests whose `Origin` differs from `Host`
(against cross-site posts). The page is served with a per-response nonce and a content security
policy that allows only that script and style.

## Query engine

See [QUERY.md](QUERY.md) for the language. Evaluation is vectorised over the time grid: every
node returns, per series, a sparse list of `(grid index, value)`. A selector decodes each series
once and walks it with a moving pointer, so a range query costs the samples read plus the steps
times the window size, not steps times a search. Aggregations and quantiles gather all points of
a group, sort them by grid index (a stable sort, so sums are taken in series order), and fold
runs. Every spend of samples or points is charged to a budget, and the clock is checked at the
same time, so a query that would build a huge result stops early.

The test suite compares the engine with a reference written as plain loops over the raw samples.
The reference shares no code with the engine. It covers counter resets, irregular timestamps,
aggregations, arithmetic and quantiles, with data spread over blocks, a replayed log and the head.

## Music

### What is measured

Three queries feed the built-in arrangement, evaluated once per bar:

| Signal | Default query | Becomes |
|---|---|---|
| traffic | `sum(rate(http_requests_total[12s]))` | the pulse: bells per bar, 1 to 9 |
| latency | p95 from `http_request_duration_seconds_bucket` | register and density |
| errors | 5xx rate over total rate | how far out of tune, 0 to 1 |

Traffic and latency are taken relative to their typical value (the median over the rendered
period, or over the last 30 minutes for the live page) so the music does not depend on how large
the service is. The error ratio is absolute: a service with 15 percent errors is badly wrong
whatever its history.

### What is heard

* The harmony is a four-chord loop in D dorian, changing every two bars, whatever the data does.
  Calm music is therefore always consonant, and any dissonance is information.
* The pulse is a bell. Its onsets are spread evenly over eight slots (a Euclidean rhythm), its
  pitches walk the scale near the current chord, and the walk is seeded by the absolute bar index
  so that a bar sounds the same in the live page and in an offline rendering of the same period.
* Latency lowers the melody by up to an octave and adds notes to the chord, from three to six.
* Errors add, in order: a detuned twin of each chord note (38 to 49 cents sharp or flat at the worst, which beats),
  a minor second above the root, a tritone above the root, bells that wander off the scale by a
  semitone, and a slightly sharp copy of the bass.
* With no traffic, or no data, nothing plays.

Each bar also gets a plain-language description from the same numbers (`Mood::describe`), which
the page shows and announces. The web page therefore never has to interpret the data itself.

### Rendering

The notes are rendered by an additive synthesiser: sine partials, a raised-cosine attack, an
optional exponential decay and a raised-cosine release, so no note starts or stops with a step.
Sines come from a rotating phasor. The mix passes through a Freeverb-style room and a soft limiter
that stays below 0.95.

**Determinism.** The standard library's `sin`, `exp` and `ln` call the platform's math library,
whose last bits vary. The audio path therefore uses `music::math`, which builds sine, exponential,
logarithm and tanh from `+ - * /` and bit manipulation only, accurate to about 1e-11. A test pins
a checksum of the rendered samples. The simulated service uses the same functions, so the
excerpt in `assets/` can be reproduced exactly.

**The page.** The page receives the score and the instrument definitions as JSON and plays them
with the Web Audio API, using the same envelope formula. The mapping from metrics to notes is not
duplicated in JavaScript. The page's room (a convolution with generated noise) and limiter differ
from the renderer's, so it sounds like the same piece but is not sample-identical.

### The `Voice` trait

```rust
pub trait Voice {
    fn name(&self) -> &str;
    fn queries(&self) -> Vec<String>;
    fn events(&self, results: &[Vec<Series>], ctx: &Ctx<'_>) -> Vec<Event>;
}
```

A voice names the queries it listens to and receives one result per query, evaluated at the end
of each bar. `Ctx` gives it the scale, the bar length, per-bar access to a series
(`ctx.per_bar`), a seeded random generator and the typical value of each query.
`examples/queue_voice.rs` adds a voice for a queue-depth gauge to the standard arrangement.

## Threat model

Protected: a process that exposes its API to hostile local or remote input should not crash,
exhaust memory, or read or write outside its data directory because of what it receives. The
inputs are scrape responses, pushed bodies, query strings, HTTP requests, configuration, and the
data directory itself. Sizes, counts and time are bounded at each boundary, parsers return errors
instead of panicking, and the crate forbids `unsafe`.

Not protected:

* There is no authentication or TLS. The server binds to 127.0.0.1 by default and warns when
  asked to bind elsewhere. Put a reverse proxy in front of it if it must be reachable.
* A person who can write to the data directory can corrupt or replace data. Checksums detect
  accidental damage, not tampering.
* Any client that can reach the API can push data, run queries within the limits, and ask for
  renderings (one at a time, at most 120 seconds).
* Scrape targets are fetched over plain HTTP from whatever address the configuration names.
* There has been no independent security audit.
