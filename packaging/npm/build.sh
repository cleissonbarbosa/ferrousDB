#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cargo build --locked --release --target wasm32-unknown-unknown -p ferrous_wasm --manifest-path "$ROOT/Cargo.toml"
mkdir -p "$ROOT/packaging/npm/dist"
cp "$ROOT/target/wasm32-unknown-unknown/release/ferrous_wasm.wasm" "$ROOT/packaging/npm/dist/ferrous_wasm.wasm"
cp "$ROOT/LICENSE" "$ROOT/packaging/npm/LICENSE"
