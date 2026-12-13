#!/bin/sh
# Makes the promotional video of the desktop app, and the GIF of the README:
# films the real window (gui/examples/promo.rs), renders the icon in Blender
# (blender/icon.py), composes both with Remotion (src/) and cuts the GIF.
#
#   docs/promo/make.sh
#
# Needs cargo, Blender 5 (BLENDER, `blender` unless set; for the Flatpak,
# BLENDER="flatpak run org.blender.Blender"), node and ffmpeg. CHROME, if set,
# is the browser Remotion renders with, instead of the one it downloads.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)

(cd "$repo/gui" && cargo run --release --locked --example promo -- "$here/public/footage")
${BLENDER:-blender} -b --factory-startup -P "$here/blender/icon.py" -- assemble
mkdir -p "$here/public/fonts"
cp "$repo/gui/assets/fonts/AtkinsonHyperlegibleNext.ttf" \
	"$repo/gui/assets/fonts/AtkinsonHyperlegibleNext-Tabular.ttf" \
	"$repo/gui/assets/fonts/AtkinsonHyperlegibleMono.ttf" "$here/public/fonts/"

cd "$here"
npm ci --no-audit --no-fund
npx remotion render src/index.ts Promo out/ferrousdb-gui.mp4 --jpeg-quality=95 --crf=16 \
	${CHROME:+--browser-executable="$CHROME"}

# The GIF: 15 frames a second, 800 pixels wide, 128 colors without dithering,
# one palette for all of it: under 5 MB. The window holds still while something
# happens in it, so most frames change little from the one before.
gif="$repo/docs/images/gui-promo.gif"
filters="fps=15,scale=800:-1:flags=lanczos"
ffmpeg -loglevel error -y -i out/ferrousdb-gui.mp4 \
	-vf "$filters,palettegen=max_colors=128:stats_mode=diff" out/palette.png
ffmpeg -loglevel error -y -i out/ferrousdb-gui.mp4 -i out/palette.png \
	-lavfi "${filters}[x];[x][1:v]paletteuse=dither=none:diff_mode=rectangle" "$gif"
ls -l "$gif"
