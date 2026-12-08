#!/usr/bin/env bash
# Run cargo-mutants on the core files listed in .cargo/mutants.toml.
#   --diff      Only mutate lines changed vs origin/${BASE:-$GITHUB_BASE_REF}.
#   SHARD=k/n   Run one 0-based slice.

set -euo pipefail

export PROPTEST_CASES="${PROPTEST_CASES:-64}"
export LIO_LIFECYCLE_DEPTH="${LIO_LIFECYCLE_DEPTH:-4}"
# A mutant only has to make a test fail. Shrinking the failing case reruns
# it hundreds of times, and a mutant that leaves operations unreported makes
# every dropped driver wait out its shutdown grace.
export PROPTEST_MAX_SHRINK_ITERS="${PROPTEST_MAX_SHRINK_ITERS:-0}"
export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"

# A mutant can loop while allocating. Cap each process at 8 GiB so that
# test fails instead of taking the runner down.
if [[ "$(uname -s)" == "Linux" ]]; then
  ulimit -v 8388608
fi

args=(-p lio-core -p lio --no-shuffle --jobs 2)

if [[ "${1:-}" == "--diff" ]]; then
  base="${BASE:-${GITHUB_BASE_REF:-}}"
  if [[ -z "${base}" ]]; then
    echo "Set BASE to the branch to diff against. CI sets GITHUB_BASE_REF." >&2
    exit 1
  fi
  diff_file="$(mktemp)"
  trap 'rm -f "${diff_file}"' EXIT
  git diff --find-copies-harder -M30% -C30% "origin/${base}...HEAD" > "${diff_file}"
  args+=(--in-diff "${diff_file}")
elif [[ -n "${SHARD:-}" ]]; then
  args+=(--shard "${SHARD}")
fi

cargo mutants "${args[@]}"
