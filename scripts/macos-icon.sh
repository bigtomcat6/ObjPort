#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Regenerate crates/app/assets/macos/AppIcon.icns from AppIcon.svg.
# Needs rsvg-convert (Homebrew librsvg) and iconutil (Xcode command line tools).
# Only run this after changing the SVG; packaging uses the committed .icns.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
src="$repo/crates/app/assets/macos/AppIcon.svg"
out="$repo/crates/app/assets/macos/AppIcon.icns"

command -v rsvg-convert >/dev/null || { echo "rsvg-convert not found (brew install librsvg)" >&2; exit 1; }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
set_dir="$work/AppIcon.iconset"
mkdir "$set_dir"

for size in 16 32 128 256 512; do
  rsvg-convert -w "$size" -h "$size" "$src" -o "$set_dir/icon_${size}x${size}.png"
  rsvg-convert -w $((size * 2)) -h $((size * 2)) "$src" -o "$set_dir/icon_${size}x${size}@2x.png"
done

iconutil -c icns "$set_dir" -o "$out"
echo "wrote $out"
