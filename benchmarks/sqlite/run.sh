#!/usr/bin/env sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
parent=$(CDPATH= cd -- "${1:-"${TMPDIR:-/tmp}"}" && pwd)
work=$(mktemp -d "$parent/ferrousdb-sqlite.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT

target=${CARGO_TARGET_DIR:-"$root/target"}

# The system SQLite is used by default. A custom shared library can be selected
# without changing FerrousDB's Cargo manifest or CI dependencies.
set --
if [ -n "${SQLITE_LIB_DIR:-}" ]; then
    set -- -L "native=$SQLITE_LIB_DIR" -C "link-arg=-Wl,-rpath,$SQLITE_LIB_DIR"
fi
cargo rustc --manifest-path "$root/benchmarks/sqlite/Cargo.toml" \
    --release --locked --target-dir "$target" -- "$@"
"$target/release/ferrousdb-sqlite-bench" "$work"
