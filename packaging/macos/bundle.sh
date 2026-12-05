#!/bin/bash
# Build Applebum.app from the binary, on a Mac.
#
#   packaging/macos/bundle.sh <binary> <output.app> <version>
#
# BUNDLE_ID is the App ID MusicKit is enabled for; releases use
# src/updates.rs's BUNDLE_ID. CODESIGN_IDENTITY picks the certificate: a
# "Developer ID Application" one signs with the hardened runtime and a
# timestamp, as notarization needs; anything else signs as it is, and none
# signs ad hoc, which MusicKit refuses.
set -euo pipefail

binary="$1"
app="$2"
version="$3"
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
identifier="${BUNDLE_ID:?Set BUNDLE_ID to the App ID with MusicKit enabled}"

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/Licenses"
cp "$binary" "$app/Contents/MacOS/Applebum"
chmod 755 "$app/Contents/MacOS/Applebum"
# The build number has to be numbers: a release candidate's -rc1 comes off.
build="${version%%-*}"
sed -e "s/__VERSION__/$version/g" -e "s/__BUILD__/$build/g" -e "s/__IDENTIFIER__/$identifier/g" \
    "$here/Info.plist" > "$app/Contents/Info.plist"
# Starting in the tray at login: a login item cannot pass --start-hidden, so
# SMAppService registers this agent from the bundle instead.
mkdir -p "$app/Contents/Library/LaunchAgents"
sed "s/__IDENTIFIER__/$identifier/g" "$here/autostart.plist" \
    > "$app/Contents/Library/LaunchAgents/$identifier.autostart.plist"

iconset="$(mktemp -d)/applebum.iconset"
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
    sips -z $size $size "$here/icon-1024.png" --out "$iconset/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z $double $double "$here/icon-1024.png" --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$app/Contents/Resources/applebum.icns"

# The licences of Applebum and of everything built into it.
cp "$root/LICENSE" "$app/Contents/Resources/Licenses/LICENSE.txt"
python3 "$root/scripts/third-party-notices.py" "$app/Contents/Resources/Licenses/THIRD-PARTY-NOTICES.txt"

identity="${CODESIGN_IDENTITY:-}"
case "$identity" in
    "Developer ID Application"*)
        codesign --force --timestamp --options runtime \
            --entitlements "$here/Applebum.entitlements" --sign "$identity" "$app" ;;
    "") codesign --force --sign - "$app" ;;
    *) codesign --force --sign "$identity" "$app" ;;
esac
codesign --verify --strict "$app"
echo "$app"
