#!/usr/bin/env sh
# Installs the `ferrousdb` shell from a release on GitHub, on Linux or macOS:
#
#   curl -fsSL https://raw.githubusercontent.com/cleissonbarbosa/FerrousDB/main/packaging/install.sh | sh
#
# FERROUSDB_VERSION      The release, as 0.1.0-rc.4 or v0.1.0-rc.4. `latest`, the default,
#                        is the newest release that is not a pre-release or, while there is
#                        none, the newest pre-release.
# FERROUSDB_INSTALL_DIR  Where `ferrousdb` is put: ~/.local/bin unless set.
#
# Linux gets the build linked to musl, which runs on any distribution. The archive is
# checked against the release's SHA256SUMS, and the shell is run once, before anything
# is installed.
set -eu

REPO="cleissonbarbosa/FerrousDB"
RELEASES="https://github.com/${REPO}/releases"
INSTALL_DIR="${FERROUSDB_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${FERROUSDB_VERSION:-latest}"

fail() {
  echo "install.sh: $*" >&2
  exit 1
}

command -v curl >/dev/null 2>&1 || fail "curl is needed to download the release"

OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS" in
  Linux) OS_TARGET="unknown-linux-musl" ;;
  Darwin) OS_TARGET="apple-darwin" ;;
  MINGW* | MSYS* | CYGWIN*)
    fail "on Windows, download ferrousdb-VERSION-x86_64-pc-windows-msvc.zip (or aarch64) from ${RELEASES}"
    ;;
  *) fail "there is no build for ${OS}: build from source, as https://github.com/${REPO}#build-from-source says" ;;
esac
case "$ARCH" in
  x86_64 | amd64) ARCH_TARGET="x86_64" ;;
  aarch64 | arm64) ARCH_TARGET="aarch64" ;;
  *) fail "there is no build for ${ARCH}: build from source, as https://github.com/${REPO}#build-from-source says" ;;
esac
TARGET="${ARCH_TARGET}-${OS_TARGET}"

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# The tags to try, best first. The API of GitHub is not used: without a token it
# answers 60 requests an hour, shared by everyone behind the same address.
if [ "$VERSION" = "latest" ]; then
  # /releases/latest leads to the newest release that is not a pre-release, or to
  # /releases when there is none.
  FOUND="$(curl -fsS -o /dev/null -w '%{redirect_url}' "${RELEASES}/latest")" ||
    fail "could not reach ${RELEASES}"
  case "$FOUND" in
    */releases/tag/*) TAGS="${FOUND##*/releases/tag/}" ;;
    *)
      # Every release is a pre-release. The feed has them newest first, and also tags
      # whose release is not published yet: those have no archive, so the next is tried.
      curl -fsSL "${RELEASES}.atom" -o "${TMP_DIR}/releases.atom" ||
        fail "could not read ${RELEASES}.atom"
      TAGS="$(sed -n 's#.*href="[^"]*/releases/tag/\([^"]*\)".*#\1#p' "${TMP_DIR}/releases.atom")"
      [ -n "$TAGS" ] || fail "${RELEASES} has no release yet"
      ;;
  esac
else
  TAGS="v${VERSION#v}"
fi

NAME=""
for TAG in $TAGS; do
  CANDIDATE="ferrousdb-${TAG#v}-${TARGET}"
  URL="${RELEASES}/download/${TAG}/${CANDIDATE}.tar.gz"
  echo "Downloading ${URL}"
  STATUS="$(curl -sSL -o "${TMP_DIR}/${CANDIDATE}.tar.gz" -w '%{http_code}' "$URL")" ||
    fail "could not download ${URL}"
  case "$STATUS" in
    200)
      NAME="$CANDIDATE"
      break
      ;;
    404)
      [ "$VERSION" = "latest" ] ||
        fail "release ${TAG} has no ${CANDIDATE}.tar.gz: ${RELEASES} lists the releases and their files"
      echo "${TAG} has no ${CANDIDATE}.tar.gz yet: trying the release before it" >&2
      ;;
    *) fail "GitHub answered ${STATUS} for ${URL}" ;;
  esac
done
[ -n "$NAME" ] || fail "no release in ${RELEASES} has a build for ${TARGET}"

curl -fsSL -o "${TMP_DIR}/SHA256SUMS" "${RELEASES}/download/${TAG}/SHA256SUMS" ||
  fail "could not download the SHA256SUMS of ${TAG}"
EXPECTED="$(awk -v file="${NAME}.tar.gz" '{ sub(/^\*/, "", $2) } $2 == file { print $1 }' "${TMP_DIR}/SHA256SUMS")"
[ -n "$EXPECTED" ] || fail "the SHA256SUMS of ${TAG} has no line for ${NAME}.tar.gz"
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL="$(sha256sum "${TMP_DIR}/${NAME}.tar.gz" | cut -d ' ' -f 1)"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL="$(shasum -a 256 "${TMP_DIR}/${NAME}.tar.gz" | cut -d ' ' -f 1)"
else
  fail "sha256sum or shasum is needed to check the download"
fi
[ "$ACTUAL" = "$EXPECTED" ] ||
  fail "${NAME}.tar.gz has SHA-256 ${ACTUAL}, and the SHA256SUMS of ${TAG} says ${EXPECTED}: nothing was installed"

# The archive holds a folder of the same name, with the shell in it.
tar -xzf "${TMP_DIR}/${NAME}.tar.gz" -C "$TMP_DIR"
SAID="$("${TMP_DIR}/${NAME}/ferrousdb" --version)" ||
  fail "the ferrousdb of ${NAME}.tar.gz does not run here: nothing was installed"

# Copied next to its place and renamed over it, so that a shell that is running, such
# as an MCP server, is not changed under it.
mkdir -p "$INSTALL_DIR"
cp "${TMP_DIR}/${NAME}/ferrousdb" "${INSTALL_DIR}/.ferrousdb.new"
chmod 755 "${INSTALL_DIR}/.ferrousdb.new"
mv -f "${INSTALL_DIR}/.ferrousdb.new" "${INSTALL_DIR}/ferrousdb"

echo "Installed ${SAID} in ${INSTALL_DIR}/ferrousdb"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *) echo "Add ${INSTALL_DIR} to PATH to run 'ferrousdb' by name." ;;
esac
