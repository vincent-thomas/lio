#!/usr/bin/env bash
# Tiger Style: split compound assertions. `assert!(a); assert!(b);` says
# which half failed; `assert!(a && b)` does not. CI rejects a top-level `&&`
# or `||` in the condition of assert!. Write an implication as
# `if a { assert!(b) }`.
#
# Usage: no-compound-assert.sh [pathspec...] (default: lio-core/ lio-backends/ lio/)

set -euo pipefail

paths=("$@")
if [ "${#paths[@]}" -eq 0 ]; then
  paths=(lio-core/ lio-backends/ lio/)
fi

files=$(git ls-files --cached --others --exclude-standard -- "${paths[@]}" | grep '\.rs$' | while IFS= read -r f; do [ -f "$f" ] && printf '%s\n' "$f"; done || true)
if [ -z "${files}" ]; then
  exit 0
fi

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

if [ -z "${hits}" ]; then
  exit 0
fi

while IFS=: read -r file line; do
  echo "::error file=${file},line=${line}::compound assertion; split it into one assert! per condition"
done <<< "${hits}"

echo "${hits}"
echo "Found compound assert!. Split each into one assert! per condition."
exit 1
