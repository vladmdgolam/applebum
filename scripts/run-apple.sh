#!/bin/bash
# Build, bundle, sign and open Applebum. MusicKit only works from a signed
# bundle whose App ID has MusicKit enabled.
#
#   scripts/run-apple.sh          build and open from target/release
#   scripts/run-apple.sh install   also replace the Dock's copy, by default
#                                  /Applications/Applebum.app (APP_DIR overrides)
set -euo pipefail
cd "$(dirname "$0")/.."
profile="${PROFILE:-release}"
export LIBCLANG_PATH="$(dirname "$(xcrun --find clang)")/../lib"
if [ "$profile" = release ]; then cargo build --release; else cargo build; fi
app="target/$profile/Applebum.app"
# Your own App ID, with MusicKit enabled. See the README. Kept out of the repo.
[ -f .applebum.env ] && . ./.applebum.env
export BUNDLE_ID="${BUNDLE_ID:?Set BUNDLE_ID to your App ID, or put BUNDLE_ID=... in .applebum.env. See the README.}"
export CODESIGN_IDENTITY="${CODESIGN_IDENTITY:-$(security find-identity -v -p codesigning | grep -m1 'Apple Development' | sed -E 's/.*"(.*)"/\1/')}"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
packaging/macos/bundle.sh "target/$profile/applebum" "$app" "$version" >/dev/null
if [ "${1:-}" = install ]; then
    installed="${APP_DIR:-/Applications}/Applebum.app"
    osascript -e 'quit app "Applebum"' >/dev/null 2>&1 || true
    sleep 1
    if ! rm -rf "$installed"; then
        echo "can't replace $installed; run with sudo or set APP_DIR" >&2
        exit 1
    fi
    ditto "$app" "$installed"
    codesign --verify --deep --strict "$installed"
    app="$installed"
fi
echo "$app"
[ "${NO_OPEN:-}" = 1 ] || open "$app"
