#!/usr/bin/env bash

set -euo pipefail

meta="$(cargo metadata --no-deps --format-version 1)"

forbidden_deps="$(jq -r '.packages[] | select(.name == "lio-core") | .dependencies[] | select((.kind == null or .kind == "build") and ((.name != "hotpath") or (.optional == false))) | .name' <<<"${meta}")"
if [[ -n "${forbidden_deps}" ]]; then
  echo "lio-core must have zero required dependencies (only optional hotpath is allowed; found: ${forbidden_deps})." >&2
  exit 1
fi

forbidden_features="$(jq -r '.packages[] | select(.name == "lio-core") | .features | keys[] | select(. != "hotpath" and . != "hotpath-alloc" and . != "hotpath-cpu")' <<<"${meta}")"
if [[ -n "${forbidden_features}" ]]; then
  echo "lio-core may only expose hotpath profiling features (found: ${forbidden_features})." >&2
  exit 1
fi

backends_features_count="$(jq '.packages[] | select(.name == "lio-backends") | .features | length' <<<"${meta}")"
if [[ "${backends_features_count}" != "0" ]]; then
  echo "lio-backends must have zero features (found ${backends_features_count})." >&2
  exit 1
fi

lio_forbidden_deps="$(jq -r '.packages[] | select(.name == "lio") | .dependencies[] | select((.kind == null or .kind == "build") and (.name == "lio-uring" or .name == "lio-wasi" or .name == "windows-sys")) | .name' <<<"${meta}")"
if [[ -n "${lio_forbidden_deps}" ]]; then
  echo "lio must not directly depend on backend/OS crates: ${lio_forbidden_deps}" >&2
  exit 1
fi

lio_non_optional_libc="$(jq '[.packages[] | select(.name == "lio") | .dependencies[] | select(.kind == null and .name == "libc" and .optional == false)] | length' <<<"${meta}")"
if [[ "${lio_non_optional_libc}" != "0" ]]; then
  echo "lio libc dependency must be optional (enabled only under unstable_ffi)." >&2
  exit 1
fi

test_deps_count="$(jq '[.packages[] | select(.name == "lio-test") | .dependencies[] | select(.kind == null or .kind == "build")] | length' <<<"${meta}")"
if [[ "${test_deps_count}" != "0" ]]; then
  echo "lio-test must have zero dependencies (found ${test_deps_count})." >&2
  exit 1
fi

test_files=()
while IFS= read -r file; do
  test_files+=("${file}")
done < <(find lio-test/src -name '*.rs' | sort)

test_forbidden_hits="$(perl -0777 -ne '
  my $s = $_;
  $s =~ s{//[^\n]*}{}g;
  $s =~ s{/\*.*?\*/}{my $m = $&; $m =~ s/[^\n]/ /g; $m}gse;
  $s =~ s{"hotpath"|"(?:\\.|[^"\\])*"}{$& eq qq("hotpath") ? $& : do { my $m = $&; $m =~ s/[^\n]/ /g; $m }}gse;

  my $line_no = 1;
  for my $line (split /\n/, $s, -1) {
    if ($line =~ /\b(libc|windows_sys|HandleOsExt)\b|std\s*::\s*os\s*::|cfg\s*!\s*\(|cfg\s*\([^)]*\b(unix|windows|target_os|target_family)\b/) {
      print "$ARGV:$line_no: $&\n";
    }
    $line_no++;
  }
' "${test_files[@]}")"

if [[ -n "${test_forbidden_hits}" ]]; then
  echo "Forbidden OS-specific item in lio-test:" >&2
  echo "${test_forbidden_hits}" >&2
  exit 1
fi

src_files=()
while IFS= read -r file; do
  src_files+=("${file}")
done < <(find lio-core/src -name '*.rs' ! -name 'tests.rs' | sort)

forbidden_hits="$(perl -0777 -ne '
  my $s = $_;
  $s =~ s{//[^\n]*}{}g;
  $s =~ s{/\*.*?\*/}{my $m = $&; $m =~ s/[^\n]/ /g; $m}gse;
  $s =~ s{"hotpath"|"(?:\\.|[^"\\])*"}{$& eq qq("hotpath") ? $& : do { my $m = $&; $m =~ s/[^\n]/ /g; $m }}gse;

  my $out = "";
  my $i = 0;
  my $n = length($s);
  while ($i < $n) {
    if (substr($s, $i) =~ /\A#\[\s*cfg\s*\(\s*(?:test|kani|feature\s*=\s*"hotpath"|any\s*\(\s*test\s*,\s*(?:kani|feature\s*=\s*"hotpath")\s*\))\s*\)\s*\]/) {
      my $len = length($&);
      my $chunk = substr($s, $i, $len);
      $chunk =~ s/[^\n]/ /g;
      $out .= $chunk;
      $i += $len;
      my $brace = 0;
      my $bracket = 0;
      my $saw_brace = 0;
      while ($i < $n) {
        my $cc = substr($s, $i, 1);
        $out .= ($cc eq "\n" ? "\n" : " ");
        $i++;
        if ($cc eq "(" || $cc eq "[") { $bracket++; }
        elsif ($cc eq ")" || $cc eq "]") { $bracket-- if $bracket > 0; }
        elsif ($cc eq "{") { $brace++; $saw_brace = 1; }
        elsif ($cc eq "}") {
          $brace--;
          last if $saw_brace && $brace == 0 && $bracket == 0;
        } elsif ($cc eq ";" && !$saw_brace && $brace == 0 && $bracket == 0) {
          last;
        }
      }
    } else {
      $out .= substr($s, $i, 1);
      $i++;
    }
  }

  my $line_no = 1;
  for my $line (split /\n/, $out, -1) {
    if ($line =~ /\b(std|libc|windows_sys)\b|cfg\s*\([^)]*\b(unix|windows|target_os|target_family)\b|sync::atomic|\bGlobal\b/) {
      print "$ARGV:$line_no: $&\n";
    }
    $line_no++;
  }
' "${src_files[@]}")"

if [[ -n "${forbidden_hits}" ]]; then
  echo "Forbidden OS/std/atomic/Global item in lio-core:" >&2
  echo "${forbidden_hits}" >&2
  exit 1
fi

nm_undef() {
  if nm --no-llvm-bc -u "$1" 2>/dev/null; then
    return 0
  fi
  nm -u "$1"
}

target_dir="${CARGO_TARGET_DIR:-target}"
cargo build -p lio-core
cargo build -p lio-core --release

for profile in debug release; do
  rlib="${target_dir}/${profile}/liblio_core.rlib"
  if [[ ! -f "${rlib}" ]]; then
    echo "Missing ${rlib}" >&2
    exit 1
  fi
  if alloc_syms="$(nm_undef "${rlib}" | grep -E '_{2,3}rust_(alloc|dealloc|realloc|alloc_zeroed)($|[^a-zA-Z0-9_])')"; then
    echo "${rlib} references global allocator symbols:" >&2
    echo "${alloc_syms}" >&2
    exit 1
  fi
done

RUSTFLAGS="-Dwarnings" cargo clippy -p lio-core --all-targets
RUSTFLAGS="-Dwarnings" cargo clippy -p lio --lib --no-default-features
RUSTFLAGS="-Dwarnings" cargo clippy -p lio --lib --no-default-features --features std
