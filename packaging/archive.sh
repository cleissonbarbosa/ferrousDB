#!/usr/bin/env bash
# Puts files in a folder called NAME and the folder in an archive in `dist/`:
# a .zip on Windows, a .tar.gz elsewhere.
#
# Usage: archive.sh NAME FILE...
set -euo pipefail
name=$1
shift

mkdir -p "dist/$name"
cp "$@" "dist/$name/"
cd dist
case $(uname -s) in
MINGW* | MSYS*) 7z a "$name.zip" "$name" >/dev/null ;;
# Without the variable, macOS adds a second file next to each one.
*) COPYFILE_DISABLE=1 tar -czf "$name.tar.gz" "$name" ;;
esac
rm -r "$name"
