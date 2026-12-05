//! Cover art and lyrics from a local file's own tags.
//!
//! Spotify knows a playlist's local file only by its artist, album, title
//! and length, so it has no cover or lyrics for one. Spotifast plays the
//! file itself from the local files folder, so it reads them from the file:
//! the picture in its ID3 `APIC` frame or FLAC `PICTURE` block, and the
//! words in a `.lrc` file beside it or its ID3 `USLT` frame or Vorbis
//! `LYRICS` comment (#1001). Every read here waits for the disk, so it runs
//! off the UI thread.

use std::fs::File;
use std::path::{Path, PathBuf};

use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{Metadata, MetadataOptions, StandardTagKey, StandardVisualKey};
use symphonia::core::probe::Hint;

/// The scheme of a local file's cover, which [`crate::images::ArtLoader`]
/// reads from the file the rest of the URL names.
pub const ART_SCHEME: &str = "spotifast-local-art:";

/// The cover URL of the local file at `path`.
pub fn art_url(path: &Path) -> String {
    format!("{ART_SCHEME}{}", path.display())
}

/// The file a local cover URL reads from.
pub fn art_path(url: &str) -> Option<PathBuf> {
    url.strip_prefix(ART_SCHEME)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// What a local file's tags hold.
#[derive(Default)]
struct Embedded {
    picture: Option<Vec<u8>>,
    lyrics: Option<String>,
    title: Option<String>,
    artist: Option<String>,
}

/// Reads the tags of the file at `path`, the ones before the audio and the
/// container's own, keeping the front cover over any other picture.
fn embedded(path: &Path) -> Embedded {
    let Ok(file) = File::open(path) else {
        return Embedded::default();
    };
    let source = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|extension| extension.to_str()) {
        hint.with_extension(extension);
    }
    let Ok(mut probed) = symphonia::default::get_probe().format(
        &hint,
        source,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    ) else {
        return Embedded::default();
    };
    let mut found = Embedded::default();
    let mut front = false;
    let mut read = |metadata: Metadata<'_>| {
        let mut metadata = metadata;
        let Some(revision) = metadata.skip_to_latest() else {
            return;
        };
        for visual in revision.visuals() {
            let is_front = visual.usage == Some(StandardVisualKey::FrontCover);
            if found.picture.is_none() || (is_front && !front) {
                found.picture = Some(visual.data.to_vec());
                front = is_front;
            }
        }
        if found.lyrics.is_none() {
            found.lyrics = revision
                .tags()
                .iter()
                .find(|tag| tag.std_key == Some(StandardTagKey::Lyrics))
                .map(|tag| tag.value.to_string())
                .filter(|text| !text.trim().is_empty());
        }
        for tag in revision.tags() {
            match tag.std_key {
                Some(StandardTagKey::TrackTitle) if found.title.is_none() => {
                    found.title = Some(tag.value.to_string());
                }
                Some(StandardTagKey::Artist) if found.artist.is_none() => {
                    found.artist = Some(tag.value.to_string());
                }
                _ => {}
            }
        }
    };
    if let Some(metadata) = probed.metadata.get() {
        read(metadata);
    }
    read(probed.format.metadata());
    found
}

/// The picture embedded in the local file at `path`, as the image file's
/// own bytes.
pub fn picture(path: &Path) -> Option<Vec<u8>> {
    embedded(path).picture
}

/// The words for the local file at `path`: a `.lrc` file of the same name
/// beside it first, then the lyrics in its tags.
pub fn lyrics(path: &Path) -> Option<crate::lyrics::Lyrics> {
    let tagged = embedded(path).lyrics;
    words(path, tagged)
}

/// A song Music.app keeps as an upload's own file, with the lyrics its tags
/// or a `.lrc` beside it hold.
struct MediaSong {
    title: String,
    artist: String,
    lyrics: crate::lyrics::Lyrics,
}

/// The Music app's media folders, read once per run, so a song's own words
/// can be found by the title and artist the interface shows.
struct MediaIndex {
    songs: Vec<MediaSong>,
}

impl MediaIndex {
    fn scan() -> Self {
        let mut songs = Vec::new();
        for folder in media_folders() {
            collect_media(&folder, &mut songs);
        }
        Self { songs }
    }

    fn find(&self, query: &crate::lyrics::Query) -> Option<crate::lyrics::Lyrics> {
        let title = key(&query.title);
        if title.is_empty() {
            return None;
        }
        let artist = key(&query.artist);
        self.songs
            .iter()
            .find(|song| song.title == title && (artist.is_empty() || song.artist == artist))
            .or_else(|| {
                // One title on its own is enough when nothing else shares it.
                let mut same = self.songs.iter().filter(|song| song.title == title);
                let first = same.next()?;
                same.next().is_none().then_some(first)
            })
            .map(|song| song.lyrics.clone())
    }
}

/// The user's own lyrics for a song, from the files Music.app keeps its
/// uploads in. `None` when the song is not among them.
pub fn media_lyrics(query: &crate::lyrics::Query) -> Option<crate::lyrics::Lyrics> {
    static INDEX: std::sync::OnceLock<MediaIndex> = std::sync::OnceLock::new();
    let found = INDEX.get_or_init(MediaIndex::scan).find(query);
    if found.is_some() {
        log::debug!(
            "local: own lyrics for {:?} from the Music media folder",
            query.title
        );
    }
    found
}

/// Where Music.app stores uploads: the newest layout, then the older one.
fn media_folders() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let music = PathBuf::from(home).join("Music/Music");
    ["Media.localized", "Media"]
        .into_iter()
        .map(|name| music.join(name))
        .filter(|folder| folder.is_dir())
        .collect()
}

fn collect_media(dir: &Path, songs: &mut Vec<MediaSong>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_media(&path, songs);
            continue;
        }
        if !is_audio(&path) {
            continue;
        }
        let found = scan_tags(&path);
        let Some(title) = found.title else { continue };
        let Some(lyrics) = words(&path, found.lyrics) else {
            continue;
        };
        songs.push(MediaSong {
            title: key(&title),
            artist: key(found.artist.as_deref().unwrap_or_default()),
            lyrics,
        });
    }
}

/// Tags for the media scan. MP3s are read from their ID3v2 block: demuxing
/// a whole library to find words takes seconds, and some files make
/// symphonia scan to their end.
fn scan_tags(path: &Path) -> Embedded {
    let mp3 = path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mp3"));
    if mp3 && let Some(tags) = id3v2(path) {
        return tags;
    }
    embedded(path)
}

/// The title, artist and lyrics in the ID3v2 tag at the start of an MP3,
/// without reading its audio.
fn id3v2(path: &Path) -> Option<Embedded> {
    use std::io::Read;
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; 10];
    file.read_exact(&mut header).ok()?;
    if &header[..3] != b"ID3" || header[3] < 3 {
        return None;
    }
    let major = header[3];
    let flags = header[5];
    // Unsynchronised tags need the bytes put back together first; the slow
    // path already does that.
    if flags & 0x80 != 0 {
        return None;
    }
    let size = synchsafe(&header[6..10]);
    if size == 0 || size > 32 * 1024 * 1024 {
        return None;
    }
    let mut tag = vec![0u8; size];
    file.read_exact(&mut tag).ok()?;
    let mut at = 0;
    if flags & 0x40 != 0 {
        let skip = if major == 4 {
            synchsafe(&tag[..4])
        } else {
            u32::from_be_bytes([tag[0], tag[1], tag[2], tag[3]]) as usize
        };
        at = (4 + skip).min(tag.len());
    }
    let mut found = Embedded::default();
    while at + 10 <= tag.len() {
        let id = &tag[at..at + 4];
        if id.iter().all(|byte| *byte == 0) {
            break;
        }
        let frame_size = if major == 4 {
            synchsafe(&tag[at + 4..at + 8])
        } else {
            u32::from_be_bytes([tag[at + 4], tag[at + 5], tag[at + 6], tag[at + 7]]) as usize
        };
        let start = at + 10;
        let end = start.saturating_add(frame_size).min(tag.len());
        let body = &tag[start..end];
        match id {
            b"TIT2" => found.title = id3_text(body),
            b"TPE1" => found.artist = id3_text(body),
            b"USLT" => found.lyrics = id3_lyrics(body),
            _ => {}
        }
        if end <= at {
            break;
        }
        at = end;
    }
    Some(found)
}

fn synchsafe(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .fold(0, |size, byte| (size << 7) | usize::from(byte & 0x7f))
}

/// A text frame's words, from the byte after its encoding marker.
fn id3_text(body: &[u8]) -> Option<String> {
    let encoding = *body.first()?;
    let text = decode_text(encoding, &body[1..])?;
    (!text.trim().is_empty()).then_some(text)
}

/// An `USLT` frame's words: encoding, language, a terminated description,
/// then the lyrics.
fn id3_lyrics(body: &[u8]) -> Option<String> {
    let encoding = *body.first()?;
    let rest = body.get(4..)?;
    let text = match encoding {
        0 | 3 => {
            let at = rest.iter().position(|byte| *byte == 0)?;
            decode_text(encoding, &rest[at + 1..])?
        }
        // UTF-16's terminator is a pair of zero bytes on an even offset.
        _ => {
            let at = rest
                .chunks_exact(2)
                .position(|pair| pair == [0, 0])?
                .checked_mul(2)?;
            decode_text(encoding, &rest[at + 2..])?
        }
    };
    (!text.trim().is_empty()).then_some(text)
}

fn decode_text(encoding: u8, bytes: &[u8]) -> Option<String> {
    let text = match encoding {
        0 => bytes
            .iter()
            .take_while(|byte| **byte != 0)
            .map(|byte| char::from(*byte))
            .collect(),
        1 | 2 => {
            let (bytes, little) = if encoding == 2 {
                (bytes, false)
            } else if bytes.starts_with(&[0xff, 0xfe]) {
                (&bytes[2..], true)
            } else if bytes.starts_with(&[0xfe, 0xff]) {
                (&bytes[2..], false)
            } else {
                (bytes, false)
            };
            let units: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|pair| {
                    if little {
                        u16::from_le_bytes([pair[0], pair[1]])
                    } else {
                        u16::from_be_bytes([pair[0], pair[1]])
                    }
                })
                .take_while(|unit| *unit != 0)
                .collect();
            String::from_utf16_lossy(&units)
        }
        3 => String::from_utf8_lossy(bytes.split(|byte| *byte == 0).next().unwrap_or_default())
            .into_owned(),
        _ => return None,
    };
    Some(text.trim_end_matches('\0').to_string())
}

fn is_audio(path: &Path) -> bool {
    // Only the formats the tag reader can open can carry lyrics; probing an
    // m4a it cannot parse costs more than the whole scan.
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| matches!(extension.to_ascii_lowercase().as_str(), "mp3" | "flac"))
}

/// A title or artist as tags and Apple spell it, ignoring case, accents and
/// punctuation.
fn key(text: &str) -> String {
    crate::lyrics::normalize(text)
}

fn words(path: &Path, tagged: Option<String>) -> Option<crate::lyrics::Lyrics> {
    let sidecar = path.with_extension("lrc");
    if let Ok(bytes) = std::fs::read(&sidecar) {
        // A `.lrc` file saved on Windows often starts with a byte order
        // mark, and U+FEFF is not whitespace, so `trim_start` leaves it on
        // the first line: that line's stamp stops being a stamp and the
        // line is lost.
        let text = String::from_utf8_lossy(&bytes);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if let Some(found) = crate::lyrics::from_text(text) {
            return Some(found);
        }
    }
    tagged.and_then(|text| crate::lyrics::from_text(&restore_lrc_lines(&text)))
}

/// The tag reader drops the line breaks from ISO-8859-1 tags, so LRC lyrics
/// saved that way arrive as one line of stamps: break it before each.
fn restore_lrc_lines(text: &str) -> std::borrow::Cow<'_, str> {
    let stamped = |at: usize| {
        let rest = &text[at..];
        rest.starts_with('[') && rest[1..].chars().next().is_some_and(|c| c.is_ascii_digit())
    };
    if text.contains('\n') || !stamped(0) {
        return text.into();
    }
    let mut lines = String::with_capacity(text.len() + 32);
    for (at, c) in text.char_indices() {
        // A stamp right after another one is the same line's next time.
        if at > 0 && stamped(at) && !text[..at].ends_with(']') {
            lines.push('\n');
        }
        lines.push(c);
    }
    lines.into()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An MP3 of one silent frame after an ID3v2.3 tag holding `frames`.
    pub(crate) fn mp3_with(frames: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = frames.concat();
        let size = body.len() as u32;
        let mut file = b"ID3\x03\x00\x00".to_vec();
        // Synchsafe size: seven bits a byte.
        file.extend([
            ((size >> 21) & 0x7f) as u8,
            ((size >> 14) & 0x7f) as u8,
            ((size >> 7) & 0x7f) as u8,
            (size & 0x7f) as u8,
        ]);
        file.extend(body);
        // MPEG-1 Layer III, 128 kbit/s, 44.1 kHz: 417 bytes a frame.
        for _ in 0..4 {
            let mut frame = vec![0xff, 0xfb, 0x90, 0x64];
            frame.resize(417, 0);
            file.extend(frame);
        }
        file
    }

    fn id3_frame(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut frame = id.to_vec();
        frame.extend((body.len() as u32).to_be_bytes());
        frame.extend([0, 0]);
        frame.extend(body);
        frame
    }

    pub(crate) fn apic(kind: u8, image: &[u8]) -> Vec<u8> {
        let mut body = vec![0];
        body.extend(b"image/png\0");
        body.push(kind);
        body.extend(b"\0");
        body.extend(image);
        id3_frame(b"APIC", &body)
    }

    /// A `USLT` frame in ISO-8859-1 (0) or UTF-8 (3).
    fn uslt(encoding: u8, text: &str) -> Vec<u8> {
        let mut body = vec![encoding];
        body.extend(b"eng\0");
        body.extend(text.as_bytes());
        id3_frame(b"USLT", &body)
    }

    fn text_frame(id: &[u8; 4], text: &str) -> Vec<u8> {
        let mut body = vec![3];
        body.extend(text.as_bytes());
        id3_frame(id, &body)
    }

    /// The same MP3 with a version 2.4 tag, whose sizes are synchsafe.
    fn mp3_v4_with(frames: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        for frame in frames {
            body.extend(&frame[..4]);
            let size = frame.len() as u32 - 10;
            body.extend([
                ((size >> 21) & 0x7f) as u8,
                ((size >> 14) & 0x7f) as u8,
                ((size >> 7) & 0x7f) as u8,
                (size & 0x7f) as u8,
            ]);
            body.extend(&frame[8..]);
        }
        let size = body.len() as u32;
        let mut file = b"ID3\x04\x00\x00".to_vec();
        file.extend([
            ((size >> 21) & 0x7f) as u8,
            ((size >> 14) & 0x7f) as u8,
            ((size >> 7) & 0x7f) as u8,
            (size & 0x7f) as u8,
        ]);
        file.extend(body);
        for _ in 0..4 {
            let mut frame = vec![0xff, 0xfb, 0x90, 0x64];
            frame.resize(417, 0);
            file.extend(frame);
        }
        file
    }

    fn folder(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("spotifast-local-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The front cover wins over another picture, wherever it sits in the
    /// tag, and the URL names the file it came from.
    #[test]
    fn a_local_file_shows_its_front_cover() {
        let dir = folder("cover");
        let song = dir.join("Song #1.mp3");
        std::fs::write(
            &song,
            mp3_with(&[apic(4, b"back cover"), apic(3, b"front cover")]),
        )
        .unwrap();
        assert_eq!(picture(&song).as_deref(), Some(&b"front cover"[..]));
        assert_eq!(art_path(&art_url(&song)), Some(song.clone()));
        assert_eq!(art_path("https://i.scdn.co/image/abc"), None);
        let bare = dir.join("bare.mp3");
        std::fs::write(&bare, mp3_with(&[])).unwrap();
        assert_eq!(picture(&bare), None);
        assert_eq!(picture(&dir.join("gone.mp3")), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A `.lrc` file beside the song comes first, then the lyrics in its
    /// tags, timed when they carry LRC stamps.
    #[test]
    fn a_local_file_reads_its_own_lyrics() {
        let dir = folder("lyrics");
        let song = dir.join("song.mp3");
        std::fs::write(&song, mp3_with(&[uslt(3, "[00:01.00]Tagged line")])).unwrap();
        let tagged = lyrics(&song).unwrap();
        assert!(tagged.synced);
        assert_eq!(tagged.lines[0].text, "Tagged line");
        assert_eq!(tagged.lines[0].at_ms, Some(1_000));

        std::fs::write(dir.join("song.lrc"), "[00:02.50]Sidecar line\n").unwrap();
        let sidecar = lyrics(&song).unwrap();
        assert_eq!(sidecar.lines[0].text, "Sidecar line");
        assert_eq!(sidecar.lines[0].at_ms, Some(2_500));

        let plain = dir.join("plain.mp3");
        std::fs::write(&plain, mp3_with(&[uslt(3, "First\nSecond")])).unwrap();
        let words = lyrics(&plain).unwrap();
        assert!(!words.synced);
        assert_eq!(words.lines.len(), 2);

        // ISO-8859-1 tags lose their line breaks on the way in.
        let latin = dir.join("latin.mp3");
        std::fs::write(
            &latin,
            mp3_with(&[uslt(0, "[00:01.00]One\n[00:02.00][00:04.00]Two")]),
        )
        .unwrap();
        let timed = lyrics(&latin).unwrap();
        assert!(timed.synced);
        let lines: Vec<_> = timed
            .lines
            .iter()
            .map(|line| (line.at_ms, line.text.as_str()))
            .collect();
        assert_eq!(
            lines,
            [
                (Some(1_000), "One"),
                (Some(2_000), "Two"),
                (Some(4_000), "Two")
            ]
        );

        let bare = dir.join("bare.mp3");
        std::fs::write(&bare, mp3_with(&[])).unwrap();
        assert!(lyrics(&bare).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An upload's file is found by the title and artist the library shows,
    /// even when case, accents or punctuation differ.
    #[test]
    fn an_upload_is_found_by_its_own_tags() {
        let dir = folder("media");
        let song = dir.join("upload.mp3");
        std::fs::write(
            &song,
            mp3_with(&[
                text_frame(b"TIT2", "Café Song"),
                text_frame(b"TPE1", "Some Artist"),
                uslt(3, "[00:01.00]Mine"),
            ]),
        )
        .unwrap();
        let mut songs = Vec::new();
        collect_media(&dir, &mut songs);
        assert_eq!(songs.len(), 1, "the tagged song is indexed");
        let index = MediaIndex { songs };
        let query = crate::lyrics::Query {
            artist: "SOME artist!".into(),
            title: "cafe song".into(),
            album: String::new(),
            duration_ms: 0,
        };
        let found = index.find(&query).unwrap();
        assert_eq!(found.lines[0].text, "Mine");
        let stranger = crate::lyrics::Query {
            title: "Another Song".into(),
            ..query
        };
        assert!(index.find(&stranger).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Version 2.4 tags, as Music.app writes them, are read too.
    #[test]
    fn a_version_four_tag_is_read_without_the_audio() {
        let dir = folder("id3v4");
        let song = dir.join("song.mp3");
        std::fs::write(
            &song,
            mp3_v4_with(&[
                text_frame(b"TIT2", "A Song"),
                text_frame(b"TPE1", "An Artist"),
                uslt(3, "[00:01.00]Words"),
            ]),
        )
        .unwrap();
        let mut songs = Vec::new();
        collect_media(&dir, &mut songs);
        assert_eq!(songs.len(), 1);
        let index = MediaIndex { songs };
        let found = index
            .find(&crate::lyrics::Query {
                artist: "an artist".into(),
                title: "a song".into(),
                album: String::new(),
                duration_ms: 0,
            })
            .unwrap();
        assert_eq!(found.lines[0].text, "Words");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A `.lrc` file saved with a byte order mark keeps its first line,
    /// whose stamp the mark used to hide.    #[test]
    fn a_lyrics_file_saved_with_a_byte_order_mark_keeps_its_first_line() {
        let dir = folder("bom");
        let song = dir.join("song.mp3");
        std::fs::write(&song, mp3_with(&[])).unwrap();
        std::fs::write(
            dir.join("song.lrc"),
            b"\xef\xbb\xbf[00:01.00]First line\n[00:02.00]Second line\n",
        )
        .unwrap();
        let found = lyrics(&song).unwrap();
        assert!(found.synced);
        assert_eq!(found.lines.len(), 2);
        assert_eq!(found.lines[0].text, "First line");
        assert_eq!(found.lines[0].at_ms, Some(1_000));
        let _ = std::fs::remove_dir_all(dir);
    }
}
