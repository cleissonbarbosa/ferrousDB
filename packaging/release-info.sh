#!/usr/bin/env bash
# Checks that the versions agree and writes the notes of the release.
#
# Usage: release-info.sh NOTES_FILE [TAG]
#
# Prints `version=` and `prerelease=` lines, in the form of GITHUB_OUTPUT. The
# notes come from the section of the version in CHANGELOG.md. A pre-release, or
# a run without a tag, may use the section `Unreleased` instead.
set -euo pipefail
cd "$(dirname "$0")/.."
notes=$1
tag=${2:-}

fail() {
  echo "release-info: $*" >&2
  exit 1
}

package_version() {
  sed -n 's/^version = "\(.*\)"$/\1/p' "$1" | head -n 1
}

npm_version() {
  awk -F'"' '/^  "version": "/ { print $4; exit }' packaging/npm/package.json
}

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

section() {
  awk -v title="$1" '
    /^## / { inside = ($2 == title); next }
    inside { print }
  ' CHANGELOG.md
}

version=$(package_version Cargo.toml)
gui_version=$(package_version gui/Cargo.toml)
js_version=$(npm_version)
py_version=$(package_version packaging/python/pyproject.toml)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] ||
  fail "Cargo.toml has no usable version: '$version'"
expected_py=$(python_version "$version")
[[ $gui_version == "$version" ]] ||
  fail "gui/Cargo.toml is at '$gui_version' and Cargo.toml at '$version'"
[[ $js_version == "$version" ]] ||
  fail "packaging/npm/package.json is at '$js_version' and Cargo.toml at '$version'"
[[ $py_version == "$expected_py" ]] ||
  fail "packaging/python/pyproject.toml is at '$py_version' and expected '$expected_py'"
[[ -z $tag || $tag == "v$version" ]] ||
  fail "the tag is '$tag' and Cargo.toml is at '$version'"

prerelease=false
[[ $version != *-* ]] || prerelease=true

text=$(section "$version")
if [[ -z ${text//[[:space:]]/} ]] && [[ $prerelease == true || -z $tag ]]; then
  text=$(section Unreleased)
fi
[[ -n ${text//[[:space:]]/} ]] || fail "CHANGELOG.md has nothing about $version"
printf '%s\n' "$text" >"$notes"

echo "version=$version"
echo "prerelease=$prerelease"
