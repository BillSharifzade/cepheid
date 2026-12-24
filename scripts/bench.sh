#!/usr/bin/env bash
# Reproduces every performance figure in the README. Takes about two minutes, plus the first release build.
# Usage: scripts/bench.sh [--quick]
set -euo pipefail
cd "$(dirname "$0")/.."

# Data goes on the disk that holds the repository, not on a memory-backed /tmp, so that fsync
# costs what it costs.
export TMPDIR="$PWD/target/bench-data"
mkdir -p "$TMPDIR"
trap 'rm -rf "$TMPDIR"' EXIT

echo "## cepheid benchmark"
echo
echo "- date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "- machine: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2- | sed 's/^ //'), $(nproc) threads, $(awk '/MemTotal/ {printf "%.0f GiB", $2/1048576}' /proc/meminfo)"
echo "- kernel: $(uname -sr), rustc: $(rustc --version)"
echo "- data directory: $(df -T "$TMPDIR" | awk 'NR==2 {print $2 " on " $1}')"
echo "- load average before: $(cut -d' ' -f1-3 /proc/loadavg)"
echo "- command: cargo run --release --example bench -- $*"
echo

cargo run --release --quiet --example bench -- "$@"

echo
echo "- load average after: $(cut -d' ' -f1-3 /proc/loadavg)"
