#!/usr/bin/env bash
# Verifies whether a PR diff is eligible for blind automerge or requires human
# review. Fails (exit 1) if the diff:
#   1. Touches protected oracle/CI/lint/test-harness paths.
#   2. Modifies or deletes any existing test/proof code (append-only tests/proofs),
#      or adds #[ignore] / #[cfg(any())].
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
merge_base="$(git merge-base "${base}" HEAD)"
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
    .github/*|xtask/*|scripts/*|.cargo/*|Cargo.toml|*/Cargo.toml|Cargo.lock|deny.toml|clippy.toml|rust-toolchain.toml|lio-test/*|build.rs|*/build.rs)
      report_fail "${file}" "protected oracle/CI path modified; requires human review"
      ;;
  esac
done <<< "${changed_files}"

# 2. Existing tests and proofs are append-only in any Rust file.
while IFS= read -r file; do
  [[ "${file}" == *.rs ]] || continue
  diff_out="$(git diff --unified=0 "${range}" -- "${file}")"
  [[ -n "${diff_out}" ]] || continue

  if grep -qE '^\+[[:space:]]*#\[(ignore\b|cfg\((any\(([[:space:]]*false[[:space:]]*)?\)|false|not\(all\(\)\))\)|cfg_attr\([^]]*\bignore\b)' <<< "${diff_out}"; then
    report_fail "${file}" "test disabled with #[ignore] or never-true #[cfg(...)]; requires human review"
  fi

  is_test_file=0
  case "${file}" in
    */tests/*|*_test.rs|*/tests.rs)
      is_test_file=1
      ;;
  esac

  if git cat-file -e "${merge_base}:${file}" 2>/dev/null; then
    if (( is_test_file )) && grep -qE '^-[^-]' <<< "${diff_out}"; then
      report_fail "${file}" "existing test file modified or deleted (tests are append-only); requires human review"
    else
      old_hunks="$(awk '
        /^@@ / {
          if (cur_start != "") {
            printf "%s:%s:%d ", cur_start, cur_count, last_added_is_attr
          }
          h = $0
          sub(/^@@ -/, "", h)
          sub(/ \+.*/, "", h)
          n = split(h, sc, ",")
          cur_start = sc[1]
          cur_count = (n == 2 ? sc[2] : "1")
          last_added_is_attr = 0
          next
        }
        /^\+[^+]/ {
          s = substr($0, 2)
          sub(/\/\/.*/, "", s)
          gsub(/^[[:space:]]+|[[:space:]]+$/, "", s)
          if (s != "") {
            if (s ~ /[};]$/) last_added_is_attr = 0
            else if (s ~ /^#\[/) last_added_is_attr = 1
          }
        }
        END {
          if (cur_start != "") {
            printf "%s:%s:%d ", cur_start, cur_count, last_added_is_attr
          }
        }
      ' <<< "${diff_out}")"
      if git show "${merge_base}:${file}" | awk -v hunks="${old_hunks}" -v is_test_file="${is_test_file}" '
      function strip_non_code(raw,    i, n, ch, nxt, out, in_str, in_chr) {
        out = ""
        in_str = 0
        in_chr = 0
        n = length(raw)
        for (i = 1; i <= n; i++) {
          ch = substr(raw, i, 1)
          nxt = (i < n ? substr(raw, i + 1, 1) : "")
          if (in_block_comment) {
            if (ch == "*" && nxt == "/") {
              in_block_comment = 0
              i++
            }
            continue
          }
          if (in_str) {
            if (ch == "\\") { i++; continue }
            if (ch == "\"") in_str = 0
            continue
          }
          if (in_chr) {
            if (ch == "\\") { i++; continue }
            if (ch == "\x27") in_chr = 0
            continue
          }
          if (ch == "/" && nxt == "/") break
          if (ch == "/" && nxt == "*") { in_block_comment = 1; i++; continue }
          if (ch == "\"") { in_str = 1; continue }
          if (ch == "\x27") {
            if (nxt == "\\" && i + 3 <= n && substr(raw, i + 3, 1) == "\x27") { i += 3; continue }
            if (i + 2 <= n && substr(raw, i + 2, 1) == "\x27") { i += 2; continue }
          }
          out = out ch
        }
        return out
      }
      function is_test_cfg(s) {
        if (s !~ /^[[:space:]]*#\[cfg\(/) return 0
        if (s ~ /not\([[:space:]]*(test|kani)[[:space:]]*\)/) return 0
        return (s ~ /(^|[^[:alnum:]_])(test|kani)([^[:alnum:]_]|$)/)
      }
      function starts_item_header(s) {
        return (s ~ /^[[:space:]]*(pub(\([^)]*\))?[[:space:]]+)?(default[[:space:]]+|const[[:space:]]+|async[[:space:]]+|unsafe[[:space:]]+|extern([[:space:]]+"[^"]*")?[[:space:]]+)*(fn|mod|impl|trait|struct|enum)([^[:alnum:]_]|$)/)
      }
      function has_preceding_attr_insert(from_ln, to_ln,    ln) {
        for (ln = from_ln; ln < to_ln; ln++) {
          if (ln in attr_inserted) return 1
        }
        return 0
      }
      BEGIN {
        n = split(hunks, parts, " ")
        for (i = 1; i <= n; i++) {
          if (parts[i] == "") continue
          split(parts[i], sc, ":")
          start = sc[1] + 0
          count = (sc[2] == "" ? 1 : sc[2] + 0)
          attr_ins = (sc[3] == "1")
          if (count == 0) {
            inserted[start] = 1
            if (attr_ins) attr_inserted[start] = 1
          } else {
            for (ln = start; ln < start + count; ln++) deleted[ln] = 1
          }
        }
        in_block_comment = 0
        in_cfg_attr = 0; cfg_buf = ""; cfg_brackets = 0; cfg_start_ln = 0; cfg_prev_code_line = 0
        in_mod = 0; mod_pending = 0; mod_pending_is_item = 0; mod_depth = 0
        in_item = 0; item_pending = 0; item_depth = 0
        last_code_line = 0
        found = 0
      }
      {
        if (found) next
        line = strip_non_code($0)
        opens = gsub(/\{/, "{", line)
        closes = gsub(/\}/, "}", line)

        completed_cfg = 0
        if (in_cfg_attr) {
          cfg_buf = cfg_buf " " line
          cfg_brackets += gsub(/\[/, "[", line) - gsub(/\]/, "]", line)
          if (cfg_brackets <= 0) {
            in_cfg_attr = 0
            completed_cfg = is_test_cfg(cfg_buf)
          }
        } else if (!is_test_file && !in_mod && !mod_pending && line ~ /^[[:space:]]*#\[cfg\(/) {
          cfg_buf = line
          cfg_brackets = gsub(/\[/, "[", line) - gsub(/\]/, "]", line)
          cfg_start_ln = NR
          cfg_prev_code_line = last_code_line
          if (cfg_brackets <= 0) {
            completed_cfg = is_test_cfg(cfg_buf)
          } else {
            in_cfg_attr = 1
          }
        }

        line_in_mod = is_test_file
        if (!is_test_file) {
          if (in_mod) {
            line_in_mod = 1
            mod_depth += opens - closes
            if (mod_depth <= 0) { in_mod = 0; mod_depth = 0 }
          } else if (mod_pending) {
            line_in_mod = 1
            if (starts_item_header(line)) mod_pending_is_item = 1
            if (opens > 0) {
              in_mod = 1; mod_pending = 0; mod_pending_is_item = 0; mod_depth = opens - closes
              if (mod_depth <= 0) { in_mod = 0; mod_depth = 0 }
            } else if (line ~ /;/ || (!mod_pending_is_item && line ~ /,[[:space:]]*$/)) {
              mod_pending = 0; mod_pending_is_item = 0
            }
          } else if (completed_cfg) {
            line_in_mod = 1
            if (has_preceding_attr_insert(cfg_prev_code_line, cfg_start_ln)) found = 1
            for (ln = cfg_start_ln; ln <= NR; ln++) {
              if (ln in deleted) found = 1
              if (ln < NR && (ln in inserted)) found = 1
            }
            if (starts_item_header(line)) mod_pending_is_item = 1
            if (opens > 0) {
              in_mod = 1; mod_pending_is_item = 0; mod_depth = opens - closes
              if (mod_depth <= 0) { in_mod = 0; mod_depth = 0 }
            } else if (line !~ /;/ && (mod_pending_is_item || line !~ /,[[:space:]]*$/)) {
              mod_pending = 1
            } else {
              mod_pending_is_item = 0
            }
          }
          if (mod_pending && (NR in attr_inserted)) {
            found = 1
          }
        }

        line_in_item = 0
        item_closed_here = 0
        if (in_item) {
          line_in_item = 1
          item_depth += opens - closes
          if (item_depth <= 0) { in_item = 0; item_depth = 0; item_closed_here = 1 }
        } else if (item_pending) {
          line_in_item = 1
          if (opens > 0) {
            in_item = 1; item_pending = 0; item_depth = opens - closes
            if (item_depth <= 0) { in_item = 0; item_depth = 0; item_closed_here = 1 }
          } else if (line ~ /;/) {
            item_pending = 0
          }
        } else if (line ~ /^[[:space:]]*#\[(test|kani::proof|kani::proof_for_contract\()/) {
          line_in_item = 1
          if (has_preceding_attr_insert(last_code_line, NR)) found = 1
          if (opens > 0) {
            in_item = 1; item_depth = opens - closes
            if (item_depth <= 0) { in_item = 0; item_depth = 0; item_closed_here = 1 }
          } else if (line !~ /;/) {
            item_pending = 1
          }
        }

        if ((line_in_mod || line_in_item) && (NR in deleted)) {
          found = 1
        }
        if (line_in_item && !item_closed_here && (NR in inserted)) {
          found = 1
        }
        if (line ~ /[^[:space:]]/) {
          last_code_line = NR
        }
      }
      END { exit(found ? 0 : 1) }
    '; then
        report_fail "${file}" "existing test/proof modified or deleted (tests are append-only); requires human review"
      fi
    fi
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
    | grep -E '(\bunsafe[[:space:]]*(\{|fn\b|impl\b|trait\b|extern\b)|#\[unsafe\()' || true)"
  if [[ -n "${unsafe_hits}" ]]; then
    report_fail "${file}" "unsafe code added or modified; requires human review"
  elif [[ -f "${file}" ]]; then
    hunks="$(printf '%s\n' "${diff_out}" \
      | sed -nE 's/^@@ -[0-9]+(,[0-9]+)? \+([0-9]+)(,([0-9]+))? @@.*/\2:\4/p' \
      | tr '\n' ' ')"
    if awk -v hunks="${hunks}" '
    BEGIN {
      n = split(hunks, parts, " ")
      for (i = 1; i <= n; i++) {
        if (parts[i] == "") continue
        split(parts[i], sc, ":")
        start = sc[1] + 0
        count = (sc[2] == "" ? 1 : sc[2] + 0)
        if (count == 0) {
          changed[start] = 1
        } else {
          for (ln = start; ln < start + count; ln++) changed[ln] = 1
        }
      }
      in_unsafe = 0
      pending = 0
      depth = 0
    }
    {
      line = $0
      sub(/\/\/.*/, "", line)
      opens = gsub(/\{/, "{", line)
      closes = gsub(/\}/, "}", line)

      line_unsafe = 0
      if (in_unsafe) {
        line_unsafe = 1
        depth += opens - closes
        if (depth <= 0) {
          in_unsafe = 0
          depth = 0
        }
      } else if (pending) {
        line_unsafe = 1
        if (opens > 0) {
          in_unsafe = 1
          pending = 0
          depth = opens - closes
          if (depth <= 0) {
            in_unsafe = 0
            depth = 0
          }
        } else if (line ~ /;/) {
          pending = 0
        }
      } else if (line ~ /(^|[^[:alnum:]_])unsafe[[:space:]]*(\{|fn([^[:alnum:]_]|$)|impl([^[:alnum:]_]|$)|trait([^[:alnum:]_]|$)|extern([^[:alnum:]_]|$))|#\[unsafe\(/) {
        line_unsafe = 1
        if (opens > 0) {
          in_unsafe = 1
          depth = opens - closes
          if (depth <= 0) {
            in_unsafe = 0
            depth = 0
          }
        } else if (line !~ /;/ && line !~ /#\[unsafe\(/) {
          pending = 1
        }
      }

      if (line_unsafe && (NR in changed)) {
        found = 1
        exit 0
      }
    }
    END { exit(found ? 0 : 1) }
  ' "${file}"; then
      report_fail "${file}" "edit inside unsafe block/item; requires human review"
    fi
    if grep -qE '(verus_keep_ghost|verus_spec|verus_verify|verus!)' "${file}" 2>/dev/null \
      || printf '%s\n' "${diff_out}" | grep -qE '^[+-][^+-].*(verus_keep_ghost|verus_spec|verus_verify|verus!)'; then
      report_fail "${file}" "Verus-verified module or proof modified; requires human review"
    fi
  fi
done <<< "${changed_files}"

if (( failed != 0 )); then
  echo "gate-guard: human review required." >&2
  exit 1
fi

echo "gate-guard: diff against ${base} is safe-only and preserves test/oracle integrity."
