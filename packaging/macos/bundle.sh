#!/usr/bin/env bash
# Makes a disk image with FerrousDB.app, for both processors. Runs on macOS.
#
# Usage: bundle.sh VERSION ARM64_BINARY X86_64_BINARY LICENSES_HTML OUTPUT_DMG
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd)
version=$1 arm64=$2 x86_64=$3 licenses=$4 output=$5

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
app=$work/image/FerrousDB.app
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/licenses"

lipo -create -output "$app/Contents/MacOS/ferrousdb-gui" "$arm64" "$x86_64"
# macOS wants three numbers here, without the part that marks a pre-release.
sed "s/@VERSION@/${version%%-*}/" "$root/packaging/macos/Info.plist" >"$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"

iconset=$work/ferrousdb.iconset
mkdir "$iconset"
for size in 16 32 128 256 512; do
  for scale in 1 2; do
    name=icon_${size}x${size}
    [[ $scale == 1 ]] || name+=@2x
    pixels=$((size * scale))
    sips --resampleHeightWidth "$pixels" "$pixels" \
      "$root/gui/assets/icon/ferrousdb-1024.png" --out "$iconset/$name.png" >/dev/null
  done
done
iconutil --convert icns --output "$app/Contents/Resources/ferrousdb.icns" "$iconset"

cp "$root/LICENSE" "$root"/gui/assets/fonts/OFL-*.txt "$app/Contents/Resources/licenses/"
cp "$licenses" "$app/Contents/Resources/licenses/third-party-licenses.html"

# A signature without a certificate: Apple processors refuse to run code that has
# none, and this one lets the system run it after the user agrees.
codesign --force --sign - "$app"
codesign --verify --strict "$app"

ln -s /Applications "$work/image/Applications"
for attempt in 1 2 3; do
  # Fails now and then with "Resource busy".
  if hdiutil create -volname FerrousDB -srcfolder "$work/image" -fs HFS+ -format UDZO -ov "$output"; then
    exit 0
  fi
  echo "bundle: hdiutil failed, attempt $attempt" >&2
  sleep 5
done
exit 1
