#!/usr/bin/env bash
set -euo pipefail

VERUS="${VERUS:-verus}"
if ! command -v "$VERUS" >/dev/null 2>&1; then
  echo "verus not found on PATH (set VERUS=/path/to/verus)" >&2
  exit 1
fi

files=()
while IFS= read -r file; do
  [[ -n "$file" ]] || continue
  files+=("$file")
done < <(git grep -l 'verus_keep_ghost' -- '*.rs' | sort)

if ((${#files[@]} == 0)); then
  echo "No Verus-annotated Rust files found" >&2
  exit 1
fi

for file in "${files[@]}"; do
  echo "verus: $file"
  "$VERUS" --crate-type=lib "$file"
done
