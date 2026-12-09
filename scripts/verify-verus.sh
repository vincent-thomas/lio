#!/usr/bin/env bash
set -euo pipefail

VERUS="${VERUS:-verus}"
if ! command -v "$VERUS" >/dev/null 2>&1; then
  echo "verus not found on PATH (set VERUS=/path/to/verus)" >&2
  exit 1
fi

pkgs=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    -p|--package)
      pkgs+=("${2:?missing package name after $1}")
      shift 2
      ;;
    -p=*|--package=*)
      pkgs+=("${1#*=}")
      shift
      ;;
    *)
      echo "unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

pathspecs=()
if ((${#pkgs[@]} == 0)); then
  pathspecs+=('*.rs')
else
  for pkg in "${pkgs[@]}"; do
    pathspecs+=("${pkg}/*.rs")
  done
fi

files=()
while IFS= read -r file; do
  [[ -n "$file" ]] || continue
  files+=("$file")
done < <(git grep -l 'verus_keep_ghost' -- "${pathspecs[@]}" 2>/dev/null | sort)

if ((${#files[@]} == 0)); then
  if ((${#pkgs[@]} == 0)); then
    echo "No Verus-annotated Rust files found" >&2
    exit 1
  fi
  echo "No Verus-annotated Rust files in requested package(s)"
  exit 0
fi

for file in "${files[@]}"; do
  echo "verus: $file"
  "$VERUS" --crate-type=lib "$file"
done
