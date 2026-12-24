#!/usr/bin/env bash
# Rebuilds assets/excerpt.wav and assets/excerpt.svg from the simulated service.
# Both files come from the same render: calm, then an incident, then recovery.
# The output is deterministic, so running this twice gives identical files.
set -euo pipefail
cd "$(dirname "$0")/.."

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
start=1700000000000

cargo build --release --quiet
bin=target/release/cepheid

# Four minutes of the demo service, one scrape every two seconds. The incident runs from
# 75 s to about 120 s, then decays.
"$bin" simulate --dir "$work/db" --start "$start" --duration 4m --interval 2s --seed 1 >/dev/null

# 160 s of data become ten 2-second bars (16 s of data per bar), mono, 12 kHz.
mkdir -p assets
"$bin" render --dir "$work/db" \
  --from $((start + 20000)) --to $((start + 180000)) \
  --duration 20 --bar 2 --rate 12000 --mono --tail 3 \
  --out assets/excerpt.wav --svg assets/excerpt.svg

ls -l assets/excerpt.wav assets/excerpt.svg
sha256sum assets/excerpt.wav
