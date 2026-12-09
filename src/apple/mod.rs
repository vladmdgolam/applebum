//! Apple Music in place of Spotify: the catalog behind `ApiRequest`, and
//! MusicKit's player behind `PlayerCommand`.
//!
//! The interface keeps speaking the app's existing models. Songs, albums and
//! artists keep `spotify:<kind>:<id>` URIs internally, with Apple's ID in the
//! last part, because the views and the queue route on those prefixes. They
//! never reach Spotify: a request this module doesn't answer falls through to
//! the Spotify path, which has no session and reports `NotSignedIn`.

use std::ffi::{CString, c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::api::ApiError;
use crate::api::models::{
    Album, Artist, ArtistRef, CursorPage, Cursors, Device, Image, Owner, Page, PlayHistory, PlayableItem,
    Playlist, PlaylistItem, Queue, SavedAlbum, SavedTrack, SearchResults, Track, TrackCount, User,
};
use crate::backend::{ApiRequest, ApiResponse, ApiResult, AuthStatus, Event, LocalPlayback, Waker};
use crate::player::{LoadSpec, LocalState, LocalTrack, Playback, PlayerCommand, RepeatMode};

pub const DEVICE_ID: &str = "apple-music";


type Reply = extern "C" fn(*mut c_void, i32, *const u8, usize);

unsafe extern "C" {
    fn am_authorize(context: *mut c_void, reply: Reply);
    fn am_request(path: *const c_char, context: *mut c_void, reply: Reply);
    fn am_privileged_available() -> i32;
    fn am_privileged_request(path: *const c_char, context: *mut c_void, reply: Reply);
    fn am_load(json: *const c_char, context: *mut c_void, reply: Reply);
    fn am_control(operation: i32, value: f64);
    fn am_stop();
    fn am_skip(count: i32);
    fn am_state(context: *mut c_void, reply: Reply);
    fn am_privileged_send(
        method: *const c_char,
        path: *const c_char,
        body: *const c_char,
        context: *mut c_void,
        reply: Reply,
    );
    fn am_send(
        method: *const c_char,
        path: *const c_char,
        body: *const c_char,
        context: *mut c_void,
        reply: Reply,
    );
    fn am_speakers_start();
    fn am_speakers(context: *mut c_void, reply: Reply);
    fn am_speaker_resolve(name: *const c_char, context: *mut c_void, reply: Reply);
    fn am_airplay_start(
        host: *const c_char,
        port: u16,
        name: *const c_char,
        context: *mut c_void,
        event: extern "C" fn(*mut c_void, i32, *const c_char),
    ) -> *mut c_void;
    fn am_airplay_push(session: *mut c_void, samples: *const f32, count: usize);
    fn am_airplay_volume(session: *mut c_void, percent: f64);
    fn am_airplay_stop(session: *mut c_void);
    fn am_requeue(json: *const c_char, context: *mut c_void, reply: Reply);
    fn am_remember(json: *const c_char, context: *mut c_void, reply: Reply);
    fn am_enqueue(id: *const c_char, context: *mut c_void, reply: Reply);
    fn am_queue(context: *mut c_void, reply: Reply);
    fn am_queue_clear();
}

extern "C" fn on_reply(context: *mut c_void, status: i32, data: *const u8, length: usize) {
    // SAFETY: `call` boxed this sender for exactly one reply.
    let sender = unsafe { Box::from_raw(context.cast::<oneshot::Sender<(i32, Vec<u8>)>>()) };
    let bytes = if data.is_null() || length == 0 {
        Vec::new()
    } else {
        // SAFETY: Swift keeps the buffer alive for the duration of this call.
        unsafe { std::slice::from_raw_parts(data, length) }.to_vec()
    };
    let _ = sender.send((status, bytes));
}

async fn call(start: impl FnOnce(*mut c_void, Reply)) -> (i32, Vec<u8>) {
    let (sender, receiver) = oneshot::channel();
    start(Box::into_raw(Box::new(sender)).cast(), on_reply);
    receiver
        .await
        .unwrap_or((-1, b"the bridge dropped the reply".to_vec()))
}

fn c_string(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

/// A GET against the Apple Music API, `{storefront}` standing for the user's.
async fn get(path: &str) -> ApiResult<Value> {
    let path = c_string(path);
    let (status, body) = call(|context, reply| unsafe { am_request(path.as_ptr(), context, reply) }).await;
    if (200..300).contains(&status) {
        serde_json::from_slice(&body).map_err(|error| ApiError::Decode(error.to_string()))
    } else {
        Err(ApiError::Status {
            status: status.max(0) as u16,
            message: format!(
                "Apple Music returned {status}: {}",
                String::from_utf8_lossy(&body)
            ),
        })
    }
}

/// Whether the owner configured a privileged developer token, which Apple's
/// private endpoints (lyrics, library pins) need.
///
/// Only builds with the `private-api` feature (the hackers release) use it;
/// the regular release keeps to Apple's public MusicKit API.
fn privileged_available() -> bool {
    cfg!(feature = "private-api") && unsafe { am_privileged_available() == 1 }
}

/// What a change Apple's public API won't make says in the regular release.
fn needs_private_api() -> ApiError {
    ApiError::Status {
        status: 403,
        message: if cfg!(feature = "private-api") {
            "Apple only allows this through its private API, which needs a privileged token. See the README.".into()
        } else {
            "Apple's public API doesn't allow this. Applebum's hackers build can do it.".into()
        },
    }
}

/// A GET against Apple's private amp-api, with the privileged developer token
/// and the signed-in user token attached. `{storefront}` is the user's country.
async fn privileged_get(path: &str) -> ApiResult<Value> {
    let path = c_string(path);
    let (status, body) =
        call(|context, reply| unsafe { am_privileged_request(path.as_ptr(), context, reply) })
            .await;
    if (200..300).contains(&status) {
        serde_json::from_slice(&body).map_err(|error| ApiError::Decode(error.to_string()))
    } else {
        Err(ApiError::Status {
            status: status.max(0) as u16,
            message: format!(
                "Apple Music returned {status}: {}",
                String::from_utf8_lossy(&body)
            ),
        })
    }
}

/// Apple's private lyrics for a catalog song, in TTML, as lines the panel can
/// follow. `None` when there is no privileged token or Apple has no lyrics.
pub async fn privileged_lyrics(uri: &str) -> Option<crate::lyrics::Lyrics> {
    let id = uri.strip_prefix("spotify:track:")?;
    if !id.chars().all(|c| c.is_ascii_digit()) || !privileged_available() {
        return None;
    }
    let found = match privileged_get(&format!(
        "/v1/catalog/{{storefront}}/songs/{id}/syllable-lyrics"
    ))
    .await
    {
        Ok(found) => found,
        // Plenty of songs carry no lyrics; that is not worth a warning.
        Err(ApiError::Status { status: 404, .. }) => {
            log::debug!("apple: no lyrics for {id} (HTTP 404)");
            return None;
        }
        Err(error) => {
            log::warn!("apple: privileged lyrics unavailable: {error}");
            return None;
        }
    };
    let ttml = found["data"].get(0)?["attributes"]["ttml"].as_str()?;
    let lyrics = crate::lyrics::from_ttml(ttml);
    if let Some(lyrics) = &lyrics {
        log::debug!("apple: {} lyric lines from Apple Music", lyrics.lines.len());
    }
    lyrics
}

/// The items pinned in the user's library, in Apple's pin order.
async fn pinned_items() -> ApiResult<Vec<crate::model::PinnedItem>> {
    if !privileged_available() {
        log::debug!("apple: no privileged developer token, so nothing is pinned to show");
        return Ok(Vec::new());
    }
    let found = privileged_get(
        "/v1/me/library/pins?limit=50&art%5Burl%5D=f&format%5Bresources%5D=map&meta=libraryPin&l=en-GB&include%5Blibrary-songs%5D=albums,artists&include%5Blibrary-artists%5D=catalog",
    )
    .await
    .inspect_err(|error| log::warn!("apple: library pins unavailable: {error}"))?;
    let items = pinned_from(&found);
    log::info!("apple: {} pinned items", items.len());
    Ok(items)
}

fn pinned_from(found: &Value) -> Vec<crate::model::PinnedItem> {
    use crate::model::PinnedItem;
    let resources = &found["resources"];
    let mut items = Vec::new();
    for reference in found["data"].as_array().into_iter().flatten() {
        let id = text(reference, "id");
        let map = match reference["type"].as_str() {
            Some("library-songs") => "library-songs",
            Some("library-albums") => "library-albums",
            Some("library-playlists") => "library-playlists",
            Some("library-artists") => "library-artists",
            _ => continue,
        };
        let Some(resource) = resources.get(map).and_then(|list| list.get(id.as_str())) else {
            continue;
        };
        items.push(match map {
            "library-songs" => PinnedItem::Track(track(resource)),
            "library-albums" => PinnedItem::Album(album(resource)),
            "library-playlists" => PinnedItem::Playlist(playlist(resource)),
            _ => PinnedItem::Artist(artist(resource)),
        });
    }
    items
}

/// A change that answers with what it made, such as a new playlist.
async fn send_for(method: &str, path: &str, body: &str) -> ApiResult<Value> {
    let (method, path, body) = (c_string(method), c_string(path), c_string(body));
    let (status, reply) = call(|context, reply| unsafe {
        am_send(method.as_ptr(), path.as_ptr(), body.as_ptr(), context, reply)
    })
    .await;
    if (200..300).contains(&status) {
        Ok(serde_json::from_slice(&reply).unwrap_or(Value::Null))
    } else {
        Err(ApiError::Status {
            status: status.max(0) as u16,
            message: format!(
                "Apple Music returned {status}: {}",
                String::from_utf8_lossy(&reply)
            ),
        })
    }
}

async fn create_playlist(name: &str, description: &str) -> ApiResult<Playlist> {
    let mut attributes = json!({ "name": name });
    if !description.is_empty() {
        attributes["description"] = json!(description);
    }
    let found = send_for(
        "POST",
        "/v1/me/library/playlists",
        &json!({ "attributes": attributes }).to_string(),
    )
    .await?;
    log::info!("apple: made the playlist {name}");
    found["data"]
        .get(0)
        .map(playlist)
        .ok_or_else(|| ApiError::Decode("Apple didn't say which playlist it made".into()))
}

/// Renames a playlist or changes its description, as the Music app's editor
/// does, through the private API.
async fn update_playlist(id: &str, name: Option<&str>, description: Option<&str>) -> ApiResult<()> {
    let mut attributes = json!({});
    if let Some(name) = name {
        attributes["name"] = json!(name);
    }
    if let Some(description) = description {
        attributes["description"] = json!(description);
    }
    privileged_send(
        "PATCH",
        &format!("/v1/me/library/playlists/{id}"),
        &json!({ "attributes": attributes }).to_string(),
    )
    .await
}

/// Deletes one of the user's playlists, or adds someone else's to the library.
async fn keep_playlist(id: &str, follow: bool) -> ApiResult<()> {
    if follow {
        send("POST", &format!("/v1/me/library?ids%5Bplaylists%5D={id}"), "").await
    } else {
        privileged_send("DELETE", &format!("/v1/me/library/playlists/{id}"), "").await?;
        log::info!("apple: deleted the playlist {id}");
        Ok(())
    }
}

/// A change to the user's account: POST, PUT or DELETE.
async fn send(method: &str, path: &str, body: &str) -> ApiResult<()> {
    let (method, path, body) = (c_string(method), c_string(path), c_string(body));
    let (status, reply) = call(|context, reply| unsafe {
        am_send(method.as_ptr(), path.as_ptr(), body.as_ptr(), context, reply)
    })
    .await;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(ApiError::Status {
            status: status.max(0) as u16,
            message: format!(
                "Apple Music returned {status}: {}",
                String::from_utf8_lossy(&reply)
            ),
        })
    }
}

/// A change only Apple's private API makes, such as reordering a playlist.
/// Without a privileged token the public API is asked, and says no.
async fn privileged_send(method: &str, path: &str, body: &str) -> ApiResult<()> {
    if !privileged_available() {
        return Err(needs_private_api());
    }
    let (method, path, body) = (c_string(method), c_string(path), c_string(body));
    let (status, reply) = call(|context, reply| unsafe {
        am_privileged_send(method.as_ptr(), path.as_ptr(), body.as_ptr(), context, reply)
    })
    .await;
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(ApiError::Status {
            status: status.max(0) as u16,
            message: format!(
                "Apple Music returned {status}: {}",
                String::from_utf8_lossy(&reply)
            ),
        })
    }
}

/// A rateable song or album as (Apple's resource type, ID). Catalog IDs are
/// digits; a library song (`i.`, uploads included) or album (`l.`) is rated
/// as itself, which Apple Music shows the same way.
fn rateable(uri: &str) -> Option<(&'static str, &str)> {
    let (catalog, library, id) = if let Some(id) = uri.strip_prefix("spotify:track:") {
        ("songs", "library-songs", id)
    } else {
        ("albums", "library-albums", uri.strip_prefix("spotify:album:")?)
    };
    if !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) {
        Some((catalog, id))
    } else if id.starts_with(if catalog == "songs" { "i." } else { "l." }) {
        Some((library, id))
    } else {
        None
    }
}

/// The heart is a love rating, which can be taken back, and a loved song joins
/// the library. Apple has no call to remove it from the library again.
async fn set_loved(uris: &[String], loved: bool) -> ApiResult<()> {
    for uri in uris {
        let Some((kind, id)) = rateable(uri) else {
            return Err(ApiError::Status {
                status: 400,
                message: "This item can't be favorited yet".to_owned(),
            });
        };
        let path = format!("/v1/me/ratings/{kind}/{id}");
        if loved {
            let rating = json!({"type": "rating", "attributes": {"value": 1}}).to_string();
            send("PUT", &path, &rating).await?;
            // What's in the library is there already.
            if !kind.starts_with("library-") {
                send("POST", &format!("/v1/me/library?ids[{kind}]={id}"), "").await?;
            }
        } else {
            send("DELETE", &path, "").await?;
        }
    }
    Ok(())
}

async fn are_loved(uris: &[String]) -> ApiResult<Vec<bool>> {
    let mut loved = std::collections::HashSet::new();
    for kind in ["songs", "albums", "library-songs", "library-albums"] {
        let ids: Vec<&str> = uris
            .iter()
            .filter_map(|uri| rateable(uri))
            .filter(|(found, _)| *found == kind)
            .map(|(_, id)| id)
            .collect();
        for chunk in ids.chunks(100) {
            let found = or_empty(get(&format!("/v1/me/ratings/{kind}?ids={}", chunk.join(","))).await)?;
            for rating in found["data"].as_array().into_iter().flatten() {
                if rating["attributes"]["value"].as_i64() == Some(1) {
                    loved.insert(text(rating, "id"));
                }
            }
        }
    }
    Ok(uris
        .iter()
        .map(|uri| rateable(uri).is_some_and(|(_, id)| loved.contains(id)))
        .collect())
}

fn track_from_player(song: &Value) -> Track {
    let id = text(song, "id");
    let art = loadable_cover(&id, text(song, "art")).unwrap_or_default();
    let artist = text(song, "artist");
    Track {
        uri: format!("spotify:track:{id}"),
        id: Some(id),
        name: text(song, "title"),
        duration_ms: song["durationMs"].as_u64().unwrap_or_default() as u32,
        artists: vec![ArtistRef {
            name: artist,
            ..Default::default()
        }],
        album: Some(Album {
            name: text(song, "album"),
            images: if art.is_empty() {
                Vec::new()
            } else {
                vec![Image {
                    url: art,
                    width: Some(640),
                    height: Some(640),
                }]
            },
            ..Default::default()
        }),
        is_playable: Some(true),
        ..Default::default()
    }
}

/// A song earlier in the queue than the one on.
#[derive(Clone)]
pub struct PlayedSong {
    pub title: String,
    pub artist: String,
    pub uri: String,
    pub duration_s: f64,
}

/// The queue's model has no place for songs already passed, but a skin's list
/// shows the whole queue, with the song on in its place.
static PLAYED: std::sync::Mutex<Vec<PlayedSong>> = std::sync::Mutex::new(Vec::new());

pub fn played_songs() -> Vec<PlayedSong> {
    PLAYED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

/// Moves through the queue by this many songs, back if negative.
pub fn jump(songs: i32) {
    // SAFETY: am_skip only reads its plain argument.
    unsafe { am_skip(songs) };
}

async fn player_queue() -> ApiResult<Queue> {
    let (status, body) = call(|context, reply| unsafe { am_queue(context, reply) }).await;
    if status != 200 {
        return Err(ApiError::Decode(String::from_utf8_lossy(&body).into_owned()));
    }
    let state: Value =
        serde_json::from_slice(&body).map_err(|error| ApiError::Decode(error.to_string()))?;
    let before: Vec<PlayedSong> = state["before"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|song| PlayedSong {
            title: text(song, "title"),
            artist: text(song, "artist"),
            uri: format!("spotify:track:{}", text(song, "id")),
            duration_s: song["durationMs"].as_f64().unwrap_or_default() / 1000.0,
        })
        .collect();
    log::info!("apple: queue has {} songs before the current one", before.len());
    *PLAYED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = before;
    Ok(Queue {
        currently_playing: state
            .get("current")
            .map(|song| PlayableItem::Track(track_from_player(song))),
        queue: state["next"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|song| PlayableItem::Track(track_from_player(song)))
            .collect(),
    })
}

async fn enqueue(uri: &str) -> ApiResult<()> {
    let Some(id) = song_id(uri) else {
        return Err(ApiError::Decode("Only songs can be queued".into()));
    };
    let id = c_string(id);
    let (status, body) = call(|context, reply| unsafe { am_enqueue(id.as_ptr(), context, reply) }).await;
    if status == 200 {
        Ok(())
    } else {
        Err(ApiError::Decode(String::from_utf8_lossy(&body).into_owned()))
    }
}

// ---- AirPlay ----

const SPEAKER_PREFIX: &str = "airplay-";

/// Device IDs are limited to letters, digits, `-` and `_`, so a speaker's name
/// travels in hex: "Living Room" has a space.
fn speaker_id(name: &str) -> String {
    let hex: String = name.bytes().map(|byte| format!("{byte:02x}")).collect();
    format!("{SPEAKER_PREFIX}{hex}")
}

fn speaker_name(id: &str) -> Option<String> {
    let hex = id.strip_prefix(SPEAKER_PREFIX)?;
    let bytes: Option<Vec<u8>> = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
        .collect();
    String::from_utf8(bytes?).ok()
}

struct Speaker {
    id: usize,
    name: String,
    session: *mut c_void,
}
// SAFETY: the session is only used under `SPEAKER`'s lock, and its C++ side is
// built for one thread pushing audio while another runs the sender.
unsafe impl Send for Speaker {}

/// The speaker this app's audio goes to, if any.
static SPEAKER: std::sync::Mutex<Option<Speaker>> = std::sync::Mutex::new(None);
static SPEAKER_STARTED: std::sync::Mutex<Option<(usize, oneshot::Sender<Result<(), String>>)>> =
    std::sync::Mutex::new(None);
static NEXT_SESSION: AtomicUsize = AtomicUsize::new(1);
static ROUTE_TURN: AtomicU64 = AtomicU64::new(0);
static ROUTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// A speaker's level on arrival, in percent, at most.
const SPEAKER_START_VOLUME: u8 = 30;
static EVENTS: std::sync::OnceLock<(std::sync::mpsc::Sender<Event>, Waker)> =
    std::sync::OnceLock::new();

fn speaker_lock() -> std::sync::MutexGuard<'static, Option<Speaker>> {
    SPEAKER.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

extern "C" fn on_speaker_event(context: *mut c_void, kind: i32, message: *const c_char) {
    // The context is the session's number, not a pointer.
    let id = context as usize;
    let message = if message.is_null() {
        String::new()
    } else {
        // SAFETY: the sender passes a C string, valid for this call.
        unsafe { std::ffi::CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    };
    let starting = {
        let mut started = SPEAKER_STARTED
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if started.as_ref().is_some_and(|(waiting, _)| *waiting == id) {
            started.take().map(|(_, sender)| sender)
        } else {
            None
        }
    };
    if let Some(starting) = starting {
        let _ = starting.send(if kind == 1 { Ok(()) } else { Err(message) });
    } else if kind != 1 {
        // The speaker went away mid-song: the music comes back on this Mac. The
        // session is torn down elsewhere, since this runs on its own thread.
        std::thread::spawn(move || {
            if leave_speaker(Some(id))
                && let Some((events, waker)) = EVENTS.get()
            {
                emit(
                    events,
                    waker,
                    Event::Error("Lost the speaker; playing on this Mac".to_owned()),
                );
            }
        });
    }
}

/// Back to this Mac, from this session if one is named, or from any. Says whether
/// it left one. The sound moves first, so it's never silent in between.
fn leave_speaker(only: Option<usize>) -> bool {
    let leaving = {
        let mut speaker = speaker_lock();
        if only.is_some() && speaker.as_ref().map(|speaker| speaker.id) != only {
            return false;
        }
        SPEAKER_ON.store(false, Ordering::Release);
        speaker.take()
    };
    let Some(speaker) = leaving else {
        return false;
    };
    // SAFETY: taking it out of `SPEAKER` makes this the session's last use.
    unsafe { am_airplay_stop(speaker.session) };
    log::info!("apple: stopped streaming to {}", speaker.name);
    true
}

async fn route_to(device_id: &str) -> ApiResult<()> {
    // One change of output at a time; of several waiting, only the newest matters.
    let turn = ROUTE_TURN.fetch_add(1, Ordering::SeqCst) + 1;
    let _one_at_a_time = ROUTING.lock().await;
    if ROUTE_TURN.load(Ordering::SeqCst) != turn {
        return Ok(());
    }
    let failed = |message: String| ApiError::Status { status: 0, message };
    let Some(name) = speaker_name(device_id) else {
        // Stopping joins the sender's thread, which flushes its goodbye.
        let _ = tokio::task::spawn_blocking(|| leave_speaker(None)).await;
        return Ok(());
    };
    let name = name.as_str();
    let began = Instant::now();
    let _ = tokio::task::spawn_blocking(|| leave_speaker(None)).await;
    let wanted = c_string(name);
    let (status, body) =
        call(|context, reply| unsafe { am_speaker_resolve(wanted.as_ptr(), context, reply) }).await;
    if status != 200 {
        return Err(failed(String::from_utf8_lossy(&body).into_owned()));
    }
    let address: Value =
        serde_json::from_slice(&body).map_err(|error| failed(error.to_string()))?;
    let host = c_string(address["host"].as_str().unwrap_or_default());
    let port = address["port"].as_u64().unwrap_or(7000) as u16;
    log::info!("apple: connecting to {name} at {host:?}:{port}");
    let id = NEXT_SESSION.fetch_add(1, Ordering::SeqCst);
    let (started, starting) = oneshot::channel();
    *SPEAKER_STARTED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((id, started));
    // SAFETY: the sender copies its strings before returning. The context only
    // carries the session's number back and is never dereferenced.
    let session = unsafe {
        am_airplay_start(host.as_ptr(), port, wanted.as_ptr(), id as *mut c_void, on_speaker_event)
    };
    *speaker_lock() = Some(Speaker {
        id,
        name: name.to_owned(),
        session,
    });
    let outcome = tokio::time::timeout(Duration::from_secs(15), starting).await;
    let reason = match outcome {
        Ok(Ok(Ok(()))) => {
            let mut speaker = speaker_lock();
            // It can already have closed again.
            if let Some(speaker) = speaker.as_mut().filter(|speaker| speaker.id == id) {
                // A speaker's own level can't be read, so it's set: quiet enough
                // that going to a speaker is never a surprise.
                let level = MAC_VOLUME.load(Ordering::Relaxed).min(SPEAKER_START_VOLUME);
                SPEAKER_VOLUME.store(level, Ordering::Relaxed);
                // SAFETY: the lock keeps the session alive for this call.
                unsafe { am_airplay_volume(speaker.session, f64::from(level)) };
                // Only now: had the speaker failed, the music would have kept playing here.
                SPEAKER_ON.store(true, Ordering::Release);
                log::info!("apple: streaming to {name}, {} ms to connect", began.elapsed().as_millis());
                return Ok(());
            }
            "it closed the session".to_owned()
        }
        Ok(Ok(Err(reason))) => reason,
        _ => "it didn't answer in time".to_owned(),
    };
    SPEAKER_STARTED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    let _ = tokio::task::spawn_blocking(move || leave_speaker(Some(id))).await;
    log::warn!("apple: couldn't stream to {name}: {reason}");
    Err(failed(format!("Couldn't connect to {name}: {reason}")))
}

async fn speakers() -> ApiResult<Vec<Device>> {
    let (_, body) = call(|context, reply| unsafe { am_speakers(context, reply) }).await;
    let found: Value = serde_json::from_slice(&body).unwrap_or_default();
    log::info!("apple: speakers on the network: {}", found["names"]);
    let current = speaker_lock().as_ref().map(|speaker| speaker.name.clone());
    Ok(found["names"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str())
        .map(|name| Device {
            id: Some(speaker_id(name)),
            name: name.to_owned(),
            is_active: current.as_deref() == Some(name),
            supports_volume: Some(true),
            kind: "Speaker".to_owned(),
            ..Default::default()
        })
        .collect())
}

fn encode(term: &str) -> String {
    urlencoding::encode(term).into_owned()
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

/// Each song's cover as Apple's listings give it, by catalog and library ID.
/// MusicKit names a library song's cover with a `musicKit://` address only
/// Apple's own views can load, so the player bar looks here instead.
static COVERS: std::sync::Mutex<Option<std::collections::HashMap<String, String>>> =
    std::sync::Mutex::new(None);

fn remember_cover(resource: &Value) {
    let attributes = &resource["attributes"];
    let Some(template) = attributes["artwork"]["url"].as_str() else {
        return;
    };
    if !template.starts_with("http") {
        return;
    }
    let url = template.replace("{w}", "640").replace("{h}", "640");
    let mut covers = COVERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let covers = covers.get_or_insert_with(Default::default);
    // Far more than anyone plays in a sitting; start over rather than grow.
    if covers.len() > 20_000 {
        covers.clear();
    }
    if let Some(id) = resource["id"].as_str() {
        covers.insert(id.to_owned(), url.clone());
    }
    if let Some(catalog) = attributes["playParams"]["catalogId"].as_str() {
        covers.insert(catalog.to_owned(), url);
    }
}

/// The cover the player bar can load: MusicKit's when it is a web address,
/// else the one Apple's listing gave for the song.
fn loadable_cover(id: &str, from_player: String) -> Option<String> {
    if from_player.starts_with("http") {
        return Some(from_player);
    }
    COVERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .and_then(|covers| covers.get(id).cloned())
}

fn images(attributes: &Value) -> Vec<Image> {
    let Some(template) = attributes["artwork"]["url"].as_str() else {
        return Vec::new();
    };
    [640u32, 300, 64]
        .into_iter()
        .map(|size| Image {
            url: template
                .replace("{w}", &size.to_string())
                .replace("{h}", &size.to_string()),
            width: Some(size),
            height: Some(size),
        })
        .collect()
}

/// `.../album/name/123?i=456` names the album a song belongs to.
fn album_id_in(url: &str) -> Option<String> {
    let path = url.split('?').next()?;
    let (_, rest) = path.split_once("/album/")?;
    rest.rsplit('/')
        .next()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn artist_refs(resource: &Value, name: &str) -> Vec<ArtistRef> {
    let linked = resource["relationships"]["artists"]["data"].as_array();
    match linked.and_then(|artists| artists.first()) {
        // Apple joins every credit into `artistName`; the first link is the lead.
        Some(first) => {
            let id = text(first, "id");
            vec![ArtistRef {
                uri: Some(format!("spotify:artist:{id}")),
                id: Some(id),
                name: name.to_owned(),
                ..Default::default()
            }]
        }
        None => vec![ArtistRef {
            name: name.to_owned(),
            ..Default::default()
        }],
    }
}

fn track(resource: &Value) -> Track {
    remember_cover(resource);
    let attributes = &resource["attributes"];
    // A library song plays as its catalog song when it has one; an upload
    // only exists under its library ID.
    let id = attributes["playParams"]["catalogId"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| text(resource, "id"));
    let artist = text(attributes, "artistName");
    let url = text(attributes, "url");
    let linked_album = resource["relationships"]["albums"]["data"][0]["id"]
        .as_str()
        .map(str::to_owned);
    let album_id = linked_album.or_else(|| album_id_in(&url)).unwrap_or_default();
    Track {
        uri: format!("spotify:track:{id}"),
        id: Some(id),
        name: text(attributes, "name"),
        duration_ms: attributes["durationInMillis"].as_u64().unwrap_or_default() as u32,
        explicit: attributes["contentRating"].as_str() == Some("explicit"),
        artists: artist_refs(resource, &artist),
        album: Some(Album {
            uri: format!("spotify:album:{album_id}"),
            id: album_id,
            name: text(attributes, "albumName"),
            images: images(attributes),
            artists: vec![ArtistRef {
                name: artist,
                ..Default::default()
            }],
            release_date: attributes["releaseDate"].as_str().map(str::to_owned),
            ..Default::default()
        }),
        track_number: attributes["trackNumber"].as_u64().map(|number| number as u32),
        disc_number: attributes["discNumber"].as_u64().map(|number| number as u32),
        is_playable: Some(true),
        ..Default::default()
    }
}

fn album(resource: &Value) -> Album {
    let id = text(resource, "id");
    let attributes = &resource["attributes"];
    let artist = text(attributes, "artistName");
    let tracks = songs_in(&resource["relationships"]["tracks"]["data"]);
    Album {
        uri: format!("spotify:album:{id}"),
        id,
        name: text(attributes, "name"),
        album_type: Some(
            if attributes["isSingle"].as_bool() == Some(true) {
                "single"
            } else if attributes["isCompilation"].as_bool() == Some(true) {
                "compilation"
            } else {
                "album"
            }
            .to_owned(),
        ),
        total_tracks: attributes["trackCount"].as_u64().map(|count| count as u32),
        images: images(attributes),
        artists: artist_refs(resource, &artist),
        release_date: attributes["releaseDate"].as_str().map(str::to_owned),
        label: attributes["recordLabel"].as_str().map(str::to_owned),
        genres: attributes["genreNames"]
            .as_array()
            .map(|names| {
                names
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        tracks: (!tracks.is_empty()).then(|| page(tracks, 0)),
        ..Default::default()
    }
}

fn artist(resource: &Value) -> Artist {
    let id = text(resource, "id");
    let attributes = &resource["attributes"];
    Artist {
        uri: format!("spotify:artist:{id}"),
        id,
        name: text(attributes, "name"),
        images: images(attributes),
        genres: attributes["genreNames"]
            .as_array()
            .map(|names| {
                names
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        ..Default::default()
    }
}

fn songs_in(data: &Value) -> Vec<Track> {
    data.as_array()
        .map(|items| items.iter().map(track).collect())
        .unwrap_or_default()
}

fn page<T>(items: Vec<T>, offset: u32) -> Page<T> {
    Page {
        total: offset + items.len() as u32,
        limit: items.len() as u32,
        offset,
        next: None,
        items,
    }
}

/// A page of a list, with the total Apple reports and whether more follows.
fn listed<T>(found: &Value, offset: u32, map: impl Fn(&Value) -> T) -> Page<T> {
    let items: Vec<T> = found["data"]
        .as_array()
        .map(|items| items.iter().map(&map).collect())
        .unwrap_or_default();
    let count = items.len() as u32;
    Page {
        total: found["meta"]["total"].as_u64().map_or(offset + count, |total| total as u32),
        limit: count,
        offset,
        next: found["next"].as_str().map(str::to_owned),
        items,
    }
}

fn playlist(resource: &Value) -> Playlist {
    let id = text(resource, "id");
    let id_is_catalog = id.starts_with("pl.");
    let attributes = &resource["attributes"];
    Playlist {
        uri: format!("spotify:playlist:{id}"),
        id,
        name: text(attributes, "name"),
        description: attributes["description"]["standard"].as_str().map(str::to_owned),
        images: images(attributes),
        // Changes whenever the playlist does, so the cached rows can be
        // trusted. Apple's version hash follows every edit; the date is
        // there when the hash isn't.
        snapshot_id: attributes["playParams"]["versionHash"]
            .as_str()
            .or_else(|| attributes["lastModifiedDate"].as_str())
            .map(str::to_owned),
        // Apple's mixes and other people's playlists aren't the user's to edit.
        owner: if id_is_catalog {
            Owner {
                id: Some("apple-music".to_owned()),
                display_name: attributes["curatorName"]
                    .as_str()
                    .map(str::to_owned)
                    .or_else(|| Some("Apple Music".to_owned())),
                ..Default::default()
            }
        } else {
            Owner {
                id: Some(DEVICE_ID.to_owned()),
                display_name: Some("You".to_owned()),
                ..Default::default()
            }
        },
        ..Default::default()
    }
}

/// Apple answers for a library playlist it no longer has with a shell: an ID
/// and a 1970 date, but no name and no songs.
fn is_gone(playlist: &Value) -> bool {
    playlist["attributes"]["name"].is_null()
}

/// Where a playlist lives: Apple's own and other people's (`pl.`) in the
/// catalog, the user's (`p.`) in the library.
fn playlist_path(id: &str) -> String {
    if id.starts_with("pl.") {
        format!("/v1/catalog/{{storefront}}/playlists/{id}")
    } else {
        format!("/v1/me/library/playlists/{id}")
    }
}

// MARK: Home shelves

/// Apple's personal recommendations, in the groups Apple Music's Home shows.
async fn recommendation_groups() -> ApiResult<Vec<Value>> {
    let found = or_empty(get("/v1/me/recommendations?limit=20").await)?;
    Ok(found["data"].as_array().cloned().unwrap_or_default())
}

fn group_contents(group: &Value) -> &[Value] {
    group["relationships"]["contents"]["data"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

/// The personal mixes (New Music, Favourites, Chill...), whose IDs Apple
/// starts with `pl.pm-`.
fn made_for_you_in(groups: &[Value]) -> Vec<Playlist> {
    groups
        .iter()
        .flat_map(group_contents)
        .filter(|item| text(item, "id").starts_with("pl.pm-"))
        .map(playlist)
        .collect()
}

/// The album shelf Apple titles New Releases for You, or else the first
/// shelf of nothing but albums.
fn new_releases_in(groups: &[Value]) -> Vec<Album> {
    let albums_only = |group: &&Value| {
        group["attributes"]["resourceTypes"] == json!(["albums"])
            && group["attributes"]["kind"] == "music-recommendations"
    };
    let titled = groups.iter().filter(albums_only).find(|group| {
        group["attributes"]["title"]["stringForDisplay"]
            .as_str()
            .is_some_and(|title| title.to_lowercase().contains("new"))
    });
    titled
        .or_else(|| groups.iter().find(albums_only))
        .map(|group| group_contents(group).iter().map(album).collect())
        .unwrap_or_default()
}

/// Songs Apple picked for the listener: its New Music mix, else Discovery,
/// else the first personal mix.
async fn recommended_songs() -> ApiResult<Vec<Track>> {
    let mixes = made_for_you_in(&recommendation_groups().await?);
    let named = |word: &str| {
        mixes
            .iter()
            .find(|mix| mix.name.to_lowercase().contains(word))
    };
    let Some(mix) = named("new music").or_else(|| named("discovery")).or(mixes.first()) else {
        return Ok(Vec::new());
    };
    let found = or_empty(get(&format!("{}/tracks?limit=30", playlist_path(&mix.id))).await)?;
    Ok(songs_in(&found["data"]))
}

/// This year's Apple Music Replay, which needs the privileged token. Apple
/// keeps it by year only, so every period gets the year.
async fn replay(view: &str) -> ApiResult<Vec<Value>> {
    if !privileged_available() {
        return Ok(Vec::new());
    }
    let found = privileged_get(&format!(
        "/v1/me/music-summaries?filter%5Byear%5D=latest&views={view}&include%5Bsong-period-summaries%5D=song&include%5Bartist-period-summaries%5D=artist"
    ))
    .await?;
    Ok(found["data"][0]["views"][view]["data"]
        .as_array()
        .cloned()
        .unwrap_or_default())
}

async fn top_songs() -> ApiResult<Vec<Track>> {
    Ok(replay("top-songs")
        .await?
        .iter()
        .filter_map(|summary| summary["relationships"]["song"]["data"].get(0))
        .filter(|song| song["attributes"].is_object())
        .map(track)
        .collect())
}

async fn top_artists() -> ApiResult<Vec<Artist>> {
    Ok(replay("top-artists")
        .await?
        .iter()
        .filter_map(|summary| summary["relationships"]["artist"]["data"].get(0))
        .filter(|found| found["attributes"].is_object())
        .map(artist)
        .collect())
}

fn is_missing(error: &ApiError) -> bool {
    matches!(error, ApiError::Status { status: 404, .. })
}

/// Apple answers 404 for an empty list; the interface expects an empty page.
fn or_empty(found: ApiResult<Value>) -> ApiResult<Value> {
    match found {
        Err(error) if is_missing(&error) => Ok(json!({"data": []})),
        other => other,
    }
}

async fn playlist_tracks(id: &str, offset: u32) -> ApiResult<Page<Track>> {
    let found = or_empty(
        get(&format!(
            "{}/tracks?limit=100&offset={offset}",
            playlist_path(id)
        ))
        .await,
    )?;
    Ok(listed(&found, offset, track))
}

/// A library artist has its own `r.` ID, and lives under /me.
fn is_library_id(id: &str) -> bool {
    id.starts_with("r.")
}

fn artist_path(id: &str, rest: &str) -> String {
    if is_library_id(id) {
        format!("/v1/me/library/artists/{id}{rest}")
    } else {
        format!("/v1/catalog/{{storefront}}/artists/{id}{rest}")
    }
}

/// A library album has its own `l.` ID, and lives under /me.
fn album_path(id: &str) -> String {
    if id.starts_with("l.") {
        format!("/v1/me/library/albums/{id}?include=tracks,artists")
    } else {
        format!("/v1/catalog/{{storefront}}/albums/{id}?include=tracks,artists")
    }
}

async fn search(query: &str) -> ApiResult<SearchResults> {
    let found = get(&format!(
        "/v1/catalog/{{storefront}}/search?types=songs,albums,artists&limit=25&include=artists&term={}",
        encode(query)
    ))
    .await?;
    let results = &found["results"];
    let list = |key: &str| results[key]["data"].as_array().cloned().unwrap_or_default();
    Ok(SearchResults {
        tracks: Some(page(list("songs").iter().map(track).collect(), 0)),
        albums: Some(page(list("albums").iter().map(album).collect(), 0)),
        artists: Some(page(list("artists").iter().map(artist).collect(), 0)),
        ..Default::default()
    })
}

async fn album_by_id(id: &str) -> ApiResult<Album> {
    let found = get(&album_path(id)).await?;
    found["data"]
        .get(0)
        .map(album)
        .ok_or_else(|| ApiError::Decode("no such album".into()))
}

async fn album_tracks(id: &str) -> ApiResult<Page<Track>> {
    Ok(album_by_id(id).await?.tracks.unwrap_or_default())
}

async fn artist_top_songs(id: &str) -> ApiResult<Vec<Track>> {
    if is_library_id(id) {
        return Ok(Vec::new());
    }
    let found = get(&format!(
        "/v1/catalog/{{storefront}}/artists/{id}/view/top-songs?limit=20"
    ))
    .await?;
    Ok(songs_in(&found["data"]))
}

/// Who the interface signs in as. MusicKit doesn't name the listener, and
/// "premium" says playback is allowed, which authorization just established.
fn account() -> User {
    User {
        id: DEVICE_ID.to_owned(),
        display_name: Some("Apple Music".to_owned()),
        product: Some("premium".to_owned()),
        ..Default::default()
    }
}

/// The answer to a request Apple Music can serve, or `None` to let it fall through.
pub async fn dispatch(request: &ApiRequest) -> Option<ApiResponse> {
    Some(match request {
        ApiRequest::Me => ApiResponse::Me(Ok(account())),
        ApiRequest::Pinned => ApiResponse::Pinned(pinned_items().await),
        ApiRequest::Devices => ApiResponse::Devices(speakers().await),
        ApiRequest::Transfer { device_id, .. } => ApiResponse::Transferred {
            device_id: device_id.clone(),
            result: route_to(device_id).await,
        },
        // Nothing plays elsewhere: the player here is the only one.
        ApiRequest::PlaybackState { seq } => ApiResponse::PlaybackState {
            seq: *seq,
            result: Ok(None),
        },
        ApiRequest::Queue { seq } => ApiResponse::Queue {
            seq: *seq,
            result: player_queue().await.inspect(|queue| {
                log::info!("apple: queue has {} songs after the current one", queue.queue.len());
            }),
        },
        ApiRequest::Search { query, serial } | ApiRequest::SearchCatalogue { query, serial } => {
            ApiResponse::Search {
                query: query.clone(),
                serial: *serial,
                result: search(query).await,
            }
        }
        ApiRequest::PlaySearch {
            kind,
            query,
            serial,
        } => ApiResponse::PlaySearch {
            query: query.clone(),
            serial: *serial,
            result: search(query).await.map(|found| match kind.as_str() {
                "album" => found.albums.and_then(|page| page.items.into_iter().next()).map(|album| album.uri),
                _ => found.tracks.and_then(|page| page.items.into_iter().next()).map(|track| track.uri),
            }),
        },
        ApiRequest::MyPlaylists { offset, generation } => ApiResponse::MyPlaylists {
            offset: *offset,
            generation: *generation,
            result: or_empty(
                get(&format!("/v1/me/library/playlists?limit=100&offset={offset}")).await,
            )
            .map(|found| {
                let page = listed(&found, *offset, playlist);
                log::info!("apple: {} playlists at {offset}, {} in all", page.items.len(), page.total);
                page
            }),
        },
        ApiRequest::Playlist { id, generation } => ApiResponse::Playlist {
            id: id.clone(),
            generation: *generation,
            result: get(&playlist_path(id)).await.and_then(|found| {
                found["data"]
                    .get(0)
                    .filter(|resource| !is_gone(resource))
                    .map(playlist)
                    .ok_or_else(|| ApiError::Status {
                        status: 404,
                        message: "Apple Music no longer has this playlist.".into(),
                    })
            }),
        },
        ApiRequest::PlaylistItems {
            id,
            offset,
            generation,
        } => ApiResponse::PlaylistItems {
            id: id.clone(),
            offset: *offset,
            generation: *generation,
            result: playlist_tracks(id, *offset).await.map(|tracks| Page {
                total: tracks.total,
                limit: tracks.limit,
                offset: tracks.offset,
                next: tracks.next,
                items: tracks
                    .items
                    .into_iter()
                    .map(|track| PlaylistItem {
                        item: Some(PlayableItem::Track(track)),
                        ..Default::default()
                    })
                    .collect(),
            }),
        },
        ApiRequest::SavedTracks { offset, generation } => ApiResponse::SavedTracks {
            offset: *offset,
            generation: *generation,
            account_id: Some(DEVICE_ID.to_owned()),
            result: or_empty(get(&format!("/v1/me/library/songs?limit=100&offset={offset}")).await)
                .map(|found| {
                    let page = listed(&found, *offset, |resource| SavedTrack {
                        track: track(resource),
                        ..Default::default()
                    });
                    log::info!("apple: {} library songs at {offset}, {} in all", page.items.len(), page.total);
                    page
                }),
        },
        ApiRequest::SavedAlbums { offset } => ApiResponse::SavedAlbums {
            offset: *offset,
            result: or_empty(get(&format!("/v1/me/library/albums?limit=100&offset={offset}")).await)
                .map(|found| {
                    listed(&found, *offset, |resource| SavedAlbum {
                        album: album(resource),
                        ..Default::default()
                    })
                }),
        },
        ApiRequest::FollowedArtists { after } => {
            let offset: u32 = after.as_deref().and_then(|after| after.parse().ok()).unwrap_or(0);
            ApiResponse::FollowedArtists {
                after: after.clone(),
                result: or_empty(
                    get(&format!("/v1/me/library/artists?limit=100&offset={offset}")).await,
                )
                .map(|found| {
                    let page = listed(&found, offset, artist);
                    let next = page.next.is_some().then(|| (offset + page.items.len() as u32).to_string());
                    CursorPage {
                        total: Some(page.total),
                        next: next.clone(),
                        cursors: Some(Cursors { after: next, before: None }),
                        items: page.items,
                    }
                }),
            }
        }
        ApiRequest::RecentlyPlayed {
            who,
            generation,
            limit,
            ..
        } => ApiResponse::RecentlyPlayed {
            who: *who,
            generation: *generation,
            limit: *limit,
            result: or_empty(get("/v1/me/recent/played/tracks?limit=30").await).map(|found| CursorPage {
                items: songs_in(&found["data"])
                    .into_iter()
                    .map(|track| PlayHistory {
                        track,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }),
        },
        ApiRequest::ReorderPlaylist {
            playlist_id,
            range_start,
            insert_before,
            ..
        } => ApiResponse::PlaylistItemsChanged {
            id: playlist_id.clone(),
            message: String::new(),
            result: reorder_playlist(playlist_id, *range_start, *insert_before).await,
        },
        ApiRequest::RemoveFromPlaylist {
            playlist_id, uris, ..
        } => ApiResponse::PlaylistItemsChanged {
            id: playlist_id.clone(),
            message: "Removed from playlist".to_owned(),
            result: remove_from_playlist(playlist_id, uris).await,
        },
        ApiRequest::AddToPlaylist {
            playlist_id,
            playlist_name,
            uris,
            position,
        } => ApiResponse::PlaylistItemsChanged {
            id: playlist_id.clone(),
            message: format!("Added to {playlist_name}"),
            result: add_to_playlist(playlist_id, uris, *position).await,
        },
        ApiRequest::RecentContexts => ApiResponse::RecentContexts(recent_contexts().await),
        ApiRequest::CreatePlaylist { name, description, .. } => {
            ApiResponse::PlaylistCreated(create_playlist(name, description).await)
        }
        ApiRequest::UpdatePlaylist {
            id,
            name,
            description,
            ..
        } => ApiResponse::PlaylistUpdated {
            id: id.clone(),
            result: update_playlist(id, name.as_deref(), description.as_deref()).await,
        },
        ApiRequest::FollowPlaylist { id, follow } => ApiResponse::PlaylistFollowChanged {
            id: id.clone(),
            followed: *follow,
            result: keep_playlist(id, *follow).await,
        },
        ApiRequest::MadeForYou { generation, .. } => {
            ApiResponse::MadeForYou {
                generation: *generation,
                personalized: true,
                result: recommendation_groups().await.map(|groups| made_for_you_in(&groups)),
                top_mixes: Ok(Vec::new()),
            }
        }
        ApiRequest::NewReleases { generation } => ApiResponse::NewReleases {
            generation: *generation,
            result: recommendation_groups().await.map(|groups| new_releases_in(&groups)),
        },
        ApiRequest::NewReleaseTracks { albums, generation } => ApiResponse::NewReleaseTracks {
            generation: *generation,
            result: {
                let found = futures_util::future::join_all(
                    albums.iter().map(|listed| album_tracks(&listed.id)),
                )
                .await;
                Ok(found
                    .into_iter()
                    .filter_map(Result::ok)
                    .flat_map(|page| page.items)
                    .collect())
            },
        },
        ApiRequest::TopTracks {
            period,
            offset,
            full,
            generation,
        } => ApiResponse::TopTracks {
            period: *period,
            offset: *offset,
            full: *full,
            generation: *generation,
            // Every song arrives with the first page.
            result: if *offset == 0 {
                top_songs().await.map(|songs| page(songs, 0))
            } else {
                Ok(page(Vec::new(), *offset))
            },
        },
        ApiRequest::TopArtists { generation } => ApiResponse::TopArtists {
            generation: *generation,
            result: top_artists().await,
        },
        ApiRequest::Recommendations { generation, .. } => ApiResponse::Recommendations {
            generation: *generation,
            result: recommended_songs().await,
        },
        ApiRequest::SetSaved { uris, saved } => ApiResponse::SavedChanged {
            uris: uris.clone(),
            saved: *saved,
            result: set_loved(uris, *saved).await,
        },
        ApiRequest::Contains { uris } => ApiResponse::Contains {
            uris: uris.clone(),
            result: are_loved(uris).await,
        },
        ApiRequest::AddToQueue { uri, label, .. } => ApiResponse::QueueAdded {
            label: label.clone(),
            result: enqueue(uri).await,
        },
        ApiRequest::AddManyToQueue { request, uris, .. } => {
            let mut added = 0;
            let mut result = Ok(());
            for uri in uris {
                result = enqueue(uri).await;
                if result.is_err() {
                    break;
                }
                added += 1;
            }
            ApiResponse::QueueBatchAdded {
                request: *request,
                added,
                result,
            }
        }
        ApiRequest::Album { id } => ApiResponse::Album {
            id: id.clone(),
            result: album_by_id(id).await,
        },
        ApiRequest::AlbumTracks {
            id,
            offset,
            generation,
        } => ApiResponse::AlbumTracks {
            id: id.clone(),
            offset: *offset,
            generation: *generation,
            result: album_tracks(id).await,
        },
        ApiRequest::Artist { id } => {
            let found = get(&artist_path(id, "")).await;
            ApiResponse::Artist {
                id: id.clone(),
                result: found.and_then(|found| {
                    found["data"]
                        .get(0)
                        .map(artist)
                        .ok_or_else(|| ApiError::Decode("no such artist".into()))
                }),
            }
        }
        ApiRequest::ArtistTopTracks { id, generation } => ApiResponse::ArtistTopTracks {
            id: id.clone(),
            generation: *generation,
            result: artist_top_songs(id).await,
        },
        ApiRequest::ArtistAlbums { id, groups, offset } => {
            let found = get(&artist_path(id, &format!("/albums?limit=25&offset={offset}"))).await;
            ApiResponse::ArtistAlbums {
                id: id.clone(),
                groups: groups.clone(),
                offset: *offset,
                result: found.map(|found| {
                    let items: Vec<Album> = found["data"]
                        .as_array()
                        .map(|albums| albums.iter().map(album).collect())
                        .unwrap_or_default();
                    page(items, *offset)
                }),
            }
        }
        ApiRequest::RelatedArtists { id } => {
            // Only the catalog knows who's similar, and a library artist isn't in it.
            let found = if is_library_id(id) {
                Ok(json!({"data": []}))
            } else {
                get(&artist_path(id, "/view/similar-artists?limit=20")).await
            };
            ApiResponse::RelatedArtists {
                id: id.clone(),
                result: found.map(|found| {
                    found["data"]
                        .as_array()
                        .map(|artists| artists.iter().map(artist).collect())
                        .unwrap_or_default()
                }),
            }
        }
        _ => return None,
    })
}

// ---- Playback ----

fn song_id(uri: &str) -> Option<&str> {
    uri.strip_prefix("spotify:track:")
}

fn start_index(spec: &LoadSpec, ids: &[String]) -> usize {
    if let Some(wanted) = spec.offset_uri.as_deref().and_then(song_id)
        && let Some(index) = ids.iter().position(|id| id == wanted)
    {
        return index;
    }
    spec.offset_index.unwrap_or(0) as usize
}

/// The playlist the queue came from, and the order it was in.
struct Following {
    playlist: String,
    ids: Vec<String>,
}

static FOLLOWING: std::sync::Mutex<Option<Following>> = std::sync::Mutex::new(None);

fn following_lock() -> std::sync::MutexGuard<'static, Option<Following>> {
    FOLLOWING.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

type LibraryIds = serde_json::Map<String, Value>;

/// One page of a playlist's songs, added to `ids` in order.
fn add_songs(found: &Value, songs: &mut PlaylistSongs) {
    let PlaylistSongs { ids, library_ids, resources } = songs;
    for song in found["data"].as_array().into_iter().flatten() {
        remember_cover(song);
        resources.push(song.clone());
        let library = text(song, "id");
        match song["attributes"]["playParams"]["catalogId"].as_str() {
            Some(catalog) => {
                library_ids.insert(catalog.to_owned(), json!(library));
                ids.push(catalog.to_owned());
            }
            None => ids.push(library),
        }
    }
}

/// A playlist's songs in order, by catalog ID where they have one, with the
/// library ID of each for songs the catalog won't return, as uploads may be.
#[derive(Default)]
struct PlaylistSongs {
    ids: Vec<String>,
    library_ids: LibraryIds,
    /// The songs as Apple sent them, which MusicKit can play from.
    resources: Vec<Value>,
}

async fn playlist_songs(playlist: &str) -> ApiResult<PlaylistSongs> {
    const PAGE: u32 = 100;
    // Apple's own limit on a playlist is far above what anyone queues.
    const MOST: u32 = 5000;
    let path = |offset: u32| {
        format!("{}/tracks?limit={PAGE}&offset={offset}", playlist_path(playlist))
    };
    let first = or_empty(get(&path(0)).await)?;
    let mut songs = PlaylistSongs::default();
    add_songs(&first, &mut songs);
    if !first["next"].is_string() {
        return Ok(songs);
    }
    // The first page says how many there are, so the rest are asked for at once.
    let total = first["meta"]["total"].as_u64().map_or(MOST, |total| total as u32).min(MOST);
    let pages = futures_util::future::join_all(
        (PAGE..total).step_by(PAGE as usize).map(|offset| {
            let path = path(offset);
            async move { or_empty(get(&path).await) }
        }),
    )
    .await;
    for page in pages {
        add_songs(&page?, &mut songs);
    }
    Ok(songs)
}

/// The library playlists and albums Apple last played, newest first, as the
/// URIs the library lists them under. Apple names what was played by its
/// catalog ID; the library relationship gives the entry in the library.
async fn recent_contexts() -> ApiResult<Vec<String>> {
    const PAGES: u32 = 3;
    let pages = futures_util::future::join_all((0..PAGES).map(|page| async move {
        let path = format!(
            "/v1/me/recent/played?limit=10&offset={}&include%5Balbums%5D=library&include%5Bplaylists%5D=library",
            page * 10
        );
        or_empty(get(&path).await)
    }))
    .await;
    let mut uris: Vec<String> = Vec::new();
    for (index, page) in pages.into_iter().enumerate() {
        let page = match page {
            Ok(page) => page,
            Err(error) if index == 0 => return Err(error),
            Err(_) => break,
        };
        uris.extend(recent_from(&page));
    }
    let mut seen = std::collections::HashSet::new();
    uris.retain(|uri| seen.insert(uri.clone()));
    log::info!("apple: {} recently played playlists and albums", uris.len());
    Ok(uris)
}

fn recent_from(page: &Value) -> Vec<String> {
    let mut uris = Vec::new();
    for item in page["data"].as_array().into_iter().flatten() {
        let kind = match item["type"].as_str() {
            Some("playlists" | "library-playlists") => "playlist",
            Some("albums" | "library-albums") => "album",
            _ => continue,
        };
        let id = item["relationships"]["library"]["data"][0]["id"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                // Something played from the library is named by its library ID.
                let own = text(item, "id");
                (own.starts_with("p.") || own.starts_with("l.")).then_some(own)
            });
        if let Some(id) = id {
            uris.push(format!("spotify:{kind}:{id}"));
        }
    }
    uris
}

// MARK: playlist edits

/// The library IDs of a playlist's entries in order, the way Apple's
/// playlist editor names them. Refused when the playlist is longer than what
/// was read, since writing the order back would drop the rest.
async fn playlist_entries(playlist: &str) -> ApiResult<Vec<String>> {
    let songs = playlist_songs(playlist).await?;
    let entries: Vec<String> = songs.resources.iter().map(|song| text(song, "id")).collect();
    if entries.iter().any(String::is_empty) {
        return Err(ApiError::Decode("a song in the playlist has no library ID".into()));
    }
    Ok(entries)
}

/// Writes a playlist's whole order back, as the Music app's editor does.
async fn write_entries(playlist: &str, entries: &[String]) -> ApiResult<()> {
    let data: Vec<Value> = entries
        .iter()
        .map(|id| json!({"id": id, "type": "library-songs"}))
        .collect();
    privileged_send(
        "PUT",
        &format!("/v1/me/library/playlists/{playlist}/tracks"),
        &json!({ "data": data }).to_string(),
    )
    .await
}

/// The playlist's snapshot after a change, so the page keeps its rows.
async fn playlist_snapshot(id: &str) -> Option<String> {
    get(&format!("/v1/me/library/playlists/{id}"))
        .await
        .ok()?["data"]
        .get(0)
        .map(playlist)
        .and_then(|found| found.snapshot_id)
}

/// Moves the entry at `from` to before the entry that was at `before`, as
/// Spotify counts a move. False when either is out of range.
fn move_entry<T>(entries: &mut Vec<T>, from: usize, before: usize) -> bool {
    if from >= entries.len() || before > entries.len() {
        return false;
    }
    let entry = entries.remove(from);
    let to = if before > from { before - 1 } else { before };
    entries.insert(to, entry);
    true
}

/// Whether a playlist entry is one of `uris`, by catalog or library ID.
fn entry_matches(song: &Value, uris: &[String]) -> bool {
    let library = text(song, "id");
    let catalog = song["attributes"]["playParams"]["catalogId"].as_str();
    uris.iter().filter_map(|uri| uri.strip_prefix("spotify:track:")).any(|id| {
        id == library || Some(id) == catalog
    })
}

async fn reorder_playlist(playlist: &str, from: u32, before: u32) -> ApiResult<Option<String>> {
    let mut entries = playlist_entries(playlist).await?;
    if !move_entry(&mut entries, from as usize, before as usize) {
        return Err(ApiError::Decode("the playlist changed; try the move again".into()));
    }
    write_entries(playlist, &entries).await?;
    log::info!("apple: moved song {from} before {before} in {playlist}");
    Ok(playlist_snapshot(playlist).await)
}

async fn remove_from_playlist(playlist: &str, uris: &[String]) -> ApiResult<Option<String>> {
    let songs = playlist_songs(playlist).await?;
    let kept: Vec<String> = songs
        .resources
        .iter()
        .filter(|song| !entry_matches(song, uris))
        .map(|song| text(song, "id"))
        .collect();
    if kept.len() == songs.resources.len() {
        return Ok(playlist_snapshot(playlist).await);
    }
    write_entries(playlist, &kept).await?;
    log::info!("apple: removed {} songs from {playlist}", songs.resources.len() - kept.len());
    Ok(playlist_snapshot(playlist).await)
}

/// Adds songs at the end, as the public API does, then moves them to
/// `position` when one was asked for.
async fn add_to_playlist(
    playlist: &str,
    uris: &[String],
    position: Option<u32>,
) -> ApiResult<Option<String>> {
    let data: Vec<Value> = uris
        .iter()
        .filter_map(|uri| uri.strip_prefix("spotify:track:"))
        .map(|id| {
            let kind = if id.starts_with("i.") { "library-songs" } else { "songs" };
            json!({"id": id, "type": kind})
        })
        .collect();
    if data.is_empty() {
        return Err(ApiError::Decode("only songs can go in an Apple Music playlist".into()));
    }
    let added = data.len();
    send(
        "POST",
        &format!("/v1/me/library/playlists/{playlist}/tracks"),
        &json!({ "data": data }).to_string(),
    )
    .await?;
    log::info!("apple: added {added} songs to {playlist}");
    if let Some(position) = position {
        // Apple may take a moment to list what was just added.
        let mut entries = playlist_entries(playlist).await?;
        let before = entries.len().saturating_sub(added);
        if (position as usize) < before {
            let tail = entries.split_off(before);
            let at = position as usize;
            entries.splice(at..at, tail);
            write_entries(playlist, &entries).await?;
        }
    }
    Ok(playlist_snapshot(playlist).await)
}

/// Keeps the queue in step with changes made to its playlist elsewhere, as in
/// Music.app, once Apple has synced them. The song playing isn't interrupted.
async fn follow_playlist(client: Client) {
    loop {
        tokio::time::sleep(Duration::from_secs(20)).await;
        check_following(&client).await;
    }
}

async fn check_following(client: &Client) {
    let Some(mut playlist) = following_lock().as_ref().map(|following| following.playlist.clone())
    else {
        return;
    };
    let Ok(mut songs) = playlist_songs(&playlist).await else {
        return;
    };
    if songs.ids.is_empty()
        && let Some(moved) = moved_startup(&playlist).await
    {
        if let Some(following) = following_lock().as_mut()
            && following.playlist == playlist
        {
            following.playlist = moved.clone();
        }
        playlist = moved;
        match playlist_songs(&playlist).await {
            Ok(found) => songs = found,
            Err(_) => return,
        }
    }
    remember_startup(&playlist, &songs);
    let PlaylistSongs { ids, library_ids, .. } = songs;
    // Skipped unless this is still the playlist and its order really changed.
    let changed = following_lock().as_ref().is_some_and(|following| {
        following.playlist == playlist && following.ids != ids
    });
    if !changed || ids.is_empty() {
        return;
    }
    let request = c_string(&json!({"ids": ids, "libraryIDs": library_ids}).to_string());
    let (status, body) =
        call(|context, reply| unsafe { am_requeue(request.as_ptr(), context, reply) }).await;
    let reply = String::from_utf8_lossy(&body);
    if status == 200 && reply.contains("\"applied\":true") {
        if let Some(following) = following_lock().as_mut()
            && following.playlist == playlist
        {
            following.ids = ids;
        }
        log::info!("apple: the playlist changed, queue updated ({reply})");
        emit(&client.events, &client.waker, Event::RemoteChanged);
    }
}

/// The startup playlist as last seen, so the next launch can queue it without
/// waiting on Apple. It is checked against Apple right after.
#[derive(serde::Serialize, serde::Deserialize)]
struct StartupQueue {
    name: String,
    playlist: String,
    ids: Vec<String>,
    library_ids: LibraryIds,
    songs: Vec<Value>,
}

/// Where the startup playlist is kept, and its name.
static STARTUP: std::sync::OnceLock<(std::path::PathBuf, String)> = std::sync::OnceLock::new();
/// The startup playlist's ID, once found: only it is kept.
static STARTUP_ID: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn startup_id_lock() -> std::sync::MutexGuard<'static, Option<String>> {
    STARTUP_ID.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The startup playlist under its new ID, when Apple no longer has `playlist`,
/// the one it was found under before.
async fn moved_startup(playlist: &str) -> Option<String> {
    if startup_id_lock().as_deref() != Some(playlist) {
        return None;
    }
    let (_, name) = STARTUP.get()?;
    let found = get(&playlist_path(playlist)).await;
    let gone = match &found {
        Ok(found) => found["data"].get(0).is_none_or(is_gone),
        Err(error) => is_missing(error),
    };
    if !gone {
        return None;
    }
    let uri = playlist_named(name).await?;
    let id = uri.strip_prefix("spotify:playlist:")?.to_owned();
    log::info!("apple: the startup playlist moved from {playlist} to {id}");
    *startup_id_lock() = Some(id.clone());
    Some(id)
}

fn remembered_startup(path: &std::path::Path, name: &str) -> Option<StartupQueue> {
    let text = std::fs::read(path).ok()?;
    let queue: StartupQueue = serde_json::from_slice(&text).ok()?;
    (queue.name == name && !queue.ids.is_empty()).then_some(queue)
}

/// Kept only for the startup playlist, and only when it changed.
fn remember_startup(playlist: &str, songs: &PlaylistSongs) {
    let PlaylistSongs { ids, library_ids, resources } = songs;
    let Some((path, name)) = STARTUP.get() else {
        return;
    };
    // No songs is also what Apple says of a playlist it no longer has.
    if ids.is_empty() || startup_id_lock().as_deref() != Some(playlist) {
        return;
    }
    if let Some(known) = remembered_startup(path, name)
        && known.playlist == playlist
        && &known.ids == ids
    {
        return;
    }
    let queue = StartupQueue {
        name: name.clone(),
        playlist: playlist.to_owned(),
        ids: ids.clone(),
        library_ids: library_ids.clone(),
        songs: resources.clone(),
    };
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, serde_json::to_vec(&queue).unwrap_or_default()));
    if let Err(error) = written {
        log::warn!("apple: couldn't keep the startup playlist: {error}");
    }
}

/// `known` is a playlist's songs already in hand, from the last launch.
async fn load(
    spec: LoadSpec,
    warm: bool,
    known: Option<(Vec<String>, LibraryIds)>,
) -> anyhow::Result<()> {
    // A warm-up isn't a choice, and yields to any that is made.
    let turn = if warm { 0 } else { LOAD_TURN.fetch_add(1, Ordering::SeqCst) + 1 };
    let began = Instant::now();
    let mut library_ids = serde_json::Map::new();
    let mut next_following = None;
    let mut ids: Vec<String> = spec
        .uris
        .iter()
        .filter_map(|uri| song_id(uri).map(str::to_owned))
        .collect();
    if ids.is_empty()
        && let Some(song) = spec.context_uri.as_deref().and_then(song_id)
    {
        ids.push(song.to_owned());
    }
    if ids.is_empty()
        && let Some(album) = spec
            .context_uri
            .as_deref()
            .and_then(|context| context.strip_prefix("spotify:album:"))
    {
        ids = album_tracks(album)
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .items
            .into_iter()
            .filter_map(|track| track.id)
            .collect();
    }
    if ids.is_empty()
        && let Some(playlist) = spec
            .context_uri
            .as_deref()
            .and_then(|context| context.strip_prefix("spotify:playlist:"))
    {
        // Every song, so the queue is the whole playlist from the chosen one on.
        (ids, library_ids) = match known {
            Some(known) => known,
            None => {
                let songs = playlist_songs(playlist)
                    .await
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                remember_startup(playlist, &songs);
                (songs.ids, songs.library_ids)
            }
        };
        next_following = Some(Following {
            playlist: playlist.to_owned(),
            ids: ids.clone(),
        });
    }
    if ids.is_empty() {
        anyhow::bail!(
            "Playing {} isn't supported yet",
            spec.context_uri.as_deref().unwrap_or("this")
        );
    }
    // Fetching a long playlist takes a while: something newer may have been chosen.
    if turn > 0 && LOAD_TURN.load(Ordering::SeqCst) != turn {
        return Ok(());
    }
    let request = c_string(
        &json!({
            "generation": turn,
            "start": start_index(&spec, &ids),
            "positionMs": spec.position_ms,
            "play": spec.play,
            "warm": warm,
            "libraryIDs": library_ids,
            "ids": ids,
        })
        .to_string(),
    );
    let (status, body) = call(|context, reply| unsafe { am_load(request.as_ptr(), context, reply) }).await;
    let body = String::from_utf8_lossy(&body);
    if status != 200 {
        anyhow::bail!("{body}");
    }
    // A warm-up that found a song already loaded changed nothing.
    if !body.contains("skipped") {
        *following_lock() = next_following;
    }
    log::info!(
        "apple: load answered in {} ms ({body})",
        began.elapsed().as_millis()
    );
    Ok(())
}

/// The library playlist with this name, as a URI.
async fn playlist_named(name: &str) -> Option<String> {
    let mut offset = 0;
    loop {
        let found = get(&format!("/v1/me/library/playlists?limit=100&offset={offset}"))
            .await
            .ok()?;
        let page = listed(&found, offset, playlist);
        if let Some(playlist) = page.items.iter().find(|playlist| playlist.name == name) {
            return Some(playlist.uri.clone());
        }
        page.next.as_ref()?;
        offset += page.items.len() as u32;
    }
}

async fn warm_up(client: Client, startup_playlist: Option<String>) {
    use std::sync::atomic::Ordering;
    let began = Instant::now();
    // The songs from the last launch queue at once; Apple is asked after.
    let remembered = match (&startup_playlist, STARTUP.get()) {
        (Some(name), Some((path, _))) => remembered_startup(path, name),
        _ => None,
    };
    let (wanted, known) = match (remembered, &startup_playlist) {
        (Some(queue), _) => {
            // MusicKit plays from what Apple sent last time, with no new request.
            queue.songs.iter().for_each(remember_cover);
            let songs = c_string(&json!({"data": queue.songs}).to_string());
            call(|context, reply| unsafe { am_remember(songs.as_ptr(), context, reply) }).await;
            (
                Some(format!("spotify:playlist:{}", queue.playlist)),
                Some((queue.ids, queue.library_ids)),
            )
        }
        (None, Some(name)) => (playlist_named(name).await, None),
        (None, None) => (None, None),
    };
    let from_disk = known.is_some();
    if let Some(id) = wanted.as_deref().and_then(|uri| uri.strip_prefix("spotify:playlist:")) {
        *startup_id_lock() = Some(id.to_owned());
    }
    let spec = if let Some(playlist) = wanted {
        LoadSpec {
            context_uri: Some(playlist),
            play: false,
            ..Default::default()
        }
    } else {
        let Ok(recent) = get("/v1/me/recent/played/tracks?limit=1").await else {
            return;
        };
        let Some(track) = recent["data"].get(0).map(track) else {
            return;
        };
        LoadSpec {
            uris: vec![track.uri],
            play: false,
            ..Default::default()
        }
    };
    let chosen = &client.chosen;
    // Whatever was chosen while this waited on the network comes first.
    if chosen.load(Ordering::SeqCst) {
        return;
    }
    match load(spec, true, known).await {
        Ok(()) => {
            log::info!(
                "apple: warmed up in {} ms{}",
                began.elapsed().as_millis(),
                if from_disk { " from the last launch" } else { "" }
            );
            // Let the panel fetch the rows that just appeared.
            emit(&client.events, &client.waker, Event::RemoteChanged);
        }
        Err(error) => log::warn!("apple: warm-up failed: {error}"),
    }
    // Catch up with changes made since the last launch.
    if from_disk {
        check_following(&client).await;
    }
}

static STARTED: AtomicBool = AtomicBool::new(false);
static LOAD_TURN: AtomicU64 = AtomicU64::new(0);

/// The account the app's per-account caches are kept under, once signed in.
pub fn cache_account() -> Option<crate::api::AccountId> {
    STARTED
        .load(Ordering::Acquire)
        .then(|| crate::api::AccountId::new(DEVICE_ID))
}

/// Quitting stops the song: the player's process would keep it playing. On the
/// main thread, before it blocks waiting for the backend to finish.
pub fn stop_player() {
    if STARTED.load(Ordering::Acquire) {
        // SAFETY: takes no arguments.
        unsafe { am_stop() };
    }
}

/// The running side of Apple Music: the player's commands and its reported state.
#[derive(Clone)]
pub struct Client {
    events: std::sync::mpsc::Sender<Event>,
    waker: Waker,
    /// When the last song was asked for, and whether the player has taken it,
    /// until its first sound is reported. The old song's clock keeps running
    /// until then, so it can't count as the new song's sound.
    asked_at: Arc<std::sync::Mutex<Option<(Instant, bool)>>>,
    /// Something was chosen to play, so the warm-up must leave the player alone.
    chosen: Arc<std::sync::atomic::AtomicBool>,
    /// Skips asked for together, as a click on a row far down the queue does.
    skips: Arc<std::sync::atomic::AtomicI32>,
}

fn emit(events: &std::sync::mpsc::Sender<Event>, waker: &Waker, event: Event) {
    let _ = events.send(event);
    waker.wake();
}

impl Client {
    /// Signs in through MusicKit and starts reporting the player and its audio.
    pub fn start(
        events: std::sync::mpsc::Sender<Event>,
        waker: Waker,
        tap: Arc<crate::vis::AudioTap>,
        eq: crate::eq::SharedEq,
        initial_volume: u16,
        startup_playlist: Option<String>,
        playlist_cache_dir: std::path::PathBuf,
    ) -> Self {
        if let Some(name) = &startup_playlist {
            // Under the account's own folder, which goes when it signs out.
            let path = playlist_cache_dir.join(DEVICE_ID).join("startup-queue.json");
            let _ = STARTUP.set((path, name.clone()));
        }
        MAC_VOLUME.store(crate::app::volume_to_percent(initial_volume), Ordering::Relaxed);
        let _ = EVENTS.set((events.clone(), waker.clone()));
        STARTED.store(true, Ordering::Release);
        if privileged_available() {
            log::info!("apple: privileged token found; Apple lyrics and pinned items are on");
        } else if !cfg!(feature = "private-api") {
            log::info!("apple: the public API only; lyrics come from LRCLIB and files");
        } else {
            log::info!("apple: no privileged token; lyrics fall back to LRCLIB and pins are off");
        }
        let client = Self {
            events,
            waker,
            asked_at: Arc::default(),
            chosen: Arc::default(),
            skips: Arc::default(),
        };
        let starting = client.clone();
        tokio::spawn(async move {
            let (status, body) = call(|context, reply| unsafe { am_authorize(context, reply) }).await;
            if status != 200 {
                let body = String::from_utf8_lossy(&body).into_owned();
                log::warn!("apple: authorization refused: {body}");
                emit(
                    &starting.events,
                    &starting.waker,
                    Event::Auth(AuthStatus::Failed(format!(
                        "Apple Music access wasn't granted ({body})."
                    ))),
                );
                return;
            }
            emit(
                &starting.events,
                &starting.waker,
                Event::Auth(AuthStatus::Connected {
                    username: "Apple Music".to_owned(),
                }),
            );
            // The main window waits for an account, which a Spotify sign-in sends itself.
            emit(
                &starting.events,
                &starting.waker,
                Event::Api(Box::new(ApiResponse::Me(Ok(account())))),
            );
            emit(
                &starting.events,
                &starting.waker,
                Event::Playback(LocalPlayback::Ready {
                    device_id: DEVICE_ID.to_owned(),
                }),
            );
            start_route(eq, tap);
            // SAFETY: takes no arguments and keeps its own state.
            unsafe { am_speakers_start() };
            // The last song, paused: somewhere to resume, and the player's
            // process is already up when the first song is chosen.
            tokio::spawn(warm_up(starting.clone(), startup_playlist));
            tokio::spawn(follow_playlist(starting.clone()));
            starting.report_state().await;
        });
        client
    }

    /// Quitting says goodbye to the speaker, or it stays held for minutes.
    pub async fn stop(&self) {
        let leaving = tokio::task::spawn_blocking(|| leave_speaker(None));
        let _ = tokio::time::timeout(Duration::from_secs(2), leaving).await;
    }

    pub fn player(&self, command: PlayerCommand) {
        // SAFETY: am_control only reads its two plain arguments.
        let control = |operation: i32, value: f64| unsafe { am_control(operation, value) };
        match command {
            PlayerCommand::Toggle => control(1, 0.0),
            PlayerCommand::Next => {
                use std::sync::atomic::Ordering;
                if self.skips.fetch_add(1, Ordering::SeqCst) == 0 {
                    let skips = Arc::clone(&self.skips);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        let count = skips.swap(0, Ordering::SeqCst);
                        // SAFETY: am_skip only reads its plain argument.
                        unsafe { am_skip(count) };
                    });
                }
            }
            PlayerCommand::Previous => control(3, 0.0),
            PlayerCommand::Seek(position) => control(4, f64::from(position)),
            PlayerCommand::Shuffle(on) => control(5, if on { 1.0 } else { 0.0 }),
            PlayerCommand::Repeat(mode) => control(
                6,
                match mode {
                    RepeatMode::Off => 0.0,
                    RepeatMode::Context => 1.0,
                    RepeatMode::Track => 2.0,
                },
            ),
            PlayerCommand::Load(spec) => {
                *self.asked_at.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    Some((Instant::now(), false));
                self.chosen.store(true, std::sync::atomic::Ordering::SeqCst);
                let client = self.clone();
                tokio::spawn(async move {
                    let result = load(spec, false, None).await;
                    {
                        let mut asked = client
                            .asked_at
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        match (&result, asked.as_mut()) {
                            (Ok(()), Some(asked)) => asked.1 = true,
                            (Err(_), _) => *asked = None,
                            _ => {}
                        }
                    }
                    if let Err(error) = result {
                        emit(
                            &client.events,
                            &client.waker,
                            Event::Error(format!("Couldn't play that: {error}")),
                        );
                    }
                });
            }
            // MusicKit has no volume of its own: the route or the speaker applies it.
            PlayerCommand::Volume(volume) | PlayerCommand::VolumePreview(volume) => {
                let percent = crate::app::volume_to_percent(volume);
                if SPEAKER_ON.load(Ordering::Acquire)
                    && let Some(speaker) = speaker_lock().as_ref()
                {
                    SPEAKER_VOLUME.store(percent, Ordering::Relaxed);
                    // SAFETY: the lock keeps the session alive for this call.
                    unsafe { am_airplay_volume(speaker.session, f64::from(percent)) };
                } else {
                    MAC_VOLUME.store(percent, Ordering::Relaxed);
                }
            }
            // SAFETY: am_queue_clear takes no arguments.
            PlayerCommand::ClearQueue => unsafe { am_queue_clear() },
            // A click on a queue row jumps there; no row is taken out for it.
            PlayerCommand::Transfer
            | PlayerCommand::RemoveNextTrack { .. } => {}
            PlayerCommand::AddToQueue(uri) => {
                let client = self.clone();
                tokio::spawn(async move {
                    if let Err(error) = enqueue(&uri).await {
                        emit(
                            &client.events,
                            &client.waker,
                            Event::Error(format!("Couldn't queue that: {error}")),
                        );
                    }
                });
            }
        }
    }

    async fn report_state(self) {
        let mut track_sequence = 0;
        let mut seek_sequence = 0;
        let mut last_id = String::new();
        let mut last_position: Option<(u32, Instant)> = None;
        let mut last_sent: Option<(Playback, String, bool, RepeatMode, u8)> = None;
        let mut sent_at = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let (status, body) = call(|context, reply| unsafe { am_state(context, reply) }).await;
            if status != 200 {
                continue;
            }
            let Ok(state) = serde_json::from_slice::<Value>(&body) else {
                continue;
            };
            let playback = match state["status"].as_str().unwrap_or_default() {
                "playing" => Playback::Playing,
                "paused" | "interrupted" => Playback::Paused,
                "seekingForward" | "seekingBackward" => Playback::Loading,
                // A song waiting in the player is paused, ready to start.
                _ if state["id"].is_string() => Playback::Paused,
                _ => Playback::Stopped,
            };
            let position_ms = state["positionMs"].as_u64().unwrap_or_default() as u32;
            let id = text(&state, "id");
            if id != last_id {
                last_id.clone_from(&id);
                track_sequence += 1;
                // The rows around the song on have moved: fetch them.
                emit(&self.events, &self.waker, Event::RemoteChanged);
            }
            if playback == Playback::Playing && position_ms > 0 {
                let mut asked = self
                    .asked_at
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some((at, true)) = *asked {
                    log::info!(
                        "apple: first audio {} ms after the song was chosen",
                        at.elapsed().as_millis()
                    );
                    *asked = None;
                }
            }
            // A jump the clock can't explain is a seek, for lyrics and media panels.
            if let Some((previous, at)) = last_position {
                let expected = previous as i64 + at.elapsed().as_millis() as i64;
                if playback == Playback::Playing && (position_ms as i64 - expected).abs() > 1500 {
                    seek_sequence += 1;
                }
            }
            last_position = Some((position_ms, Instant::now()));
            let shuffle = state["shuffle"].as_bool().unwrap_or_default();
            let repeat = match state["repeat"].as_i64().unwrap_or_default() {
                2 => RepeatMode::Track,
                1 => RepeatMode::Context,
                _ => RepeatMode::Off,
            };
            let level = if SPEAKER_ON.load(Ordering::Acquire) {
                SPEAKER_VOLUME.load(Ordering::Relaxed)
            } else {
                MAC_VOLUME.load(Ordering::Relaxed)
            };
            let summary = (playback, id.clone(), shuffle, repeat, level);
            // Between changes the interface runs its own clock; correct it now and then.
            if last_sent.as_ref() == Some(&summary) && sent_at.elapsed() < Duration::from_secs(2) {
                continue;
            }
            last_sent = Some(summary);
            sent_at = Instant::now();
            let art = loadable_cover(&id, text(&state, "art"));
            let track = (!id.is_empty()).then(|| LocalTrack {
                uri: format!("spotify:track:{id}"),
                title: text(&state, "title"),
                artists: vec![ArtistRef {
                    name: text(&state, "artist"),
                    ..Default::default()
                }],
                album: text(&state, "album"),
                art_url: art.clone(),
                art_small_url: art,
                duration_ms: state["durationMs"].as_u64().unwrap_or_default() as u32,
                is_episode: false,
            });
            let local = LocalState {
                playback,
                track,
                position_ms,
                position_at: (playback == Playback::Playing).then(Instant::now),
                shuffle,
                repeat,
                connected: true,
                username: "Apple Music".to_owned(),
                seek_sequence,
                track_sequence,
                volume: crate::app::percent_to_volume(level),
                ..Default::default()
            };
            emit(&self.events, &self.waker, Event::Local(Box::new(local)));
        }
    }
}

// ---- The sound ----

// Apple's player has no volume or equalizer of its own. So its process is
// tapped and muted, as Spotifast does for Soloist, and its sound goes on from
// here: equalizer, visualizers, then this Mac at the app's volume, or a speaker.
// Nothing is stored: samples only pass through in memory.

unsafe extern "C" {
    fn am_player_pid() -> i32;
    fn spotifast_soloist_audio(
        pid: u32,
        context: *mut c_void,
        control: extern "C" fn(*mut c_void) -> u32,
        process: extern "C" fn(*mut c_void, *mut f32, usize, u32),
        event: extern "C" fn(*mut c_void, u32),
    ) -> i32;
}

/// The rate the visualizers and the speaker read.
const SHARED_RATE: u32 = 44_100;

static SPEAKER_ON: AtomicBool = AtomicBool::new(false);
/// The Mac's volume, 0 to 100.
static MAC_VOLUME: AtomicU8 = AtomicU8::new(100);
/// The speaker's volume as last set here, 0 to 100.
static SPEAKER_VOLUME: AtomicU8 = AtomicU8::new(100);
static ROUTE_STOP: AtomicBool = AtomicBool::new(false);

struct Route {
    shared: crate::eq::SharedEq,
    eq: crate::eq::Processor,
    limiter: crate::limiter::Limiter,
    resampler: Option<crate::resample::Resampler>,
    rate: u32,
    tap: Arc<crate::vis::AudioTap>,
}

impl Route {
    fn new(shared: crate::eq::SharedEq, tap: Arc<crate::vis::AudioTap>) -> Self {
        let mut route = Self {
            eq: crate::eq::Processor::new(shared.clone()),
            shared,
            limiter: crate::limiter::Limiter::new(f64::from(SHARED_RATE)),
            resampler: None,
            rate: SHARED_RATE,
            tap,
        };
        route.reset(SHARED_RATE);
        route
    }

    fn reset(&mut self, rate: u32) {
        self.rate = rate;
        self.eq = crate::eq::Processor::at_rate(self.shared.clone(), rate);
        self.limiter = crate::limiter::Limiter::new(f64::from(rate));
        self.resampler = crate::resample::Resampler::new(rate, SHARED_RATE, 2);
        self.tap.clear();
    }

    fn process(&mut self, samples: &mut [f32], rate: u32) {
        if !(8_000..=192_000).contains(&rate) || !samples.len().is_multiple_of(2) {
            samples.fill(0.0);
            return;
        }
        if self.rate != rate {
            self.reset(rate);
        }
        let mut wide: Vec<f64> = samples
            .iter()
            .map(|sample| if sample.is_finite() { f64::from(*sample) } else { 0.0 })
            .collect();
        self.eq.process(&mut wide);
        self.limiter.process(&mut wide, 1.0);
        let narrow: Vec<f32> = wide.iter().map(|sample| *sample as f32).collect();
        let shared = match &mut self.resampler {
            Some(resampler) => resampler.process(&narrow),
            None => narrow.clone(),
        };
        let on_speaker = SPEAKER_ON.load(Ordering::Acquire);
        if on_speaker
            && let Ok(speaker) = SPEAKER.try_lock()
            && let Some(speaker) = speaker.as_ref()
        {
            // SAFETY: the lock keeps the session alive; the slice outlives the call.
            unsafe { am_airplay_push(speaker.session, shared.as_ptr(), shared.len()) };
        }
        let for_visuals: Vec<f64> = shared.iter().copied().map(f64::from).collect();
        self.tap.push(&for_visuals, 1.0);
        if on_speaker {
            samples.fill(0.0);
        } else {
            let gain = (f32::from(MAC_VOLUME.load(Ordering::Relaxed).min(100)) / 100.0).powi(3);
            for (sample, processed) in samples.iter_mut().zip(narrow) {
                *sample = processed * gain;
            }
        }
    }
}

extern "C" fn route_control(_context: *mut c_void) -> u32 {
    // Bit 0 stops the route; bit 1 says sound is wanted.
    u32::from(ROUTE_STOP.load(Ordering::Acquire)) | 2
}

extern "C" fn route_process(context: *mut c_void, data: *mut f32, count: usize, rate: u32) {
    // SAFETY: the native worker owns this exclusive buffer and calls serially,
    // and `run_route` keeps the route alive until the native call returns.
    let (route, samples) = unsafe {
        (
            &mut *context.cast::<Route>(),
            std::slice::from_raw_parts_mut(data, count),
        )
    };
    let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        route.process(samples, rate);
    }))
    .is_err();
    if failed {
        samples.fill(0.0);
        ROUTE_STOP.store(true, Ordering::Release);
    }
}

extern "C" fn route_event(context: *mut c_void, event: u32) {
    match event {
        1 => log::info!("apple: the player's sound now goes through the app"),
        2 => {
            // SAFETY: events and processing run serially on the native worker.
            let route = unsafe { &mut *context.cast::<Route>() };
            let rate = route.rate;
            route.reset(rate);
        }
        // Whatever failed, starting over finds the process and device afresh.
        3 => ROUTE_STOP.store(true, Ordering::Release),
        _ => {}
    }
}

/// Keeps the route on the player's process for the life of the app. The process
/// comes and goes, and the route restarts when the output device changes.
fn start_route(shared: crate::eq::SharedEq, tap: Arc<crate::vis::AudioTap>) {
    std::thread::Builder::new()
        .name("applebum-route".to_owned())
        .spawn(move || {
            loop {
                // SAFETY: only reads Core Audio's process list.
                let pid = unsafe { am_player_pid() };
                if pid <= 0 {
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
                ROUTE_STOP.store(false, Ordering::Release);
                let watcher = std::thread::spawn(move || {
                    while !ROUTE_STOP.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(500));
                        // SAFETY: as above.
                        if unsafe { am_player_pid() } != pid {
                            ROUTE_STOP.store(true, Ordering::Release);
                        }
                    }
                });
                let mut route = Route::new(shared.clone(), Arc::clone(&tap));
                // SAFETY: `route` outlives this call, which joins its callbacks.
                let status = unsafe {
                    spotifast_soloist_audio(
                        pid as u32,
                        std::ptr::from_mut(&mut route).cast(),
                        route_control,
                        route_process,
                        route_event,
                    )
                };
                ROUTE_STOP.store(true, Ordering::Release);
                let _ = watcher.join();
                log::info!("apple: the sound route ended ({status}), restarting");
                std::thread::sleep(Duration::from_millis(300));
            }
        })
        .expect("the route thread starts");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_library_songs_cover_comes_from_apples_listing() {
        remember_cover(&json!({"id": "i.cover", "attributes": {
            "artwork": {"url": "https://example.test/a/{w}x{h}bb.jpg"},
            "playParams": {"catalogId": "990011"}
        }}));
        let listed = Some("https://example.test/a/640x640bb.jpg".to_owned());
        assert_eq!(loadable_cover("i.cover", "musicKit://artwork/x".into()), listed);
        assert_eq!(loadable_cover("990011", String::new()), listed);
        assert_eq!(
            loadable_cover("990011", "https://example.test/own.jpg".into()).as_deref(),
            Some("https://example.test/own.jpg")
        );
        assert_eq!(loadable_cover("i.unknown", String::new()), None);
    }

    #[test]
    fn a_move_counts_before_as_spotify_does() {
        let mut down = vec!['a', 'b', 'c', 'd'];
        assert!(move_entry(&mut down, 0, 3));
        assert_eq!(down, ['b', 'c', 'a', 'd']);
        let mut up = vec!['a', 'b', 'c', 'd'];
        assert!(move_entry(&mut up, 3, 1));
        assert_eq!(up, ['a', 'd', 'b', 'c']);
        let mut end = vec!['a', 'b', 'c'];
        assert!(move_entry(&mut end, 0, 3));
        assert_eq!(end, ['b', 'c', 'a']);
        assert!(!move_entry(&mut end, 3, 0));
        assert!(!move_entry(&mut end, 0, 4));
    }

    #[test]
    fn recently_played_names_the_library_entries() {
        let page = json!({"data": [
            {"type": "playlists", "id": "pl.u-x", "relationships": {"library": {"data": [{"id": "p.own"}]}}},
            {"type": "stations", "id": "ra.1"},
            {"type": "albums", "id": "123", "relationships": {"library": {"data": [{"id": "l.mine"}]}}},
            {"type": "albums", "id": "456", "relationships": {"library": {"data": []}}},
            {"type": "library-playlists", "id": "p.direct"}
        ]});
        assert_eq!(
            recent_from(&page),
            ["spotify:playlist:p.own", "spotify:album:l.mine", "spotify:playlist:p.direct"]
        );
    }

    #[test]
    fn a_playlist_entry_matches_by_catalog_or_library_id() {
        let song = json!({"id": "i.lib", "attributes": {"playParams": {"catalogId": "77"}}});
        let upload = json!({"id": "i.up", "attributes": {"playParams": {}}});
        assert!(entry_matches(&song, &["spotify:track:77".into()]));
        assert!(entry_matches(&song, &["spotify:track:i.lib".into()]));
        assert!(entry_matches(&upload, &["spotify:track:i.up".into()]));
        assert!(!entry_matches(&upload, &["spotify:track:77".into()]));
    }

    #[test]
    fn library_songs_and_albums_can_be_favorited_too() {
        assert_eq!(rateable("spotify:track:1440895179"), Some(("songs", "1440895179")));
        assert_eq!(rateable("spotify:track:i.QOkzAhPQxqN3"), Some(("library-songs", "i.QOkzAhPQxqN3")));
        assert_eq!(rateable("spotify:album:l.mq54qMc"), Some(("library-albums", "l.mq54qMc")));
        assert_eq!(rateable("spotify:album:i.wrong"), None);
        assert_eq!(rateable("spotify:playlist:p.a"), None);
    }

    #[test]
    fn a_playlist_without_a_name_is_one_apple_no_longer_has() {
        assert!(is_gone(&json!({"id": "p.a", "attributes": {
            "canEdit": false, "lastModifiedDate": "1970-01-01T00:00:00Z",
            "playParams": {"id": "p.a", "isLibrary": true, "kind": "playlist"}
        }})));
        assert!(!is_gone(&json!({"id": "p.b", "attributes": {"name": "2026"}})));
    }

    #[test]
    fn a_playlist_snapshot_follows_apples_version_hash() {
        let listed = json!({"id": "p.a", "attributes": {
            "name": "A", "lastModifiedDate": "2026-01-01T00:00:00Z",
            "playParams": {"versionHash": "abc"}
        }});
        assert_eq!(playlist(&listed).snapshot_id.as_deref(), Some("abc"));
        let dated = json!({"id": "p.b", "attributes": {"name": "B", "lastModifiedDate": "2026-01-01T00:00:00Z"}});
        assert_eq!(playlist(&dated).snapshot_id.as_deref(), Some("2026-01-01T00:00:00Z"));
    }

    #[test]
    fn pins_keep_apple_order_and_skip_what_cannot_open() {
        let found = json!({
            "data": [
                {"id": "l.album1", "type": "library-albums"},
                {"id": "i.song1", "type": "library-songs"},
                {"id": "x.odd", "type": "library-something"},
                {"id": "p.list1", "type": "library-playlists"},
                {"id": "r.artist1", "type": "library-artists"},
                {"id": "l.missing", "type": "library-albums"}
            ],
            "resources": {
                "library-albums": {
                    "l.album1": {"id": "l.album1", "attributes": {"name": "An Album"}}
                },
                "library-songs": {
                    "i.song1": {"id": "i.song1", "attributes": {"name": "A Song", "artistName": "An Artist"}}
                },
                "library-playlists": {
                    "p.list1": {"id": "p.list1", "attributes": {"name": "A Playlist"}}
                },
                "library-artists": {
                    "r.artist1": {"id": "r.artist1", "attributes": {"name": "An Artist"}}
                }
            }
        });
        let items = pinned_from(&found);
        let kinds: Vec<&str> = items
            .iter()
            .map(|item| match item {
                crate::model::PinnedItem::Track(_) => "song",
                crate::model::PinnedItem::Album(_) => "album",
                crate::model::PinnedItem::Playlist(_) => "playlist",
                crate::model::PinnedItem::Artist(_) => "artist",
            })
            .collect();
        assert_eq!(kinds, ["album", "song", "playlist", "artist"]);
        assert_eq!(items[0].uri(), "spotify:album:l.album1");
        assert_eq!(items[1].uri(), "spotify:track:i.song1");
    }
}
