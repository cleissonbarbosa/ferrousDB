#!/usr/bin/env bash
# Makes the .deb and .rpm packages from the files in `stage/`. Needs Docker.
#
# Usage: build-packages.sh VERSION ARCH OUTPUT_DIR    ARCH is amd64 or arm64
set -euo pipefail
cd "$(dirname "$0")/../.."
export VERSION=$1 ARCH=$2
output=$3
nfpm_image=goreleaser/nfpm:v2.49.0@sha256:9ea46a59c4d055ef7071b22f3520b53e8dad98e18043b2f881b53bd7ffec634e

case $ARCH in
amd64) rpm_arch=x86_64 ;;
arm64) rpm_arch=aarch64 ;;
*)
  echo "build-packages: unknown architecture '$ARCH'" >&2
  exit 1
  ;;
esac

# Paths of the configuration files are relative to the root of the project.
nfpm() {
  docker run --rm --user "$(id -u):$(id -g)" --security-opt label=disable \
    --volume "$PWD:/project" --workdir /project --env VERSION --env ARCH \
    "$nfpm_image" "$@"
}

mkdir -p "$output"
for package in ferrousdb ferrousdb-gui; do
  # nfpm would name a pre-release with `~`, which a GitHub release does not keep.
  nfpm package --config "packaging/linux/$package.yaml" --packager deb \
    --target "$output/${package}_${VERSION}_${ARCH}.deb"
  nfpm package --config "packaging/linux/$package.yaml" --packager rpm \
    --target "$output/$package-$VERSION.$rpm_arch.rpm"
done
