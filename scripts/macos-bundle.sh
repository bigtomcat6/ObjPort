#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Build ObjPort.app from the release binary, sign it, and optionally install it.
#
#   scripts/macos-bundle.sh [--sign IDENTITY] [--install]
#
# IDENTITY is a codesign identity name or SHA-1 hash. It defaults to
# $OBJPORT_SIGN_IDENTITY, then to ad-hoc signing ("-"). Keychain trusts the
# app by its signature: an ad-hoc signature changes on every build, so macOS
# asks again for the AccessKey Secret after each update. Use a stable identity
# such as a Developer ID for everyday use.
#
# --install copies the app to /Applications/ObjPort.app, replacing an earlier
# ObjPort build there. The app is built for this Mac's architecture only and
# is not notarized; that is fine for a Mac that built it, not for sharing.
set -euo pipefail

bundle_id="com.objport.app"
app_name="ObjPort"
install_dir="/Applications"

identity="${OBJPORT_SIGN_IDENTITY:--}"
install=0
while (($#)); do
  case "$1" in
    --sign) identity="${2:?--sign needs an identity}"; shift 2 ;;
    --install) install=1; shift ;;
    -h|--help) sed -n '4,16p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

repo=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo"
target_dir="${CARGO_TARGET_DIR:-$repo/target}"

cargo build --release --locked -p objport-app
binary="$target_dir/release/objport-app"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' crates/app/Cargo.toml | head -n 1)
build=$(git rev-list --count HEAD 2>/dev/null || echo 1)
min_os=$(otool -l "$binary" | awk '/LC_BUILD_VERSION/ {found = 1} found && $1 == "minos" {print $2; exit}')
min_os="${min_os:-11.0}"

app="$target_dir/bundle/$app_name.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/$app_name"
cp crates/app/assets/macos/AppIcon.icns "$app/Contents/Resources/AppIcon.icns"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleDisplayName</key><string>$app_name</string>
  <key>CFBundleExecutable</key><string>$app_name</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleIdentifier</key><string>$bundle_id</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleLocalizations</key><array><string>en</string><string>zh-Hans</string></array>
  <key>CFBundleName</key><string>$app_name</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$build</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
  <key>LSMinimumSystemVersion</key><string>$min_os</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSHumanReadableCopyright</key><string>Licensed under the Apache License 2.0</string>
</dict>
</plist>
PLIST
plutil -lint -s "$app/Contents/Info.plist"

# Hardened runtime with no entitlements: ObjPort is not sandboxed and needs no
# JIT, library-validation, or Keychain-group exceptions.
sign_args=(--force --options runtime --sign "$identity")
[[ "$identity" == "-" ]] || sign_args+=(--timestamp)
codesign "${sign_args[@]}" "$app"
codesign --verify --strict --verbose=2 "$app"
echo "built $app ($version, build $build, macOS $min_os+, signed by: $identity)"

if ((install)); then
  dest="$install_dir/$app_name.app"
  if [[ -e "$dest" ]]; then
    existing=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$dest/Contents/Info.plist" 2>/dev/null || true)
    if [[ "$existing" != "$bundle_id" ]]; then
      echo "refusing to replace $dest: bundle id is '${existing:-unknown}', not $bundle_id" >&2
      exit 1
    fi
    if pgrep -f "$dest/Contents/MacOS/$app_name" >/dev/null; then
      echo "ObjPort is running from $dest; quit it and run again" >&2
      exit 1
    fi
    rm -rf "$dest"
  fi
  ditto "$app" "$dest"
  codesign --verify --strict "$dest"
  echo "installed $dest"
fi
