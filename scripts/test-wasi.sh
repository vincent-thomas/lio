#!/usr/bin/env bash
# Tests on WASI, under wasmtime.
#
# 1. lio-core, lio-backends (lio-backends/src/wasi/tests.rs), and lio tests
#    that build for wasm32-wasip3 without std descriptor fixtures.
# 2. The lio-wasi examples, which assert what each operation did and use
#    nothing but lio-wasi for I/O, and examples/wasi, which drives the
#    backend through lio's own API.
#
# A failed assertion aborts: wasm32-wasip3 does not unwind. Tests that catch
# a panic are ignored there (`not(panic = "unwind")`).
#
# Needs the wasm32-wasip3 Rust target and wasmtime (both from mise).

set -euo pipefail

target="wasm32-wasip3"

# The lio-wasi examples do their I/O through lio-wasi alone: no std I/O, and
# no direct use of the wasip3 bindings.
banned='wasip3(::|;| as )|std::(io|fs|net|env)\b|\b(e?print(ln)?|dbg)!'
if grep -rnE "${banned}" lio-wasi/examples; then
  echo "lio-wasi examples must not use std I/O or the wasip3 crate."
  exit 1
fi

cargo build -p lio-wasi --examples --target "${target}"
cargo build -p lio-wasi-example --target "${target}"

out="${CARGO_TARGET_DIR:-target}/${target}/debug/examples"
scratch="$(mktemp -d)"
trap 'rm -rf "${scratch}"' EXIT

# The integration tests that build for WASI. The others share fixtures that
# turn std files and sockets into resources, which WASI cannot do.
tests=(callbacks capacity global model)

mkdir -p "${scratch}/tests/tmp"
echo "--- lio-core tests"
CARGO_TARGET_WASM32_WASIP3_RUNNER="wasmtime run -S p3" \
  cargo test -p lio-core --target "${target}" --lib --test no_global_alloc
echo "--- lio-backends tests"
CARGO_TARGET_WASM32_WASIP3_RUNNER="wasmtime run -S p3 -S inherit-network --dir ${scratch}/tests::/ --env TMPDIR=/tmp" \
  cargo test -p lio-backends --target "${target}" --lib
echo "--- lio tests"
CARGO_TARGET_WASM32_WASIP3_RUNNER="wasmtime run -S p3 -S inherit-network --dir ${scratch}/tests::/ --env TMPDIR=/tmp" \
  cargo test -p lio --features high --target "${target}" --lib \
  "${tests[@]/#/--test=}"

run() {
  local name="$1"
  shift
  echo "--- ${name}"
  wasmtime run -S p3 "$@" "${out}/${name}.wasm"
}

printf 'hello' | run stdin_count
printf 'through the host\n' | run pipe
run timer </dev/null

mkdir "${scratch}/fs"
run fs_ops --dir "${scratch}/fs::/" </dev/null
if [ -n "$(ls -A "${scratch}/fs")" ]; then
  echo "fs_ops left files behind:"
  ls -A "${scratch}/fs"
  exit 1
fi

mkdir "${scratch}/read"
printf 'twelve bytes' >"${scratch}/read/file.txt"
echo "--- open_read"
read_out="$(wasmtime run -S p3 --dir "${scratch}/read::/" \
  "${out}/open_read.wasm" file.txt </dev/null)"
echo "${read_out}"
grep -q '^file.txt: 12 bytes$' <<<"${read_out}"

run sockets -S inherit-network -S allow-ip-name-lookup </dev/null

mkdir "${scratch}/lio"
echo "--- lio backend"
wasmtime run -S p3 -S inherit-network --dir "${scratch}/lio::/" \
  "${out}/../lio-wasi-example.wasm" </dev/null
if [ -n "$(ls -A "${scratch}/lio")" ]; then
  echo "the lio example left files behind:"
  ls -A "${scratch}/lio"
  exit 1
fi

echo "wasi: every example passed."
