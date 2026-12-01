#!/usr/bin/env bash
# Tests lio-wasi-host: formatting, clippy, unit/integration/doc tests,
# WASI 0.3 guests on lio-wasi-run, bench-guest workloads, and e2e tests.
#
# Needs the wasm32-wasip3 Rust target (installed by mise).

set -euo pipefail

target="wasm32-wasip3"

echo "--- fmt"
cargo fmt --manifest-path lio-wasi-host/Cargo.toml --check
cargo fmt --manifest-path lio-wasi-host/guest/Cargo.toml --check

echo "--- clippy"
RUSTFLAGS="-Dwarnings" cargo clippy --manifest-path lio-wasi-host/Cargo.toml --all-targets

echo "--- cargo test (unit, integration, doc)"
cargo test --manifest-path lio-wasi-host/Cargo.toml

echo "--- build runner and wasm guests"
cargo build --manifest-path lio-wasi-host/Cargo.toml --bin lio-wasi-run
cargo build --manifest-path lio-wasi-host/guest/Cargo.toml --target "${target}"
cargo build -p lio-wasi --examples --target "${target}"
cargo build -p lio-wasi-example --target "${target}"

host_out="${CARGO_TARGET_DIR:-lio-wasi-host/target}/debug"
guest_out="${CARGO_TARGET_DIR:-lio-wasi-host/guest/target}/${target}/debug"
wasi_out="${CARGO_TARGET_DIR:-target}/${target}/debug"
runner="${host_out}/lio-wasi-run"
bench_guest="${guest_out}/bench-guest.wasm"

scratch="$(mktemp -d)"
trap 'rm -rf "${scratch}"' EXIT

run_example() {
  local name="$1"
  shift
  echo "--- example: ${name}"
  "${runner}" "$@" "${wasi_out}/examples/${name}.wasm"
}

printf 'hello' | run_example stdin_count
printf 'through the host\n' | run_example pipe
run_example timer </dev/null

mkdir "${scratch}/fs"
run_example fs_ops --dir "${scratch}/fs::/" </dev/null
if [ -n "$(ls -A "${scratch}/fs")" ]; then
  echo "fs_ops left files behind:"
  ls -A "${scratch}/fs"
  exit 1
fi

mkdir "${scratch}/read"
printf 'twelve bytes' >"${scratch}/read/file.txt"
echo "--- example: open_read"
read_out="$("${runner}" --dir "${scratch}/read::/" \
  "${wasi_out}/examples/open_read.wasm" file.txt </dev/null)"
echo "${read_out}"
grep -q '^file.txt: 12 bytes$' <<<"${read_out}"

run_example sockets --inherit-network --allow-ip-name-lookup </dev/null

mkdir "${scratch}/lio"
echo "--- example: lio-wasi-example"
"${runner}" --inherit-network --dir "${scratch}/lio::/" \
  "${wasi_out}/lio-wasi-example.wasm" </dev/null
if [ -n "$(ls -A "${scratch}/lio")" ]; then
  echo "lio-wasi-example left files behind:"
  ls -A "${scratch}/lio"
  exit 1
fi

# Tiny fixtures for bench-guest workloads.
data="${scratch}/bench-data"
mkdir -p "${data}/many"
dd if=/dev/urandom of="${data}/big.bin" bs=1048576 count=2 2>/dev/null
head -c 4096 /dev/urandom >"${data}/small.txt"
(cd "${data}/many" && for i in $(seq 1 200); do : >"entry-${i}.txt"; done)

# Extracts a named counter from `--stats` output (`Stats { field: N, ... }`).
stat_field() {
  local line="$1"
  local field="$2"
  sed -nE "s/.*${field}: ([0-9]+).*/\1/p" <<<"${line}"
}

run_bench() {
  echo "--- bench-guest: $*"
  "${runner}" --inherit-network --dir "${data}::/" "${bench_guest}" "$@" </dev/null
}

run_bench read
run_bench write 2097152
run_bench smallw 300

echo "--- bench-guest: copy"
"${runner}" --stats --dir "${data}::/" "${bench_guest}" copy </dev/null 2>"${scratch}/copy.stats"
copy_stats="$(cat "${scratch}/copy.stats")"
echo "${copy_stats}"
cmp -s "${data}/big.bin" "${data}/copy.bin"
copy_reads_lent="$(stat_field "${copy_stats}" reads_lent)"
copy_reads_copied="$(stat_field "${copy_stats}" reads_copied)"
copy_writes_copied="$(stat_field "${copy_stats}" writes_copied)"
copy_writes_gathered="$(stat_field "${copy_stats}" writes_gathered)"
copy_flushes="$(stat_field "${copy_stats}" flushes)"
if [ "${copy_reads_lent}" -ne 0 ] || [ "${copy_reads_copied}" -ne 0 ] \
  || [ "${copy_writes_copied}" -ne 0 ] || [ "${copy_writes_gathered}" -ne 0 ] \
  || [ "${copy_flushes}" -ne 0 ]; then
  echo "copy did not use direct FileCopy: ${copy_stats}"
  exit 1
fi

echo "--- bench-guest: splice"
"${runner}" --stats --dir "${data}::/" "${bench_guest}" splice <"${data}/big.bin" 2>"${scratch}/splice.stats"
splice_stats="$(cat "${scratch}/splice.stats")"
echo "${splice_stats}"
cmp -s "${data}/big.bin" "${data}/spliced.bin"
splice_reads_lent="$(stat_field "${splice_stats}" reads_lent)"
splice_reads_copied="$(stat_field "${splice_stats}" reads_copied)"
splice_writes_copied="$(stat_field "${splice_stats}" writes_copied)"
splice_writes_lent="$(stat_field "${splice_stats}" writes_lent)"
copy_writes_lent="$(stat_field "${copy_stats}" writes_lent)"
# `bench-guest`'s final `println!` writes one lent line to stdout (same as `copy`);
# all spliced file data must be copied (`writes_copied > 0`) and never lent.
if [ "${splice_reads_lent}" -ne 0 ] || [ "${splice_reads_copied}" -le 0 ] \
  || [ "${splice_writes_copied}" -le 0 ] \
  || [ "${splice_writes_lent}" -gt "${copy_writes_lent}" ]; then
  echo "splice did not use copied host-to-host path: ${splice_stats}"
  exit 1
fi

run_bench seen 20
run_bench tcp 2097152
run_bench echo 200
run_bench conns 50
run_bench fan 5
run_bench burst 256
run_bench churn 50
run_bench stat 200
run_bench open 200
run_bench nofollow 200
run_bench small 200
run_bench list

echo "--- guest_e2e"
bench_guest_abs="$(cd "$(dirname "${bench_guest}")" && pwd)/$(basename "${bench_guest}")"
BENCH_GUEST="${bench_guest_abs}" \
  cargo test --manifest-path lio-wasi-host/Cargo.toml --test guest_e2e -- --ignored

echo "wasi-host: every check passed."
