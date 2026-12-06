#!/usr/bin/env bash
# Wraps the release binary in Orrery.app and that in a disk image with a link to
# /Applications, so the app can be dragged there.
#
#   packaging/macos/make-dmg.sh <binary> <version> <author> <out-dir>
#
# The app is signed ad hoc (Apple Silicon runs only signed code; this is not a
# Developer ID signature, so Gatekeeper still asks on first launch). With
# NO_DMG=1 only the .app is made, which works off macOS too, for checking.
set -euo pipefail

binary=$1 version=$2 author=$3 out=$4
here=$(cd "$(dirname "$0")" && pwd)
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

app="$stage/Orrery.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/orrery"
chmod 755 "$app/Contents/MacOS/orrery"
cp "$here/Orrery.icns" "$app/Contents/Resources/Orrery.icns"
cp "$here/../../LICENSE" "$here/../THIRD-PARTY-NOTICES.txt" "$app/Contents/Resources/"
# Escaped for XML, then for the sed replacement.
fill() {
  local v=$1
  v=${v//'&'/'&amp;'} v=${v//'<'/'&lt;'} v=${v//'>'/'&gt;'}
  printf '%s' "$v" | sed -e 's#[\\&|/]#\\&#g'
}
sed -e "s|@VERSION@|$(fill "$version")|g" -e "s|@AUTHOR@|$(fill "$author")|g" \
  "$here/Info.plist" > "$app/Contents/Info.plist"
printf 'APPL????' > "$app/Contents/PkgInfo"

mkdir -p "$out"
if [[ "${NO_DMG:-}" == 1 ]]; then
  rm -rf "$out/Orrery.app"
  cp -R "$app" "$out/"
  exit 0
fi

plutil -lint "$app/Contents/Info.plist"
codesign --force --sign - --timestamp=none "$app"
codesign --verify --strict "$app"
ln -s /Applications "$stage/Applications"
hdiutil create -volname "Orrery" -srcfolder "$stage" -fs HFS+ -format UDZO -ov \
  "$out/Orrery-$version-macos-arm64.dmg"
