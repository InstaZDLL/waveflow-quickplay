#!/usr/bin/env bash
# Test bench for packaging/macos/notarize.sh and the signing half of
# packaging/macos/bundle.sh, runnable on Linux:
#
#   bash scripts/tests/macos-signing.test.sh
#
# No Mac, no certificate and no Apple credentials: codesign, xcrun
# (notarytool, stapler), spctl, ditto, hdiutil, plutil and sleep are
# replaced by fakes in a temporary PATH, each told how to answer through
# FAKE_* variables and logging every call. What this proves is the scripts'
# logic: which identity signs what and in which order, which verdicts are
# accepted, how often the stapler is tried, and that only Gatekeeper's
# "Notarized Developer ID" lets a file pass. What it cannot prove is how
# Apple's tools really answer; that happens in the release run. python3 is
# the real one. Adapted from WaveFlow's notarize-dmg.test.sh.

set -u

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../.." && pwd)
NOTARIZE="$REPO/packaging/macos/notarize.sh"
BUNDLE="$REPO/packaging/macos/bundle.sh"
ROOT=$(mktemp -d "${TMPDIR:-/tmp}/quickplay-signing-test.XXXXXX")
trap 'rm -rf "$ROOT"' EXIT

FAKEBIN="$ROOT/bin"
mkdir -p "$FAKEBIN"

fake() {
  cat >"$FAKEBIN/$1"
  chmod +x "$FAKEBIN/$1"
}

# `--display` prints what bundle.sh reads back; anything else just answers.
fake codesign <<'EOF'
#!/usr/bin/env bash
echo "codesign $*" >>"$FAKE_LOG"
case " $* " in
  *" --display "*)
    echo "Identifier=app.waveflow.quickplay" >&2
    echo "Format=app bundle with Mach-O universal (x86_64 arm64)" >&2
    echo "Signature=fake" >&2
    ;;
esac
exit "${FAKE_CODESIGN_RC:-0}"
EOF

fake sleep <<'EOF'
#!/usr/bin/env bash
echo "sleep $*" >>"$FAKE_LOG"
EOF

fake plutil <<'EOF'
#!/usr/bin/env bash
echo "plutil $*" >>"$FAKE_LOG"
EOF

# The archive is the last argument.
fake ditto <<'EOF'
#!/usr/bin/env bash
echo "ditto $*" >>"$FAKE_LOG"
for last; do :; done
: >"$last"
EOF

# `create` writes the image, its last argument.
fake hdiutil <<'EOF'
#!/usr/bin/env bash
echo "hdiutil $*" >>"$FAKE_LOG"
if [ "$1" = create ]; then
  for last; do :; done
  : >"$last"
fi
EOF

# FAKE_SUBMIT: accepted | invalid | timeout | upload
# FAKE_STAPLE_FAILS: how many staple calls fail before one succeeds
fake xcrun <<'EOF'
#!/usr/bin/env bash
echo "xcrun $*" >>"$FAKE_LOG"
case "$1 $2" in
  "notarytool submit")
    case "${FAKE_SUBMIT:-accepted}" in
      accepted) echo '{"id":"sub-1","status":"Accepted","message":"Processing complete"}' ;;
      invalid) echo '{"id":"sub-1","status":"Invalid","message":"Processing complete"}' ;;
      timeout)
        echo '{"id":"sub-1","message":"Timeout of 3600 second(s) was reached before processing completed."}'
        exit 124
        ;;
      upload)
        echo 'Error: HTTP status code: 401. Unable to authenticate.' >&2
        exit 69
        ;;
    esac
    ;;
  "notarytool log") echo '{"status":"Invalid","issues":[{"message":"fake issue"}]}' ;;
  "stapler staple")
    tries=$(grep -c "stapler staple" "$FAKE_LOG")
    if [ "$tries" -le "${FAKE_STAPLE_FAILS:-0}" ]; then
      echo "The staple and validate action failed! Error 65." >&2
      exit 65
    fi
    echo "The staple and validate action worked!"
    ;;
  "stapler validate") echo "The validate action worked!" ;;
esac
EOF

# FAKE_GATEKEEPER: notarized | unnotarized, for every assessment
# FAKE_GATEKEEPER_IMAGE: the same, for an image (`--type open`) only
fake spctl <<'EOF'
#!/usr/bin/env bash
echo "spctl $*" >>"$FAKE_LOG"
answer=${FAKE_GATEKEEPER:-notarized}
case " $* " in
  *" --type open "*) answer=${FAKE_GATEKEEPER_IMAGE:-$answer} ;;
esac
if [ "$answer" = notarized ]; then
  echo "accepted" >&2
  echo "source=Notarized Developer ID" >&2
else
  echo "rejected" >&2
  echo "source=Unnotarized Developer ID" >&2
  exit 3
fi
EOF

PASS=0
FAIL=0
CASE=""
CASE_NAME=""
RC=0
TARGET=""

# new_case <name> [app|dmg|none|other, default dmg]
new_case() {
  CASE_NAME=$1
  CASE="$ROOT/case-$PASS-$FAIL-$RANDOM"
  mkdir -p "$CASE/out"
  : >"$CASE/log"
  case "${2:-dmg}" in
    app)
      TARGET="$CASE/WaveFlow QuickPlay.app"
      mkdir -p "$TARGET/Contents"
      ;;
    dmg)
      TARGET="$CASE/quickplay.dmg"
      : >"$TARGET"
      ;;
    none) TARGET="$CASE/missing.dmg" ;;
    other)
      TARGET="$CASE/quickplay.zip"
      : >"$TARGET"
      ;;
  esac
}

# notarize [VAR=value ...]: notarize.sh on the case's target, with the
# credentials set unless a case blanks them, and the fakes first in PATH.
notarize() {
  env FAKE_LOG="$CASE/log" PATH="$FAKEBIN:$PATH" TMPDIR="$CASE" \
    APPLE_ID=dev@example.invalid APPLE_PASSWORD=fake APPLE_TEAM_ID=TEAM000000 \
    "$@" bash "$NOTARIZE" "$TARGET" >"$CASE/stdout" 2>"$CASE/stderr"
  RC=$?
}

# bundle [VAR=value ...]: bundle.sh on a stand-in binary, signing variables
# cleared unless the case sets them.
bundle() {
  : >"$CASE/binary"
  env -u APPLE_SIGNING_IDENTITY -u MACOS_NOTARIZE \
    FAKE_LOG="$CASE/log" PATH="$FAKEBIN:$PATH" TMPDIR="$CASE" \
    APPLE_ID=dev@example.invalid APPLE_PASSWORD=fake APPLE_TEAM_ID=TEAM000000 \
    "$@" bash "$BUNDLE" "$CASE/binary" 9.9.9 "$CASE/out" >"$CASE/stdout" 2>"$CASE/stderr"
  RC=$?
}

check() {
  local what=$1
  shift
  if "$@"; then
    PASS=$((PASS + 1))
  else
    FAIL=$((FAIL + 1))
    echo "FAIL [$CASE_NAME] $what"
    echo "  stdout: $(tr '\n' '|' <"$CASE/stdout")"
    echo "  stderr: $(tr '\n' '|' <"$CASE/stderr")"
    echo "  calls:  $(tr '\n' '|' <"$CASE/log")"
  fi
}

calls() { grep -c -- "$1" "$CASE/log"; }
says() { grep -q -- "$1" "$CASE/stdout" "$CASE/stderr"; }
# line_of <pattern>: the number of the first call that matches, 0 if none.
line_of() {
  local n
  n=$(grep -n -m1 -- "$1" "$CASE/log" | cut -d: -f1)
  echo "${n:-0}"
}
before() { [ "$(line_of "$1")" -gt 0 ] && [ "$(line_of "$1")" -lt "$(line_of "$2")" ]; }

# ── notarize.sh ─────────────────────────────────────────────────────────

new_case "image accepted"
notarize
check "exit 0" [ "$RC" = 0 ]
check "checks the signature first" [ "$(head -n 1 "$CASE/log" | cut -c1-17)" = "codesign --verify" ]
check "submits the image itself" [ "$(calls "notarytool submit $TARGET ")" = 1 ]
check "no archive for an image" [ "$(calls 'ditto')" = 0 ]
check "waits for the verdict" says "submission sub-1: Accepted"
check "staples once" [ "$(calls 'stapler staple')" = 1 ]
check "validates the ticket" [ "$(calls 'stapler validate')" = 1 ]
check "asks Gatekeeper about an image to open" [ "$(calls 'spctl --assess --type open')" = 1 ]
check "no notary log on success" [ "$(calls 'notarytool log')" = 0 ]

new_case "app accepted" app
notarize
check "exit 0" [ "$RC" = 0 ]
check "archives the bundle" [ "$(calls 'ditto -c -k --keepParent')" = 1 ]
check "submits the archive, not the folder" [ "$(calls 'notarytool submit .*/app.zip ')" = 1 ]
check "staples the bundle, not the archive" [ "$(calls "stapler staple $TARGET\$")" = 1 ]
check "asks Gatekeeper about an app to run" [ "$(calls 'spctl --assess --type exec')" = 1 ]
check "leaves no archive behind" [ -z "$(find "$CASE" -name app.zip)" ]

new_case "app with a trailing slash" app
TARGET="$TARGET/"
notarize
check "exit 0" [ "$RC" = 0 ]
check "still an app" [ "$(calls 'spctl --assess --type exec')" = 1 ]

new_case "invalid verdict"
notarize FAKE_SUBMIT=invalid
check "exit 1" [ "$RC" = 1 ]
check "says the status" says "not notarized (status: Invalid)"
check "prints the notary log" says "fake issue"
check "does not staple" [ "$(calls 'stapler staple')" = 0 ]

new_case "timeout"
notarize FAKE_SUBMIT=timeout
check "exit 1" [ "$RC" = 1 ]
check "a missing status is not a verdict" says "not notarized (status: -)"
check "asks the log of the submission" [ "$(calls 'notarytool log sub-1')" = 1 ]
check "does not staple" [ "$(calls 'stapler staple')" = 0 ]

new_case "failed upload"
notarize FAKE_SUBMIT=upload
check "exit 1" [ "$RC" = 1 ]
check "keeps the tool's message" says "Unable to authenticate"
check "no submission, no log asked" [ "$(calls 'notarytool log')" = 0 ]

new_case "ticket served on the second try"
notarize FAKE_STAPLE_FAILS=1
check "exit 0" [ "$RC" = 0 ]
check "staples twice" [ "$(calls 'stapler staple')" = 2 ]
check "waits once between them" [ "$(calls 'sleep 30')" = 1 ]

new_case "ticket never served"
notarize FAKE_STAPLE_FAILS=3
check "exit 1" [ "$RC" = 1 ]
check "three tries" [ "$(calls 'stapler staple')" = 3 ]
check "two waits" [ "$(calls 'sleep 30')" = 2 ]
check "says it could not staple" says "Could not staple"
check "Gatekeeper not asked" [ "$(calls 'spctl')" = 0 ]

new_case "Gatekeeper refuses"
notarize FAKE_GATEKEEPER=unnotarized
check "exit 1" [ "$RC" = 1 ]
check "prints the assessment" says "source=Unnotarized Developer ID"
check "says why" says "does not accept .* as notarized"

new_case "unsigned file"
notarize FAKE_CODESIGN_RC=1
check "exit non-zero" [ "$RC" != 0 ]
check "nothing submitted" [ "$(calls 'notarytool')" = 0 ]

new_case "no file" none
notarize
check "exit 1" [ "$RC" = 1 ]
check "says so" says "no such file"
check "nothing submitted" [ "$(calls 'notarytool')" = 0 ]

new_case "neither an app nor an image" other
notarize
check "exit 2" [ "$RC" = 2 ]
check "nothing submitted" [ "$(calls 'notarytool')" = 0 ]

new_case "missing credentials"
notarize APPLE_PASSWORD=
check "exit non-zero" [ "$RC" != 0 ]
check "names the variable" says "APPLE_PASSWORD is not set"
check "nothing submitted" [ "$(calls 'notarytool')" = 0 ]

# ── bundle.sh ───────────────────────────────────────────────────────────

IDENTITY="Developer ID Application: Example (TEAM000000)"
DMG_NAME="waveflow-quickplay_9.9.9_macos-universal.dmg"

new_case "bundle, ad hoc"
bundle
check "exit 0" [ "$RC" = 0 ]
check "signs the app ad hoc" [ "$(calls 'codesign --force --sign - --timestamp=none .*QuickPlay.app$')" = 1 ]
check "no hardened runtime asked" [ "$(calls 'options runtime')" = 0 ]
check "the image is not signed" [ "$(calls "codesign --force .*$DMG_NAME")" = 0 ]
check "nothing notarized" [ "$(calls 'notarytool')" = 0 ]
check "the image is delivered" [ -f "$CASE/out/$DMG_NAME" ]

new_case "bundle, empty identity is ad hoc"
bundle APPLE_SIGNING_IDENTITY=
check "exit 0" [ "$RC" = 0 ]
check "signs the app ad hoc" [ "$(calls 'codesign --force --sign - ')" = 1 ]

new_case "bundle, Developer ID"
bundle APPLE_SIGNING_IDENTITY="$IDENTITY"
check "exit 0" [ "$RC" = 0 ]
check "app: hardened runtime, timestamp, the identity" \
  [ "$(calls "codesign --force --options runtime --timestamp --sign $IDENTITY .*QuickPlay.app\$")" = 1 ]
check "image: timestamp, the identity" [ "$(calls "codesign --force --timestamp --sign $IDENTITY .*$DMG_NAME\$")" = 1 ]
check "nothing signed ad hoc" [ "$(calls 'codesign --force --sign - ')" = 0 ]
check "the app is signed before the image is made" before 'codesign --force --options runtime' 'hdiutil create'
check "nothing notarized without being asked" [ "$(calls 'notarytool')" = 0 ]
check "the image is delivered" [ -f "$CASE/out/$DMG_NAME" ]

new_case "bundle, Developer ID and notarization"
bundle APPLE_SIGNING_IDENTITY="$IDENTITY" MACOS_NOTARIZE=true
check "exit 0" [ "$RC" = 0 ]
check "two submissions" [ "$(calls 'notarytool submit')" = 2 ]
check "the app is stapled before the image is made" before 'stapler staple .*QuickPlay.app$' 'hdiutil create'
check "the image is signed before it is submitted" before "codesign --force --timestamp --sign .*$DMG_NAME\$" "notarytool submit .*$DMG_NAME "
check "the image is stapled" [ "$(calls "stapler staple .*$DMG_NAME\$")" = 1 ]
check "the image is delivered" [ -f "$CASE/out/$DMG_NAME" ]

new_case "bundle, the image is refused"
echo previous >"$CASE/out/$DMG_NAME"
bundle APPLE_SIGNING_IDENTITY="$IDENTITY" MACOS_NOTARIZE=true FAKE_GATEKEEPER_IMAGE=unnotarized
check "exit non-zero" [ "$RC" != 0 ]
check "the previous image is left alone" [ "$(cat "$CASE/out/$DMG_NAME")" = previous ]
check "no staging folder left" [ -z "$(find "$CASE/out" -name 'dmg-stage.*')" ]

new_case "bundle, notarization without an identity"
bundle MACOS_NOTARIZE=true
check "exit 2" [ "$RC" = 2 ]
check "says why" says "MACOS_NOTARIZE needs APPLE_SIGNING_IDENTITY"
check "nothing signed" [ "$(calls 'codesign --force')" = 0 ]

echo "macos-signing: $PASS passed, $FAIL failed"
[ "$FAIL" = 0 ]
