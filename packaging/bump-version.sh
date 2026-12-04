#!/usr/bin/env bash
# Sets the version of a release in every file that has it, or checks that they agree.
#
# Usage: bump-version.sh VERSION    0.1.0-rc.4 or 0.1.0; a `v` in front is dropped
#        bump-version.sh --check    changes nothing, and fails if a file disagrees
#
# The version is in Cargo.toml (the workspace's own, and the one it asks of its
# crates), gui/Cargo.toml, packaging/npm/package.json, packaging/python/pyproject.toml
# (as Python writes it: 0.1.0rc4) and the four lock files. A lock file that is left
# behind fails every `cargo ... --locked`, which is all that CI and a release run.
set -euo pipefail
cd "$(dirname "$0")/.."

# Where there is a Cargo.lock that names the crates of the release.
lock_dirs=(. gui compat fuzz)

fail() {
  echo "bump-version: $*" >&2
  exit 1
}

# The first `version = "..."` that starts a line: the package's, or the workspace's.
package_version() {
  awk -F'"' '/^version = "/ { print $2; exit }' "$1"
}

npm_version() {
  awk -F'"' '/^  "version": "/ { print $4; exit }' packaging/npm/package.json
}

# What Cargo.toml asks of the crates of this repository: a name and a version a line.
own_requirements() {
  sed -n 's/^\(ferrous_[a-z_]*\) = {.*path = "[^"]*".*version = "\([^"]*\)".*$/\1 \2/p' Cargo.toml
}

# The version as Python writes it (PEP 440): 0.1.0-rc.4 is 0.1.0rc4.
python_version() {
  local release=${1%%-*} pre letter
  if [[ $1 != *-* ]]; then
    echo "$1"
    return
  fi
  pre=${1#*-}
  [[ $pre =~ ^(rc|alpha|beta)\.?([0-9]+)$ ]] ||
    fail "'$1' has no form for Python: write the pre-release as rc.N, alpha.N or beta.N"
  case ${BASH_REMATCH[1]} in
    rc) letter=rc ;;
    alpha) letter=a ;;
    beta) letter=b ;;
  esac
  echo "$release$letter${BASH_REMATCH[2]}"
}

# Writes FILE again through an awk PROGRAM that sets `new` and counts in `n` the lines
# where it did. A file with no such line is not the file this script knows.
rewrite() {
  local file=$1 program=$2 new=$3 tmp
  tmp=$(mktemp)
  if ! awk -v new="$new" "$program"' END { if (!n) exit 3 }' "$file" >"$tmp"; then
    rm -f "$tmp"
    fail "$file has no line with the version: nothing was written to it"
  fi
  cat "$tmp" >"$file"
  rm -f "$tmp"
}

first_version_line='
  !n && /^version = "/ { $0 = "version = \"" new "\""; n++ }
  { print }'

# The workspace's version, and the one asked of each crate that has a path.
root_manifest='
  !n && /^version = "/ { $0 = "version = \"" new "\""; n++ }
  /^ferrous_[a-z_]* = [{].*path = "/ { sub(/version = "[^"]*"/, "version = \"" new "\"") }
  { print }'

npm_manifest='
  !n && /^  "version": "/ { $0 = "  \"version\": \"" new "\","; n++ }
  { print }'

# The crates of this repository in a lock file. Those at 0.0.0 (compat and fuzz, which
# are never released) stay there.
lock_file='
  /^name = "ferrous_/ { ours = 1; print; next }
  ours && /^version = "/ && $0 != "version = \"0.0.0\"" { $0 = "version = \"" new "\""; n++ }
  { ours = 0; print }'

set_version() {
  local version=$1 python=$2 dir
  rewrite Cargo.toml "$root_manifest" "$version"
  rewrite gui/Cargo.toml "$first_version_line" "$version"
  rewrite packaging/npm/package.json "$npm_manifest" "$version"
  rewrite packaging/python/pyproject.toml "$first_version_line" "$python"
  for dir in "${lock_dirs[@]}"; do
    rewrite "$dir/Cargo.lock" "$lock_file" "$version"
  done
}

# Says what is not at the version of Cargo.toml, a line for each, and fails if anything.
check() {
  local version=$1 python=$2 wrong=0 found name required dir lock errors

  differs() {
    echo "  $1 is at '$2', not '$3'" >&2
    wrong=1
  }

  found=$(package_version gui/Cargo.toml)
  [[ $found == "$version" ]] || differs gui/Cargo.toml "$found" "$version"
  found=$(npm_version)
  [[ $found == "$version" ]] || differs packaging/npm/package.json "$found" "$version"
  found=$(package_version packaging/python/pyproject.toml)
  [[ $found == "$python" ]] || differs packaging/python/pyproject.toml "$found" "$python"
  while read -r name required; do
    [[ $required == "$version" ]] || differs "Cargo.toml, in what it asks of $name," "$required" "$version"
  done < <(own_requirements)

  # As CI reads them: with --locked, cargo refuses a lock file it would have to change.
  for dir in "${lock_dirs[@]}"; do
    if ! errors=$(cd "$dir" && cargo metadata --locked --format-version 1 2>&1 >/dev/null); then
      lock=$dir/Cargo.lock
      echo "  ${lock#./} is not what cargo would write:" >&2
      echo "$errors" | sed 's/^/      /' >&2
      wrong=1
    fi
  done

  return "$wrong"
}

[[ $# -eq 1 ]] || fail "give the version, as in 'bump-version.sh 0.1.0-rc.4', or --check"

if [[ $1 == --check ]]; then
  version=$(package_version Cargo.toml)
  python=$(python_version "$version")
  check "$version" "$python" ||
    fail "not every file is at $version, the version of Cargo.toml. 'make bump VERSION=$version' sets it in all of them"
  echo "bump-version: every file is at $version"
  exit
fi

version=${1#v}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] ||
  fail "'$1' is not a version: write it as 0.1.0 or 0.1.0-rc.4"
python=$(python_version "$version")
before=$(package_version Cargo.toml)

set_version "$version" "$python"
check "$version" "$python" ||
  fail "the version was set to $version, but the files above still disagree"

echo "bump-version: $before -> $version (for Python, $python)"
echo "Next: the notes in CHANGELOG.md, a commit, and the tag v$version. packaging/README.md has the steps."
