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

verify_lio_core=false
pathspecs=()
if ((${#pkgs[@]} == 0)); then
  verify_lio_core=true
  pathspecs+=('*.rs')
else
  for pkg in "${pkgs[@]}"; do
    if [[ "$pkg" == "lio-core" ]]; then
      verify_lio_core=true
    else
      pathspecs+=("${pkg}/*.rs")
    fi
  done
fi

ran_any=false
if [[ "$verify_lio_core" == true ]]; then
  if git grep --untracked -nE '(^|[^:])\b(assume|admit)\s*\(' -- 'lio-core/src/*.rs' 'lio-core/src/**/*.rs'; then
    echo "error: assume()/admit() forbidden in lio-core/src" >&2
    exit 1
  fi
  echo "verus: lio-core/src/lib.rs"
  "$VERUS" --crate-type=lib --edition=2024 --no-external-by-default lio-core/src/lib.rs
  ran_any=true
fi

files=()
if ((${#pathspecs[@]} > 0)); then
  while IFS= read -r file; do
    [[ -n "$file" ]] || continue
    [[ "$file" == lio-core/* ]] && continue
    files+=("$file")
  done < <(git grep -l 'verus_keep_ghost' -- "${pathspecs[@]}" 2>/dev/null | sort)
fi

if ((${#files[@]} == 0)) && [[ "$ran_any" == false ]]; then
  if ((${#pkgs[@]} == 0)); then
    echo "No Verus-annotated Rust files found" >&2
    exit 1
  fi
  echo "No Verus-annotated Rust files in requested package(s)"
  exit 0
fi

for file in "${files[@]+"${files[@]}"}"; do
  if git grep -nE '(^|[^:])\b(assume|admit)\s*\(' -- "$file"; then
    echo "error: assume()/admit() forbidden in $file" >&2
    exit 1
  fi
  echo "verus: $file"
  "$VERUS" --crate-type=lib --edition=2024 --no-external-by-default "$file"
done
