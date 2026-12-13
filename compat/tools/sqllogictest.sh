#!/usr/bin/env bash
# Gets the files of sqllogictest, the tests of SQLite's authors for any SQL
# database, for `ferrous-compat sqllogictest`.
#
# Usage: sqllogictest.sh [DIRECTORY]
#
# They go to compat/target/sqllogictest unless told, which git ignores: 622
# files, about 140 MB to download and 1.1 GB on the disk. They are the same
# files every time, those of one commit of a mirror on GitHub, because SQLite's
# own site does not let programs download them.
set -euo pipefail

mirror=https://github.com/gregrahn/sqllogictest
commit=c93ac416f05635ff5cc490009add936d9753d01d

directory=${1:-"$(cd "$(dirname "$0")/.." && pwd)/target/sqllogictest"}

mkdir -p "$directory"
cd "$directory"
if [ ! -d .git ]; then
  if [ -n "$(ls -A)" ]; then
    echo "sqllogictest: $directory has other files in it" >&2
    exit 1
  fi
  git init -q .
fi
if ! git cat-file -e "$commit^{commit}" 2>/dev/null; then
  git fetch --depth 1 "$mirror" "$commit"
fi
git -c advice.detachedHead=false checkout -q "$commit"
echo "$directory/test"
