#!/usr/bin/env bash
# Checks that a built shell runs, saves and reads back.
#
# Usage: smoke-test.sh VERSION COMMAND...
set -euo pipefail
version=$1
shift

dir=$(mktemp -d)
# Windows does not remove the folder a program is in.
trap 'cd / && rm -rf "$dir"' EXIT
cd "$dir"

said=$("$@" --version)
[[ $said == "ferrousdb $version" ]] || {
  echo "smoke-test: --version printed '$said'" >&2
  exit 1
}

"$@" smoke.ferrous -c "CREATE TABLE people (id INTEGER PRIMARY KEY, name TEXT)"
"$@" smoke.ferrous -c "INSERT INTO people VALUES (1, 'Ann'), (2, 'Bob')"
# Another run, so the rows come from the file.
rows=$("$@" smoke.ferrous -c "SELECT name FROM people WHERE id = 2")
[[ $rows == *Bob* ]] || {
  echo "smoke-test: the saved row was not read back: $rows" >&2
  exit 1
}
echo "smoke-test: ok"
