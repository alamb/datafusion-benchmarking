#!/usr/bin/env bash
# Cache-aware benchmark data generation wrapper.
# Falls back to bench.sh data generation if no cache bucket is configured.
#
# Exits non-zero when data generation fails, so the runner stops before it
# runs any query on missing data.
set -euo pipefail

BENCH=$1
BENCH_DIR=$2
BUCKET="${DATA_CACHE_BUCKET:-}"

generate_data() {
  (cd "$BENCH_DIR" && ./bench.sh data "$BENCH")
}

if [ -z "$BUCKET" ]; then
  if ! generate_data; then
    echo "Data generation failed for $BENCH" >&2
    exit 1
  fi
  exit 0
fi

if bench-cache download "$BENCH" --bucket "$BUCKET" --data-dir "$BENCH_DIR/data"; then
  echo "Cache HIT: $BENCH"
else
  echo "Cache MISS: $BENCH"
  # Upload only complete data. A failed generation must not leave a cache
  # marker, or every later run would get a "hit" on incomplete data.
  if ! generate_data; then
    echo "Data generation failed for $BENCH; skipping cache upload" >&2
    exit 1
  fi
  bench-cache upload "$BENCH" --bucket "$BUCKET" --data-dir "$BENCH_DIR/data" || true
fi
