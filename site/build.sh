#!/usr/bin/env bash
set -euo pipefail

root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

CARGO_TARGET_DIR="$root/target" bash packaging/npm/build.sh

version="${FERROUSDB_SITE_VERSION:-$(awk -F'"' '/^version = "/ { print $2; exit }' "$root/Cargo.toml")}"
output="$root/target/github-pages"
install -d "$output/assets" "$output/fonts"
install -m 644 site/index.html site/styles.css site/demo.mjs site/demo-worker.mjs site/install.mjs "$output/"
if [[ -n "$version" ]]; then
  # Inject the current workspace version as a no-JS fallback label while keeping /releases/latest as href.
  sed -i.bak "s|id=\"latest-release-link\" href=\"https://github.com/cleissonbarbosa/FerrousDB/releases/latest\">latest</a>|id=\"latest-release-link\" href=\"https://github.com/cleissonbarbosa/FerrousDB/releases/latest\">v${version#v}</a>|" "$output/index.html"
  rm -f "$output/index.html.bak"
fi
install -m 644 site/fonts/*.woff2 site/fonts/OFL.txt "$output/fonts/"
install -m 644 gui/assets/icon/ferrousdb-256.png "$output/assets/ferrousdb.png"
install -m 644 packaging/npm/runtime.mjs packaging/npm/dist/ferrous_wasm.wasm "$output/"
