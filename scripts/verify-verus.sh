#!/usr/bin/env bash
set -euo pipefail

VERUS="${VERUS:-verus}"
if ! command -v "$VERUS" >/dev/null 2>&1; then
  echo "verus not found on PATH (set VERUS=/path/to/verus)" >&2
  exit 1
fi

"$VERUS" --crate-type=lib lio-dns/src/proto_wire.rs
"$VERUS" --crate-type=lib lio-backends/src/pollingv2/interest.rs
"$VERUS" --crate-type=lib lio-backends/src/pollingv2/registration_math.rs
"$VERUS" --crate-type=lib lio-core/src/slab_state.rs
"$VERUS" --crate-type=lib lio-core/src/time/wheel_math.rs
"$VERUS" --crate-type=lib lio-core/src/time/time_state.rs
"$VERUS" --crate-type=lib lio-core/src/time/instant_math.rs
"$VERUS" --crate-type=lib lio-core/src/model/timed_state.rs
"$VERUS" --crate-type=lib lio-core/src/backend/sys_valid.rs
"$VERUS" --crate-type=lib lio-core/src/api/accept_multi_state.rs
"$VERUS" --crate-type=lib lio-core/src/api/recv_multi_state.rs
"$VERUS" --crate-type=lib lio-core/src/chain_state.rs
"$VERUS" --crate-type=lib lio-core/src/driver/op_flags.rs
