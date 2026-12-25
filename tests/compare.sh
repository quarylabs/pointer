#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
passes() {
  awk -F '\t' '$4=="PASS" {print $1}' "$1" | sort
}
passes "$1" > "$tmp/base"
passes "$2" > "$tmp/current"
echo '### Newly passing'
comm -13 "$tmp/base" "$tmp/current"
echo '### Regressed'
comm -23 "$tmp/base" "$tmp/current" | tee "$tmp/regressed"
test ! -s "$tmp/regressed"
