#!/usr/bin/env bash
set -euo pipefail

root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

CARGO_TARGET_DIR="$root/target" bash packaging/npm/build.sh

output="$root/target/github-pages"
install -d "$output/assets" "$output/fonts"
install -m 644 site/index.html site/styles.css site/demo.mjs site/demo-worker.mjs site/install.mjs "$output/"
install -m 644 site/fonts/*.woff2 site/fonts/OFL.txt "$output/fonts/"
install -m 644 gui/assets/icon/ferrousdb-256.png "$output/assets/ferrousdb.png"
install -m 644 packaging/npm/runtime.mjs packaging/npm/dist/ferrous_wasm.wasm "$output/"
