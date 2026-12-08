#!/usr/bin/env bash
# Enforce two assertion rules across the workspace:
# 1. No debug_assert! (compiled out of release builds).
# 2. No compound assert!(a && b) or assert!(a || b) in core crates (Tiger Style).

set -euo pipefail

failed=0

if hits=$(git grep --untracked -nE 'debug_assert(_eq|_ne)?!' -- '*.rs'); then
  while IFS=: read -r file line _; do
    echo "::error file=${file},line=${line}::debug_assert is compiled out of release builds; use assert! (or assert_eq!/assert_ne!) instead"
  done <<< "${hits}"
  echo "${hits}"
  echo "Found debug_assert!. Replace each with assert!, assert_eq!, or assert_ne!."
  failed=1
fi

paths=("$@")
if [ "${#paths[@]}" -eq 0 ]; then
  paths=(lio-core/ lio-backends/ lio/)
fi

files=$(git ls-files --cached --others --exclude-standard -- "${paths[@]}" | grep '\.rs$' | while IFS= read -r f; do [ -f "$f" ] && printf '%s\n' "$f"; done || true)
if [ -n "${files}" ]; then
  # Prints file:line for each assert! whose condition (the text up to the first
  # top-level comma) holds `&&` or `||` outside nested brackets and literals.
  # shellcheck disable=SC2086
  hits=$(perl -0777 -ne '
    my $text = $_;
    while ($text =~ /\bassert!\(/g) {
      my $start = pos($text);
      my $depth = 1;
      my $index = $start;
      my $compound = 0;
      my $length = length($text);
      while ($index < $length && $depth > 0) {
        my $char = substr($text, $index, 1);
        my $pair = substr($text, $index, 2);
        if ($char eq q(")) {
          $index++;
          while ($index < $length && substr($text, $index, 1) ne q(")) {
            $index++ if substr($text, $index, 1) eq "\\";
            $index++;
          }
        } elsif ($pair eq "//") {
          $index++ while $index < $length && substr($text, $index, 1) ne "\n";
        } elsif ($char =~ /[(\[{]/) {
          $depth++;
        } elsif ($char =~ /[)\]}]/) {
          $depth--;
        } elsif ($depth == 1 && $char eq ",") {
          last;
        } elsif ($depth == 1 && ($pair eq "&&" || $pair eq "||")) {
          $compound = 1;
          last;
        }
        $index++;
      }
      if ($compound) {
        my $line = 1 + (substr($text, 0, $start) =~ tr/\n//);
        print "$ARGV:$line\n";
      }
    }
  ' ${files})

  if [ -n "${hits}" ]; then
    while IFS=: read -r file line; do
      echo "::error file=${file},line=${line}::compound assertion; split it into one assert! per condition"
    done <<< "${hits}"
    echo "${hits}"
    echo "Found compound assert!. Split each into one assert! per condition."
    failed=1
  fi
fi

exit "${failed}"
