#!/usr/bin/env bash
#
# Build a signed, notarized macOS .dmg of the layerling desktop app, with no prompts.
#
#   src-tauri/release-mac.sh
#
# Steps:
#   1. Finds the "Developer ID Application" signing identity in the keychain.
#   2. Builds the app and its dmg with Tauri (which runs `npm run export` first). With
#      APPLE_SIGNING_IDENTITY set, Tauri signs the .app with hardened runtime.
#   3. Signs the dmg itself (Tauri leaves it unsigned).
#   4. Sends the dmg to Apple's notary service and waits for the verdict.
#   5. Staples the ticket to the dmg, so Gatekeeper accepts it offline too, and checks it.
#
# Settings (all optional):
#   NOTARY_PROFILE     notarytool keychain profile to use (default: canvasolio). Create one with
#                      xcrun notarytool store-credentials <name> --apple-id <id> --team-id <team>
#   SIGNING_IDENTITY   full name or SHA-1 of the certificate, when there is more than one
#   KEYCHAIN_PASSWORD  unlocks the login keychain first, for a locked session or CI
#   SKIP_NOTARIZE=1    stop after signing (for a quick local build)
#   TAURI_CLI          path to the tauri CLI, if it is not found by itself

set -euo pipefail

cd "$(dirname "$0")/.."
ROOT=$(pwd)
NOTARY_PROFILE="${NOTARY_PROFILE:-canvasolio}"

step() { printf '\n==> %s\n' "$*"; }
fail() { printf 'error: %s\n' "$*" >&2; exit 1; }

# --- tauri CLI -----------------------------------------------------------------
# layerling has no @tauri-apps/cli dependency of its own: take a local one if there is one, then the
# sibling Inkolio checkout's, and download the pinned major version as the last resort.
if [[ -z "${TAURI_CLI:-}" ]]; then
  for candidate in "$ROOT/node_modules/.bin/tauri" "$ROOT/../app.inkolio/node_modules/.bin/tauri"; do
    if [[ -x "$candidate" ]]; then TAURI_CLI="$candidate"; break; fi
  done
fi
if [[ -n "${TAURI_CLI:-}" ]]; then
  TAURI=("$TAURI_CLI")
else
  TAURI=(npx --yes @tauri-apps/cli@2)
fi
[[ -f "$HOME/.cargo/env" ]] && . "$HOME/.cargo/env"
command -v cargo >/dev/null || fail "Rust is not installed (https://rustup.rs)."

# --- signing identity ----------------------------------------------------------
if [[ -n "${SIGNING_IDENTITY:-}" ]]; then
  IDENTITY="$SIGNING_IDENTITY"
else
  IDENTITY=$(security find-identity -v -p codesigning | grep "Developer ID Application" | head -n1 | sed -E 's/.*"(.*)"/\1/' || true)
fi
[[ -n "${IDENTITY:-}" ]] || fail "no 'Developer ID Application' identity in the keychain (security find-identity -v -p codesigning)."
step "signing identity: $IDENTITY"

if [[ -n "${KEYCHAIN_PASSWORD:-}" ]]; then
  LOGIN_KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"
  step "unlocking login keychain"
  security unlock-keychain -p "$KEYCHAIN_PASSWORD" "$LOGIN_KEYCHAIN"
  security set-key-partition-list -S apple-tool:,apple: -s -k "$KEYCHAIN_PASSWORD" "$LOGIN_KEYCHAIN" >/dev/null 2>&1 || true
fi

# Check the notary profile before the long build, not after it.
if [[ "${SKIP_NOTARIZE:-}" != "1" ]]; then
  step "checking notary profile '$NOTARY_PROFILE'"
  xcrun notarytool history --keychain-profile "$NOTARY_PROFILE" >/dev/null 2>&1 \
    || fail "notary profile '$NOTARY_PROFILE' does not work. Set NOTARY_PROFILE, or create it with: xcrun notarytool store-credentials $NOTARY_PROFILE --apple-id <id> --team-id <team>"
fi

# --- stale dmg state -----------------------------------------------------------
# An interrupted build leaves its read-write rw.*.dmg image mounted, and Tauri's bundle_dmg.sh then fails
# with an unclear error. Detach only those layerling temp images, never other volumes.
step "clearing stale layerling dmg mounts"
hdiutil info 2>/dev/null | awk '
  /^================/ { stray=0; done=0 }
  /^image-path/      { if ($0 ~ /\/rw\.[0-9]+\.layerling.*\.dmg/) stray=1 }
  /^\/dev\/disk[0-9]+[[:space:]]/ { if (stray && !done) { print $1; done=1 } }
' | while read -r dev; do
  echo "    detaching $dev"
  hdiutil detach "$dev" -force >/dev/null 2>&1 || true
done
find src-tauri/target -name "rw.*.dmg" -delete 2>/dev/null || true

# --- build and sign ------------------------------------------------------------
step "building the app and dmg"
export APPLE_SIGNING_IDENTITY="$IDENTITY"
"${TAURI[@]}" build --bundles dmg

DMG=$(ls -t src-tauri/target/release/bundle/dmg/*.dmg 2>/dev/null | head -n1 || true)
[[ -n "${DMG:-}" ]] || fail "the build finished but produced no .dmg."

step "signing the dmg"
codesign --force --sign "$IDENTITY" --timestamp "$DMG"
codesign --verify --verbose=1 "$DMG"

# --- notarize and staple -------------------------------------------------------
if [[ "${SKIP_NOTARIZE:-}" == "1" ]]; then
  step "SKIP_NOTARIZE=1: signed, not notarized"
else
  step "notarizing (usually a few minutes)"
  SUBMIT_LOG=$(mktemp)
  trap 'rm -f "$SUBMIT_LOG"' EXIT
  xcrun notarytool submit "$DMG" --keychain-profile "$NOTARY_PROFILE" --wait 2>&1 | tee "$SUBMIT_LOG"
  if ! grep -q "status: Accepted" "$SUBMIT_LOG"; then
    SUBMISSION=$(grep -m1 -oE "id: [0-9a-f-]{36}" "$SUBMIT_LOG" | cut -d' ' -f2 || true)
    [[ -n "$SUBMISSION" ]] && xcrun notarytool log "$SUBMISSION" --keychain-profile "$NOTARY_PROFILE" || true
    fail "Apple did not accept the dmg (log above)."
  fi

  step "stapling the ticket"
  xcrun stapler staple "$DMG"
  xcrun stapler validate "$DMG"

  step "checking with Gatekeeper"
  spctl -a -t open --context context:primary-signature -vv "$DMG"
fi

printf '\nDone: %s/%s\n' "$ROOT" "$DMG"
