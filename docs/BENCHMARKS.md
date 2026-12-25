# Benchmarks

`scripts/bench.sh` runs `cargo run --release --example bench` and prints every table below, with the machine and the load average. The measurement takes about two minutes, plus the release build the first time. `scripts/bench.sh --quick` runs a smaller version.

## Conditions of the figures below

* Machine: 13th Gen Intel Core i7-13620H laptop, 15 GiB of memory, Linux 7.3.9, Rust 1.100.1.
* The benchmark ran on 10 threads (CPUs 0 to 9, five performance cores), on mains power, at commit `8233fa1`. Other programs used about 1% of the processor.
* The data directory was on a btrfs partition on NVMe, not on a memory-backed `/tmp`, so fsync has a real cost.
* Sizes and memory do not depend on load. Timings do: with every core of the same machine busy, ingest was 15% to 41% slower and the median query took 1.2 to 2 times as long.

## Storage

Data set A is the demo service, scraped every 2 seconds for 2 hours: 52 series, 187,252 samples. Data set B is 10,000 synthetic series (half counters that grow by 0 to 40 per scrape, half gauges that move by hundredths) with 360 samples each at 10 seconds.

| data set | bytes per sample |
|---|---|
| A, in block files, including the index | 2.38 |
| A, last hour, encoded chunks in memory only | 2.00 |
| B, in block files, including the index | 4.48 |

A is smooth and regular, which is the good case for this encoding. B is noisier and shows a more typical cost. The raw size of a sample is 16 bytes.

## Ingest

120 scrapes of data set B (20 minutes of data, so no block is written during the measurement).

| path | batch size | samples per second |
|---|---|---|
| by label set, no fsync | 10,000 | 4,792,000 |
| by series reference, no fsync | 10,000 | 18,472,000 |
| by label set, fsync after every batch | 10,000 | 2,999,000 |
| by label set, fsync after every batch | 500 | 810,000 |
| by label set, no fsync | 500 | 5,163,000 |

"By label set" looks each series up from its labels, which is what a scraper does. "By series reference" skips that lookup, which is what a client that keeps ids can do. Recovery replayed a log of 1.2 million samples in 0.09 seconds.

## Queries

Median and 99th percentile of repeated runs, with the data in memory or in block files already written.

| query | points returned | p50 ms | p99 ms |
|---|---|---|---|
| `sum(rate(http_requests_total[1m]))`, 1 h at 15 s, set A | 241 | 0.43 | 0.54 |
| `sum by (route) (rate(http_requests_total[1m]))`, 1 h at 15 s, set A | 723 | 0.46 | 0.55 |
| `histogram_quantile(0.95, sum by (le) (rate(..._bucket[1m])))`, 1 h at 15 s, set A | 241 | 2.18 | 2.38 |
| `http_requests_total{code="500"}`, 2 h at 60 s, set A | 363 | 0.25 | 0.31 |
| `sum(rate(bench_requests_total[5m]))`, 5,000 series, last 10 min at 30 s, set B | 21 | 27.23 | 29.35 |
| `bench_temperature{id="7"}`, one series, 1 h at 30 s, set B | 121 | 0.01 | 0.03 |

## Memory

100,000 series with five labels each and ten samples each: resident memory grew by 56 MiB, which is 583 bytes per series. The series count limit is 500,000 by default, which would be about 280 MiB at this size. Longer label values and more samples cost more.
