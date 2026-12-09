#!/usr/bin/env bash
set -euo pipefail

VERUS="${VERUS:-verus}"
if ! command -v "$VERUS" >/dev/null 2>&1; then
  echo "verus not found on PATH (set VERUS=/path/to/verus)" >&2
  exit 1
fi

"$VERUS" --crate-type=lib lio-core/src/slab_state.rs
"$VERUS" --crate-type=lib lio-core/src/time/time_state.rs
"$VERUS" --crate-type=lib lio-core/src/driver/op_state.rs
