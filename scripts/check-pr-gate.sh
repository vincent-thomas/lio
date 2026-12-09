#!/usr/bin/env bash
# Verifies whether a PR diff is eligible for blind automerge or requires human
# review. Fails (exit 1) if the diff:
#   1. Touches protected oracle/CI/lint/test-harness paths.
#   2. Reduces the count of #[test], #[kani::proof], or assert! macros in any Rust file.
#   3. Adds or modifies `unsafe` blocks/fns/impls/traits in non-test Rust code.
#
# Usage:
#   scripts/check-pr-gate.sh [--base <git-ref>]

set -euo pipefail

base=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --base)
      base="${2:?missing value for --base}"
      shift 2
      ;;
    -h|--help)
      sed -n '2,10p' "$0"
      exit 0
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

if [[ -z "${base}" ]]; then
  if [[ -n "${BASE:-}" ]]; then
    base="${BASE}"
  elif [[ -n "${GITHUB_BASE_REF:-}" ]]; then
    base="origin/${GITHUB_BASE_REF}"
  else
    base="origin/main"
  fi
fi

range="${base}...HEAD"
changed_files="$(git diff --name-only "${range}")"

if [[ -z "${changed_files}" ]]; then
  echo "gate-guard: empty diff against ${base}; eligible for automerge."
  exit 0
fi

failed=0

report_fail() {
  local file="$1"
  local msg="$2"
  echo "::error file=${file}::gate-guard: ${msg}"
  failed=1
}

# 1. Protected oracle paths.
while IFS= read -r file; do
  [[ -n "${file}" ]] || continue
  case "${file}" in
    .github/*|xtask/*|scripts/*|.cargo/mutants.toml|Cargo.toml|deny.toml|clippy.toml|rust-toolchain.toml|lio-test/*)
      report_fail "${file}" "protected oracle/CI path modified; requires human review"
      ;;
  esac
done <<< "${changed_files}"

# 2. Test / proof / assertion count regression in any Rust file.
while IFS= read -r file; do
  [[ "${file}" == *.rs ]] || continue
  diff_out="$(git diff --unified=0 "${range}" -- "${file}")"
  [[ -n "${diff_out}" ]] || continue

  added_tests="$(printf '%s\n' "${diff_out}" | grep -cE '^\+[[:space:]]*#\[(test|kani::proof)\]' || true)"
  removed_tests="$(printf '%s\n' "${diff_out}" | grep -cE '^-[[:space:]]*#\[(test|kani::proof)\]' || true)"
  if (( removed_tests > added_tests )); then
    report_fail "${file}" "test/proof count decreased (-${removed_tests}/+${added_tests}); requires human review"
  fi

  added_asserts="$(printf '%s\n' "${diff_out}" | grep -cE '^\+[^+].*\bassert(_eq|_ne)?!' || true)"
  removed_asserts="$(printf '%s\n' "${diff_out}" | grep -cE '^-[^-].*\bassert(_eq|_ne)?!' || true)"
  if (( removed_asserts > added_asserts )); then
    report_fail "${file}" "assertion count decreased (-${removed_asserts}/+${added_asserts}); requires human review"
  fi

  # 3. `unsafe` additions/modifications outside test files.
  case "${file}" in
    */tests/*|*/examples/*|*_test.rs|*/tests.rs)
      continue
      ;;
  esac

  unsafe_hits="$(printf '%s\n' "${diff_out}" \
    | grep -E '^[+-][^+-]' \
    | grep -vE '^[+-][[:space:]]*//' \
    | grep -E '\bunsafe[[:space:]]*(\{|fn\b|impl\b|trait\b)' || true)"
  if [[ -n "${unsafe_hits}" ]]; then
    report_fail "${file}" "unsafe code added or modified; requires human review"
  fi
done <<< "${changed_files}"

if (( failed != 0 )); then
  echo "gate-guard: human review required." >&2
  exit 1
fi

echo "gate-guard: diff against ${base} is safe-only and preserves test/oracle integrity."
