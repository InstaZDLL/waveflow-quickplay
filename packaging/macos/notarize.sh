#!/usr/bin/env bash
# Notarizes a macOS app bundle or disk image and staples its ticket.
#
#   packaging/macos/notarize.sh <path to a .app or a .dmg>
#   env: APPLE_ID, APPLE_PASSWORD (an app-specific password), APPLE_TEAM_ID
#
# packaging/macos/bundle.sh runs it twice when MACOS_NOTARIZE is true: on
# the app before it goes into the disk image, so the copy dragged to
# Applications carries its own ticket and opens offline, then on the image,
# which is the file a browser downloads and Gatekeeper assesses first. Both
# must already be signed with a Developer ID. The script submits the file,
# waits for Apple's verdict, staples the ticket and fails unless Gatekeeper
# then reads it as notarized. Same steps as WaveFlow's notarize-dmg.sh.
set -euo pipefail

target=${1:?usage: notarize.sh <path to a .app or a .dmg>}
: "${APPLE_ID:?APPLE_ID is not set}"
: "${APPLE_PASSWORD:?APPLE_PASSWORD is not set}"
: "${APPLE_TEAM_ID:?APPLE_TEAM_ID is not set}"

target=${target%/}
case "$target" in
  *.app) kind=app ;;
  *.dmg) kind=dmg ;;
  *)
    echo "::error::notarize.sh: neither a .app nor a .dmg: $target" >&2
    exit 2
    ;;
esac
if [ ! -e "$target" ]; then
  echo "::error::notarize.sh: no such file: $target" >&2
  exit 1
fi
echo "[notarize] $target"

# Apple accepts an unsigned file too, but Gatekeeper's assessment below
# reads the file's own signature: check it is there before the upload.
codesign --verify --strict --verbose=2 "$target"

# The notary service takes a file, not a folder: an app goes up as a zip
# made by ditto, which keeps the bundle's symlinks and extended attributes.
work=""
cleanup() { if [ -n "$work" ]; then rm -rf "$work"; fi; }
trap cleanup EXIT
upload=$target
if [ "$kind" = app ]; then
  work=$(mktemp -d "${TMPDIR:-/tmp}/quickplay-notarize.XXXXXX")
  upload="$work/app.zip"
  ditto -c -k --keepParent "$target" "$upload"
fi

auth=(--apple-id "$APPLE_ID" --password "$APPLE_PASSWORD" --team-id "$APPLE_TEAM_ID")

# `submit --wait` exits 0 on an Invalid verdict, and a timeout leaves no
# status at all, so the verdict is read from the JSON, never from the exit
# code. `|| true` keeps the output of a failed upload for the message below.
result=$(xcrun notarytool submit "$upload" "${auth[@]}" --wait --timeout 1h --output-format json || true)
read -r submission_id status < <(
  printf '%s' "$result" | python3 -c '
import json, sys
try:
    d = json.load(sys.stdin)
except ValueError:
    d = {}
print(d.get("id") or "-", d.get("status") or "-")
'
) || true
# An interpreter that ends its lines with CRLF would leave a carriage return
# on the status, which then never equals "Accepted".
status=${status%$'\r'}
submission_id=${submission_id:--} status=${status:--}
echo "[notarize] submission $submission_id: $status"
if [ "$status" != "Accepted" ]; then
  printf '%s\n' "$result" >&2
  if [ "$submission_id" != "-" ]; then
    xcrun notarytool log "$submission_id" "${auth[@]}" >&2 || true
  fi
  echo "::error::$target was not notarized (status: $status)" >&2
  exit 1
fi

# The ticket can take a moment to be served after the verdict; a first
# "Record not found" from the stapler is that delay, not a refusal.
for attempt in 1 2 3; do
  if xcrun stapler staple "$target"; then
    break
  fi
  if [ "$attempt" -eq 3 ]; then
    echo "::error::Could not staple the notarization ticket to $target" >&2
    exit 1
  fi
  sleep 30
done
xcrun stapler validate "$target"

# An app is assessed as something to run, an image as something to open.
# `|| true`: a refusal must reach the message below, not stop the script
# before the assessment is printed.
if [ "$kind" = app ]; then
  assessment=$(spctl --assess --type exec --verbose=4 "$target" 2>&1 || true)
else
  assessment=$(spctl --assess --type open --context context:primary-signature --verbose=4 "$target" 2>&1 || true)
fi
echo "$assessment"
if ! printf '%s\n' "$assessment" | grep -Fx "source=Notarized Developer ID" >/dev/null; then
  echo "::error::Gatekeeper does not accept $target as notarized" >&2
  exit 1
fi
