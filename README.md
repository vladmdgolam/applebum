<p align="center">
  <img src="packaging/macos/icon-1024.png" alt="Applebum icon" width="88" height="88">
</p>

<h1 align="center">Applebum</h1>

<p align="center"><strong>Apple Music, native and fast.</strong><br>A lightweight music app for macOS with a Winamp face.</p>

<p align="center">
  <a href="https://github.com/vladmdgolam/applebum/releases/latest"><strong>Download</strong></a> ·
  <a href="#start-listening">Getting started</a> ·
  <a href="#two-builds">Two builds</a> ·
  <a href="#build-from-source">Build from source</a>
</p>

<p align="center">
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Built_with-Rust-fa2d48" alt="Built with Rust"></a>
  <a href="https://github.com/vladmdgolam/applebum/releases/latest"><img src="https://img.shields.io/badge/macOS_14.4%2B_%C2%B7_Apple_silicon-24292f" alt="macOS 14.4 or later on Apple silicon"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-fa2d48" alt="MIT license"></a>
</p>

Applebum is an Apple Music client written in Rust with
[egui](https://www.egui.rs) and [fastframe](https://fastframe.dev). It's built
on [Spotifast](https://github.com/crmne/spotifast) by Carmine Paolino, which
does the hard part: the interface, the skins and the visualizers. Applebum
replaces Spotify with Apple Music through Apple's own
[MusicKit](https://developer.apple.com/musickit/), and has no browser engine.

**You need an Apple Music subscription.** Applebum decrypts nothing: Apple's
player plays the music, and Applebum only listens to its sound in memory for
the volume, equalizer, visualizers and AirPlay.

![Applebum's Home with pinned items, the playlist library and Made for you](assets/readme/home.png)

[Features](#your-music-on-your-desktop) · [Two builds](#two-builds) · [Install](#install) · [First playback](#start-listening) · [Mini player](#the-winamp-mini-player) · [MilkDrop](#music-in-motion) · [Limits](#known-limits)

## Your music, on your desktop

| Feature | What you can do |
|---|---|
| **Opens quickly** | About 0.5 s to a window, against about 1.3 s for Music.app, measured on one M1 Pro. The playlist you start with is queued from the last launch. |
| **Library and search** | Browse your playlists, albums, artists and library songs, including songs you uploaded. Search Apple Music's catalogue for songs, albums and artists. Music.app doesn't need to be open. |
| **Home** | Made for you, New releases, Recommended for you and Recently played, from Apple Music's own recommendations. |
| **Lyrics** | Timed lyrics from LRCLIB, and the lyrics stored in the files of songs you uploaded. The [hackers build](#two-builds) adds Apple's own timed lyrics. |
| **AirPlay for one app** | Send only Applebum to a HomePod while your Mac keeps its other sound. Choose it in the device menu. |
| **Volume and equalizer** | Apple's player offers apps neither, so Applebum has its own. |
| **Winamp mini player** | Classic Winamp 2 and Windows Media Player skins, with an equalizer, playlist, lyrics and animated sound displays. |
| **MilkDrop** | Music-reactive visuals in a window or full screen. |
| **Desktop controls** | Keyboard shortcuts, media keys, a menu bar icon, and starting with your Mac. |
| **Updates itself** | Releases are signed and notarized, and each copy updates to the next one. |

![Home's New releases, Recently played and Your top artists shelves](assets/readme/home-shelves.png)

## Two builds

Every release has two disk images, built from the same code. They differ in
which of Apple's APIs they use.

- **Applebum** (`applebum-v….dmg`) keeps to **Apple's public MusicKit API**. You
  sign in with the Apple Account on your Mac and set up nothing else.
- **Applebum for hackers** (`applebum-hackers-v….dmg`) also uses **Apple
  Music's private API**, the one Apple's own web player talks to. It needs a
  privileged token that you capture yourself. Without one it behaves like the
  regular build.

| | Applebum | Applebum for hackers |
|---|:---:|:---:|
| Play, queue, search, library, uploaded songs | ✓ | ✓ |
| AirPlay to HomePods, volume, equalizer | ✓ | ✓ |
| Skins and MilkDrop | ✓ | ✓ |
| Home: Made for you, New releases, Recommended, Recently played | ✓ | ✓ |
| Library sorted by what Apple Music played last | ✓ | ✓ |
| Love a song or album | ✓ | ✓ |
| Create a playlist, add songs to one | ✓ | ✓ |
| Lyrics from LRCLIB and from uploaded files | ✓ | ✓ |
| Apple Music's own timed lyrics | | ✓ |
| Items pinned in Apple Music, on Home and atop the library | | ✓ |
| Your top songs and artists, from Apple Music Replay | | ✓ |
| Move or remove a playlist's songs | | ✓ |
| Rename or delete a playlist | | ✓ |

Each build updates itself to the next release of the same build.

### The private token

> [!WARNING]
> The private API is not for third-party apps. Apple doesn't hand out these
> tokens, can change or close the API at any time, and using it may go against
> the Apple Media Services terms. A captured token gives access to your Apple
> Music account, so treat it like a password, never share or commit it, and use
> it with your own account only. This is at your own risk.

The hackers build needs two values from a signed-in session of the
[Apple Music web player](https://music.apple.com): the web player's
**privileged developer token** and your **media user token**.
[MusanovaKit](https://github.com/rryam/MusanovaKit), the library this approach
comes from, explains how to find them in the browser's developer tools.

Save them where Applebum looks:

```sh
dir="$HOME/Library/Application Support/xyz.vladik.applebum"
mkdir -p "$dir"
printf '%s' 'eyJ...' > "$dir/privileged-token"      # the Authorization header, without "Bearer "
printf '%s' '0.AgJV...' > "$dir/media-user-token"   # the Media-User-Token header
chmod 600 "$dir/privileged-token" "$dir/media-user-token"
```

`APPLEBUM_PRIVILEGED_TOKEN` and `APPLEBUM_MEDIA_USER_TOKEN` work too, when
launching from a terminal. `scripts/check-apple-token.sh` verifies both without
printing them. The developer token expires after a few months; when the private
features stop, capture a new one.

## Install

| | |
|---|---|
| **Download** | Get `applebum-v….dmg`, or `applebum-hackers-v….dmg`, from [Releases](https://github.com/vladmdgolam/applebum/releases/latest) and drag Applebum to Applications. |
| **Requirements** | macOS 14.4 or later on Apple silicon, and an Apple Music subscription. |
| **From source** | See [Build from source](#build-from-source). It needs a paid Apple Developer membership. |

## Start listening

1. Open Applebum. macOS asks to let it use **Apple Music**: allow it. That is
   the whole sign-in, with the Apple Account your Mac already uses.
2. Allow **audio capture** when asked. It's how the volume, equalizer,
   visualizers and AirPlay get the sound. Nothing is recorded.
3. Allow **local network** access if you want to play on a HomePod.
4. Pick something and press play. The first song after launch takes 2 to 3 s,
   which Apple's player decides.

If you said no to Apple Music, the window says how to turn it on under
**System Settings → Privacy & Security → Media & Apple Music**.

## The Winamp mini player

A classic look for your music, with Winamp 2 `.wsz` and Windows Media Player
`.wmz` skins, an equalizer, a playlist, and animated sound displays. Switch
with **Cmd+Shift+M**, the shrink button, or Settings.

<p align="center">
  <img src="assets/readme/player.png" alt="Applebum's Winamp mini player with the built-in skin" width="320">
</p>

Windows Media Player skins can also show the lyrics: in the playlist drawer,
in the equalizer drawer, or in a strip under the player. Right-click the skin
to choose.

![Applebum wearing the Windows Media Player skin Headspace, with its equalizer and playlist drawers open](assets/readme/headspace-open.png)

*Headspace isn't included: its license doesn't allow redistribution.
`scripts/install-headspace.sh` downloads it from the Internet Archive into
your skins folder.* Drop any skin on the player, or put it in
`~/Library/Application Support/xyz.vladik.applebum/skins`. Skins run their own
scripts inside the app's interpreter, as they always did, so install ones you
trust.

## Music in motion

MilkDrop, through [projectM](https://github.com/projectM-visualizer/projectm),
reacts to the music playing, with more than 10,000 presets downloaded on first
use. Open it from the visualiser button, Settings, or the mini player's menu.

## Build from source

You need macOS 15 or later on Apple silicon, Xcode, [Rust](https://rustup.rs),
CMake (`brew install cmake`), and a paid
[Apple Developer](https://developer.apple.com/programs/) membership, because
MusicKit only works from a signed app whose App ID has it enabled.

1. Create an App ID at
   https://developer.apple.com/account/resources/identifiers/add/bundleId with
   your own bundle ID, and tick **MusicKit** under **App Services**. It can take
   about 20 minutes to start working; until then you'll see
   `developerTokenRequestFailed` or HTTP 401.
2. Put it in `.applebum.env`, which git ignores:
   ```sh
   echo 'BUNDLE_ID=com.example.applebum' > .applebum.env
   ```
3. Build, sign and open it:
   ```sh
   scripts/run-apple.sh          # build and open from target/release
   scripts/run-apple.sh install  # also replace /Applications/Applebum.app
   ```
   The first build also downloads Mbed TLS. Set `APP_DIR` to install somewhere
   else.

`main` builds the regular Applebum. The
[`05-dec-hackers`](https://github.com/vladmdgolam/applebum/tree/05-dec-hackers)
branch is the same code with the `private-api` Cargo feature on by default; on
`main`, `cargo build --features private-api` does the same. `cargo test --lib`
runs the unit tests.

Releases are made with `scripts/release.sh`, which builds both, signs them
with a Developer ID, notarizes them, and signs the checksums the updater
verifies.

## Known limits

- Only HomePods are offered for AirPlay. Apple TVs need a PIN, which isn't built.
- AirPlay buffers, so visuals can run ahead of a HomePod's sound and pause can lag.
- Apple offers no way to remove a song from your library, so taking back a heart
  clears the rating and leaves the song there.
- Playlist covers can't be changed.
- Replay counts by year, so top songs and artists have no shorter periods.
- No podcasts, radio stations or playlist search: Apple's API for apps doesn't
  serve them here yet.
- Lossless playback is unconfirmed: MusicKit doesn't report what it's playing.
- Spotify code from upstream is still in the tree, hidden. Only macOS is supported.

## Credits and license

MIT, see [LICENSE](LICENSE). Built on [Spotifast](https://github.com/crmne/spotifast)
(MIT) by Carmine Paolino. AirPlay comes from
[airplay2-sender-cpp](https://github.com/akustikrausch/airplay2-sender-cpp)
(Apache-2.0), vendored in `third_party/` with its notices. MilkDrop is
[projectM](https://github.com/projectM-visualizer/projectm) (LGPL-2.1), built
into the app; since Applebum's whole source is here, you can rebuild it with a
changed projectM. The private API approach follows
[MusanovaKit](https://github.com/rryam/MusanovaKit). The app carries every
bundled part's licence in `Applebum.app/Contents/Resources/Licenses`.

Applebum is an independent project, not affiliated with or endorsed by Apple,
Spotify, Microsoft or Winamp. Apple Music, MusicKit and HomePod are trademarks
of Apple Inc.
