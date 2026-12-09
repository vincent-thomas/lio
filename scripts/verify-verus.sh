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
  if git grep -nE '(^|[^:])\b(assume|admit)\s*\(' -- 'lio-core/src/*.rs' 'lio-core/src/**/*.rs'; then
    echo "error: assume()/admit() forbidden in lio-core/src" >&2
    exit 1
  fi
  if python3 -c '
import glob, re, sys

def strip_comments_and_strings(src):
    out, i, n = [], 0, len(src)
    while i < n:
        c = src[i]
        if c == "/" and i + 1 < n and src[i + 1] == "/":
            while i < n and src[i] != "\n":
                i += 1
        elif c == "/" and i + 1 < n and src[i + 1] == "*":
            depth, i = 1, i + 2
            while i < n and depth > 0:
                if src[i:i+2] == "/*": depth += 1; i += 2
                elif src[i:i+2] == "*/": depth -= 1; i += 2
                else:
                    if src[i] == "\n": out.append("\n")
                    i += 1
        elif (c == "r" or (c in ("b", "c") and i + 1 < n and src[i + 1] == "r")) and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
            j = i + (1 if c == "r" else 2)
            hashes = 0
            while j < n and src[j] == "#":
                hashes += 1; j += 1
            if j < n and src[j] == "\"":
                out.append("\""); i = j + 1
                end = "\"" + "#" * hashes
                while i < n and src[i:i+len(end)] != end:
                    if src[i] == "\n": out.append("\n")
                    i += 1
                if i < n:
                    out.append("\""); i += len(end)
            else:
                out.append(c); i += 1
        elif c == "\"":
            out.append("\""); i += 1
            while i < n:
                if src[i] == "\\": i += 2
                elif src[i] == "\"": out.append("\""); i += 1; break
                else:
                    if src[i] == "\n": out.append("\n")
                    i += 1
        elif c == "\x27" and i + 2 < n and (src[i + 1] == "\\" or src[i + 2] == "\x27"):
            out.append("\x27\x27"); i += 1
            if i < n and src[i] == "\\": i += 2
            while i < n and src[i] != "\x27" and src[i] != "\n": i += 1
            if i < n and src[i] == "\x27": i += 1
        else:
            out.append(c); i += 1
    return "".join(out)

def skip_one_attr(s, pos):
    n = len(s)
    if pos >= n or s[pos] != "#":
        return None
    j = pos + 1
    while j < n and s[j].isspace():
        j += 1
    if j >= n or s[j] != "[":
        return None
    depth, j = 1, j + 1
    while j < n and depth > 0:
        if s[j] == "[": depth += 1
        elif s[j] == "]": depth -= 1
        j += 1
    return j

def skip_ws_and_attrs(s, pos):
    n = len(s)
    while pos < n:
        while pos < n and s[pos].isspace():
            pos += 1
        nxt = skip_one_attr(s, pos)
        if nxt is not None:
            pos = nxt
        else:
            break
    return pos

bad = []
cfg_start = re.compile(r"#\s*\[\s*cfg\s*\(")
item_pat = re.compile(r"(?:vstd::prelude::)?verus!|(?:use|mod|pub|struct|enum|impl|fn|type|static|trait|union|extern)\b|(?:unsafe\s+(?:fn|impl|trait|extern)|async\s+(?:unsafe\s+)?fn|const\s+(?:unsafe\s+)?(?:fn|[A-Za-z_][A-Za-z0-9_]*))\b")
assert_pat = re.compile(r"assert(?:_eq|_ne)?!\s*\(")
for p in glob.glob("lio-core/src/**/*.rs", recursive=True):
    s = strip_comments_and_strings(open(p, encoding="utf-8").read())
    for m in cfg_start.finditer(s):
        attr_end = skip_one_attr(s, m.start())
        if attr_end is None:
            continue
        attr_body = s[m.start():attr_end]
        if not re.search(r"\bverus_keep_ghost\b", attr_body):
            continue
        is_not = bool(re.search(r"\bnot\s*\([^)]*\bverus_keep_ghost\b", attr_body))
        pos = skip_ws_and_attrs(s, attr_end)
        line = s.count("\n", 0, m.start()) + 1
        rest = s[pos:]
        if item_pat.match(rest):
            continue
        if not is_not:
            if re.match(r"proof!?\s*\{", rest):
                continue
            bad.append(f"{p}:{line}: cfg(verus_keep_ghost) only allowed on items or proof blocks")
        else:
            if assert_pat.match(rest):
                continue
            bad.append(f"{p}:{line}: cfg(not(verus_keep_ghost)) only allowed on items or assert*!")
if bad:
    print("\n".join(bad), file=sys.stderr)
    sys.exit(1)
'; then
    :
  else
    echo "error: control-flow divergence under cfg(verus_keep_ghost) is forbidden in lio-core/src" >&2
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
  echo "verus: $file"
  "$VERUS" --crate-type=lib "$file"
done
