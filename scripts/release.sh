#!/bin/bash
# Build, sign, notarize and publish an Applebum release from this Mac.
#
#   scripts/release.sh            build v<Cargo.toml version> as a draft release
#   scripts/release.sh --publish  publish it at once
#   scripts/release.sh --local    build and check it, upload nothing
#
# Needs, all on this Mac and none in the repository:
#   - a "Developer ID Application" certificate in the keychain;
#   - the App Store Connect API key notarytool signs in with:
#     $ASC_API_KEY_ID, $ASC_API_ISSUER_ID and
#     ~/.appstoreconnect/private_keys/AuthKey_<id>.p8;
#   - the update signing key, ~/.applebum/update-signing-key.pem, whose public
#     half is assets/update-public-key.hex. Lose it and installed copies can
#     no longer update themselves, so keep a backup.
#
# What it makes is what the in-app updater looks for: applebum-v<version>-
# macos-arm64.dmg, and checksums.txt with its Ed25519 signature.
set -euo pipefail
cd "$(dirname "$0")/.."

mode="${1:-draft}"
version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
tag="v$version"
name="applebum-$tag-macos-arm64.dmg"
out="target/release-$tag"
signing_key="$HOME/.applebum/update-signing-key.pem"
api_key="$HOME/.appstoreconnect/private_keys/AuthKey_${ASC_API_KEY_ID:?Set ASC_API_KEY_ID}.p8"

fail() { echo "release: $*" >&2; exit 1; }

[ -f "$signing_key" ] || fail "no update signing key at $signing_key"
[ -f "$api_key" ] || fail "no App Store Connect key at $api_key"
: "${ASC_API_ISSUER_ID:?Set ASC_API_ISSUER_ID}"
public="$(openssl pkey -in "$signing_key" -pubout -outform DER | tail -c 32 | xxd -p -c 64)"
[ "$public" = "$(tr -d '[:space:]' < assets/update-public-key.hex)" ] \
    || fail "the signing key doesn't match assets/update-public-key.hex"
identity="$(security find-identity -v -p codesigning | grep -m1 'Developer ID Application' | sed -E 's/.*"(.*)"/\1/')"
[ -n "$identity" ] || fail "no Developer ID Application certificate in the keychain"
if [ "$mode" != --local ]; then
    [ -z "$(git status --porcelain)" ] || fail "commit or stash your changes first"
    [ -f "packaging/release-notes/$tag.md" ] || fail "write packaging/release-notes/$tag.md first"
    ! gh release view "$tag" >/dev/null 2>&1 || fail "$tag is already released"
fi

export LIBCLANG_PATH="$(dirname "$(xcrun --find clang)")/../lib"
cargo build --release --locked
rm -rf "$out" && mkdir -p "$out"

# The App ID releases are signed under, as the updater expects it.
export BUNDLE_ID="$(sed -n 's/^pub const BUNDLE_ID: &str = "\(.*\)";/\1/p' src/updates.rs)"
export CODESIGN_IDENTITY="$identity"
app="$out/Applebum.app"
packaging/macos/bundle.sh target/release/applebum "$app" "$version" >/dev/null
[ "$("$app/Contents/MacOS/Applebum" --version)" = "applebum $version" ] \
    || fail "the app doesn't say it is applebum $version"

notarize() {
    xcrun notarytool submit "$1" --wait \
        --key "$api_key" --key-id "$ASC_API_KEY_ID" --issuer "$ASC_API_ISSUER_ID"
}

# The app first, so it carries its own ticket once copied out of the image.
ditto -c -k --keepParent "$app" "$out/Applebum.zip"
notarize "$out/Applebum.zip"
xcrun stapler staple "$app"
rm "$out/Applebum.zip"

stage="$out/dmg"
mkdir -p "$stage"
ditto "$app" "$stage/Applebum.app"
ln -s /Applications "$stage/Applications"
hdiutil create -volname Applebum -srcfolder "$stage" -format UDZO -ov "$out/$name" >/dev/null
codesign --force --timestamp --sign "$identity" "$out/$name"
notarize "$out/$name"
xcrun stapler staple "$out/$name"
spctl --assess --type open --context context:primary-signature -v "$out/$name"

(cd "$out" && shasum -a 256 "$name" > checksums.txt)
openssl pkeyutl -sign -rawin -inkey "$signing_key" -in "$out/checksums.txt" -out "$out/checksums.txt.sig"
openssl pkey -in "$signing_key" -pubout -out "$out/public.pem"
openssl pkeyutl -verify -rawin -pubin -inkey "$out/public.pem" \
    -in "$out/checksums.txt" -sigfile "$out/checksums.txt.sig" >/dev/null \
    || fail "checksums.txt.sig doesn't verify"
rm "$out/public.pem"

files=("$out/$name" "$out/checksums.txt" "$out/checksums.txt.sig")
if [ "$mode" = --local ]; then
    printf '%s\n' "${files[@]}"
    exit 0
fi
git tag -a "$tag" -m "Applebum $version"
git push origin "$tag"
draft=--draft
[ "$mode" = --publish ] && draft=
gh release create "$tag" "${files[@]}" $draft \
    --title "Applebum $version" --notes-file "packaging/release-notes/$tag.md" \
    $([[ "$version" == *-* ]] && echo --prerelease)
