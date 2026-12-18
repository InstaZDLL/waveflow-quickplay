#!/usr/bin/env bash
# Builds "WaveFlow QuickPlay.app" around a built binary, signs it and wraps
# it in a .dmg with a link to /Applications.
#
#   packaging/macos/bundle.sh <binary> <version> <out-dir>
#   env: APPLE_SIGNING_IDENTITY   "Developer ID Application: Name (TEAMID)",
#                                 in a keychain codesign can read; unset or
#                                 empty signs ad hoc
#        MACOS_NOTARIZE           "true" notarizes the app, then the image
#                                 (packaging/macos/notarize.sh, which needs
#                                 APPLE_ID, APPLE_PASSWORD, APPLE_TEAM_ID)
#
# With a Developer ID the app is signed with the hardened runtime and a
# secure timestamp, both of which notarization requires, and the image is
# signed too. No entitlements: QuickPlay runs no generated code, loads no
# library of another team and records nothing. Notarized, the app and the
# image each carry their ticket and open like any other download.
#
# Ad-hoc signing ("-") is what is left without a certificate, the macOS
# counterpart of the self-signed Windows one: the bundle is sealed
# (tampering breaks it), but no Apple Developer ID vouches for it. Its
# identity is the hash of the code it signs, so every build has a new one.
# Gatekeeper blocks the first launch of a downloaded copy: on macOS 15
# Sequoia and later the user allows it in System Settings › Privacy &
# Security (Open Anyway), on earlier versions with right-click › Open.
# Apple silicon refuses to run unsigned code at all, so a signature is not
# optional.
set -euo pipefail

if [ $# -ne 3 ]; then
  echo "usage: $0 <binary> <version> <out-dir>" >&2
  exit 2
fi
binary=$1
version=$2
out=$3
# The version goes into a sed replacement, the plist and file names.
if ! [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]]; then
  echo "bundle.sh: not a version: $version" >&2
  exit 2
fi
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

app="$out/WaveFlow QuickPlay.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$binary" "$app/Contents/MacOS/waveflow-quickplay"
chmod 755 "$app/Contents/MacOS/waveflow-quickplay"
cp "$root/assets/icon.icns" "$app/Contents/Resources/icon.icns"
# The document icons Info.plist names per format.
cp "$here"/file-icons/*.icns "$app/Contents/Resources/"
while IFS= read -r icon; do
  if [ ! -f "$app/Contents/Resources/$icon" ]; then
    echo "bundle.sh: Info.plist names $icon, which is not in the bundle" >&2
    exit 1
  fi
done < <(sed -n 's#.*<string>\([a-z0-9]*\.icns\)</string>.*#\1#p' "$here/Info.plist")
cp "$root/LICENSE" "$app/Contents/Resources/LICENSE.txt"
sed "s/@VERSION@/$version/g" "$here/Info.plist" > "$app/Contents/Info.plist"
plutil -lint "$app/Contents/Info.plist"

identity=${APPLE_SIGNING_IDENTITY:-}
notarize=${MACOS_NOTARIZE:-false}
if [ "$notarize" = true ] && [ -z "$identity" ]; then
  echo "bundle.sh: MACOS_NOTARIZE needs APPLE_SIGNING_IDENTITY: Apple notarizes Developer ID signatures only" >&2
  exit 2
fi

if [ -n "$identity" ]; then
  codesign --force --options runtime --timestamp --sign "$identity" "$app"
else
  codesign --force --sign - --timestamp=none "$app"
fi
codesign --verify --strict --verbose=2 "$app"
codesign --display --verbose=2 "$app" 2>&1 | grep -E '^(Identifier|Format|Signature|Authority|TeamIdentifier|Timestamp|CodeDirectory)[ =]'
# Before the image is made, so the copy inside it carries the ticket.
if [ "$notarize" = true ]; then
  bash "$here/notarize.sh" "$app"
fi

# The image is staged, built and verified in a folder of this run's own,
# then moved over the previous one: a failed build leaves that image alone
# and no half-written one behind.
stage=$(mktemp -d "$out/dmg-stage.XXXXXX")
trap 'rm -rf "$stage"' EXIT
mkdir "$stage/root"
cp -R "$app" "$stage/root/"
ln -s /Applications "$stage/root/Applications"
dmg="$out/waveflow-quickplay_${version}_macos-universal.dmg"
hdiutil create -volname "WaveFlow QuickPlay $version" -srcfolder "$stage/root" \
  -fs HFS+ -format UDZO -ov "$stage/image.dmg"
hdiutil verify "$stage/image.dmg"
# Signed and notarized under its final name, still in the staging folder:
# a refusal leaves the previous image alone, as a failed build does.
staged="$stage/$(basename "$dmg")"
mv "$stage/image.dmg" "$staged"
if [ -n "$identity" ]; then
  codesign --force --timestamp --sign "$identity" "$staged"
  codesign --verify --strict --verbose=2 "$staged"
fi
if [ "$notarize" = true ]; then
  bash "$here/notarize.sh" "$staged"
fi
mv -f "$staged" "$dmg"
echo "$dmg"
