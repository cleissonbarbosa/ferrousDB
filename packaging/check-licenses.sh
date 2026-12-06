#!/usr/bin/env bash
# Ensures every publishable crate and package carries an identical copy of the root LICENSE.
#
# Usage: check-licenses.sh         checks that every copy matches LICENSE
#        check-licenses.sh --sync  copies root LICENSE into every target directory
set -euo pipefail
cd "$(dirname "$0")/.."

targets=(
  crates/ferrous-storage
  crates/ferrous-cli
  crates/ferrous-ffi
  crates/ferrous-wasm
  crates/ferrous-mcp
  crates/ferrous-pgwire
  packaging/python
)

if [[ ${1:-} == --sync ]]; then
  for dir in "${targets[@]}"; do
    cp LICENSE "$dir/LICENSE"
  done
  echo "check-licenses: synced LICENSE into ${#targets[@]} packages"
  exit 0
fi

if [[ $# -ne 0 ]]; then
  echo "check-licenses: unknown option '$1' (expected no args or --sync)" >&2
  exit 2
fi

wrong=0
for dir in "${targets[@]}"; do
  copy="$dir/LICENSE"
  if [[ ! -f $copy ]]; then
    echo "check-licenses: missing $copy" >&2
    wrong=1
  elif ! cmp -s LICENSE "$copy"; then
    echo "check-licenses: $copy differs from LICENSE" >&2
    wrong=1
  fi
done

if [[ $wrong -ne 0 ]]; then
  echo "check-licenses: run 'make sync-licenses' to update them" >&2
  exit 1
fi

echo "check-licenses: all ${#targets[@]} package LICENSE copies match root LICENSE"
