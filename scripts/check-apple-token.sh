#!/bin/sh
# Checks the privileged Apple Music token Applebum reads, without printing it.
#
#   scripts/check-apple-token.sh
#
# The token comes from APPLEBUM_PRIVILEGED_TOKEN or the file the app reads.
# A lyrics check needs only the developer token; a pins check also needs the
# signed-in user's Media-User-Token, read from MUSIC_USER_TOKEN or the app's
# media-user-token file. The storefront follows the account when the user
# token is available; SONG_ID and PIN_LIMIT override the probes.
set -eu

token="${APPLEBUM_PRIVILEGED_TOKEN:-}"
if [ -z "$token" ]; then
  file="$HOME/Library/Application Support/xyz.vladik.applebum/privileged-token"
  if [ ! -f "$file" ]; then
    echo "No token: set APPLEBUM_PRIVILEGED_TOKEN or write $file" >&2
    exit 1
  fi
  token=$(tr -d '[:space:]' < "$file")
fi

user_token="${MUSIC_USER_TOKEN:-}"
if [ -z "$user_token" ] && [ -f "$HOME/Library/Application Support/xyz.vladik.applebum/media-user-token" ]; then
  user_token=$(tr -d '[:space:]' < "$HOME/Library/Application Support/xyz.vladik.applebum/media-user-token")
fi

auth() {
  if [ -n "$user_token" ]; then
    set -- "$@" -H "Media-User-Token: $user_token"
  fi
  curl -sS -H "Authorization: Bearer $token" -H "Origin: https://music.apple.com" "$@"
}

storefront="${STOREFRONT:-}"
if [ -z "$storefront" ] && [ -n "$user_token" ]; then
  storefront=$(auth "https://amp-api.music.apple.com/v1/me/storefront" 2>/dev/null \
    | python3 -c 'import json,sys; print(json.load(sys.stdin)["data"][0]["id"])' 2>/dev/null || true)
fi
storefront="${storefront:-us}"
song="${SONG_ID:-6781024437}" # "Bohemian Rhapsody", used only as a lyrics probe
body=$(mktemp)
trap 'rm -f "$body"' EXIT

check() {
  label=$1
  url=$2
  shift 2
  code=$(auth "$@" -o "$body" -w '%{http_code}' "$url" || echo 000)
  if [ "$code" = 200 ]; then
    echo "  $label: 200 OK"
  else
    echo "  $label: HTTP $code" >&2
    head -c 300 "$body" >&2
    echo >&2
  fi
}

echo "Privileged token loaded (${#token} characters), storefront $storefront."
check "lyrics" "https://amp-api.music.apple.com/v1/catalog/$storefront/songs/$song/syllable-lyrics"

if [ -n "$user_token" ]; then
  check "pins" "https://amp-api.music.apple.com/v1/me/library/pins?limit=${PIN_LIMIT:-1}&format%5Bresources%5D=map&meta=libraryPin&art%5Burl%5D=f"
  if [ "$code" = 200 ]; then
    pins=$(python3 -c 'import json,sys; print(len(json.load(open(sys.argv[1])).get("data", [])))' "$body" 2>/dev/null || echo "?")
    echo "  pinned items returned: $pins"
  fi
else
  echo "  pins: skipped (set MUSIC_USER_TOKEN or write media-user-token)"
fi
