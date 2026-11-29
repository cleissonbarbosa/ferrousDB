#!/usr/bin/env bash
# Installs the packages on clean systems and runs what they install. The GUI has
# to stay open for a while on a virtual screen. Needs Docker.
#
# Usage: test-packages.sh VERSION PACKAGE_DIR
set -euo pipefail
cd "$(dirname "$0")/../.."
version=$1
packages=$(realpath "$2")

# The oldest systems that the packages are meant for, and a recent one.
deb_images=(debian:12 ubuntu:22.04 ubuntu:24.04)
rpm_images=(almalinux:9 fedora:latest)

test_on() {
  local image=$1 install=$2
  echo "== $image"
  docker run --rm --interactive \
    --volume "$packages:/packages:ro" \
    --volume "$PWD/packaging/smoke-test.sh:/smoke-test.sh:ro" \
    --env VERSION="$version" "$image" bash -euo pipefail <<SCRIPT
$install
/smoke-test.sh "\$VERSION" ferrousdb
test -f /usr/share/applications/ferrousdb.desktop
test -f /usr/share/icons/hicolor/256x256/apps/ferrousdb.png
status=0
timeout 10 xvfb-run -a ferrousdb-gui >/tmp/gui.log 2>&1 </dev/null || status=\$?
if [ "\$status" -ne 124 ]; then
  echo "test-packages: the GUI ended with status \$status" >&2
  cat /tmp/gui.log >&2
  exit 1
fi
echo "GUI: ok"
SCRIPT
}

# The packages go in first and alone, so nothing else brings what they need.
for image in "${deb_images[@]}"; do
  test_on "$image" '
    export DEBIAN_FRONTEND=noninteractive
    apt-get -qq -o Acquire::Retries=5 update
    apt-get -qq -o Acquire::Retries=5 install --yes --no-install-recommends /packages/*.deb >/dev/null
    apt-get -qq -o Acquire::Retries=5 install --yes --no-install-recommends xvfb xauth >/dev/null'
done
for image in "${rpm_images[@]}"; do
  test_on "$image" '
    dnf install --quiet --assumeyes --setopt=install_weak_deps=False /packages/*.rpm
    dnf install --quiet --assumeyes --setopt=install_weak_deps=False xorg-x11-server-Xvfb xorg-x11-xauth'
done
