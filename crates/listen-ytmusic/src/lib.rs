//! YouTube Music backend (unofficial API use; YouTube changes break it from time to time).
//!
//! * Library, search, albums, artists, playlists, likes, history, home feed: `ytmapi-rs` (InnerTube),
//!   signed in with cookies from a local browser ([`browser`]) or a cookie export ([`cookies`]).
//! * Pages ytmapi-rs can't read (home feed, browse grids, song lists, the library extras) are parsed from
//!   InnerTube JSON by hand. The page-parsing helpers they share (items, text runs, thumbnails, song
//!   shelves, continuation tokens: `Continuation`, `next_token`) live in `home`; `library` and the other
//!   parsers import them from there.
//! * Audio: `yt-dlp` resolves a stream URL for mpv. Analysed or DJ-mixed songs are fetched into a local
//!   cache ([`audio`]) under a shared request budget ([`budget`]); playback prefers the cached copy.

mod artist;
pub mod audio;
pub mod browser;
pub mod budget;
pub mod channels;
pub mod cookies;
pub mod favorites;
mod home;
mod library;
pub mod loudness;
pub mod query;
pub mod token;
pub mod ytdlp;

use async_trait::async_trait;
use listen_core::model::{
    Album, Artist, ArtistRef, GainInfo, ImageRef, LyricLine, Lyrics, Page, Playlist, SearchResults, ServerId,
    Song, SourceKind,
};
use listen_core::settings::StreamQuality;
use listen_source::{
    AlbumQuery, AlbumSort, AnalysisSource, AudioInput, Capabilities, HomeShelf, ItemKind, ListQuery,
    MusicSource, PlaylistView, Result, ScrobbleEvent, SongQuery, SourceError, StreamSource, Urgency,
    clientside,
};
use rand::seq::SliceRandom;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use ytmapi_rs::YtMusic;
use ytmapi_rs::common::{AlbumID, ArtistChannelID, Explicit, LikeStatus, Thumbnail, VideoID, YoutubeID};
use ytmapi_rs::parse::{GetAlbum, ParsedSongAlbum, ParsedSongArtist};
use ytmapi_rs::query::search::{AlbumsFilter, ArtistsFilter, FilteredSearch, PlaylistsFilter, SongsFilter};
use ytmapi_rs::query::{
    AddHistoryItemQuery, GetAlbumQuery, GetArtistQuery, GetHistoryQuery, GetLyricsIDQuery, GetLyricsQuery,
    GetSongTrackingUrlQuery, GetWatchPlaylistQuery, Query, RateSongQuery, SearchQuery,
};

/// Library > Albums.
const LIBRARY_ALBUMS: &str = "FEmusic_liked_albums";
/// Library > Playlists.
const LIBRARY_PLAYLISTS: &str = "FEmusic_liked_playlists";
/// Library lists are fetched completely and reused for this long.
const LIBRARY_TTL: Duration = Duration::from_secs(10 * 60);
/// How long after Listen edits a playlist its reads are not cached.
const EDIT_SETTLE: Duration = Duration::from_secs(90);
/// Browse id of the "Liked Music" auto-playlist.
pub const LIKED_PLAYLIST: &str = "VLLM";
/// Pseudo playlist of the songs the user uploaded (a library page, not a playlist).
pub const UPLOADS_PLAYLIST: &str = "FEmusic_library_privately_owned_tracks";
/// Cookie for signed-out use: only the EU consent cookie (search, albums,
/// artists and radio work; there is no personal library).
pub const GUEST_COOKIE: &str = "SOCS=CAI; SAPISID=guest;";

struct Cached<T> {
    at: Instant,
    items: Vec<T>,
}

/// The liked songs with their search haystacks, built once per library refresh.
struct CachedSongs {
    at: Instant,
    list: std::sync::Arc<clientside::SongList>,
}

/// One entry of a playlist as YouTube Music edits it: the song and the id of
/// this place in the playlist (the same song can be in it twice).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistEntry {
    pub video_id: String,
    pub set_video_id: Option<String>,
}

/// The entries of a playlist read so far, all from one load.
#[derive(Clone, Default)]
struct Entries {
    load: u64,
    list: Vec<PlaylistEntry>,
    /// The last page is read: there are no more entries.
    complete: bool,
}

impl Entries {
    /// The view `seen` as one [`listen_source::locate_entries`] can compare with these entries: they must be
    /// all of the playlist, or, while the view still loads, start with it and come from the load its pages
    /// come from. A song that goes on right behind the view could be another copy of its last row.
    fn comparable<'a>(&self, seen: PlaylistView<'a>) -> Option<PlaylistView<'a>> {
        let Some(cursor) = seen.more else {
            return self.complete.then_some(seen);
        };
        let of_this_load = decode_cursor(cursor).is_some_and(|(load, _)| load == self.load);
        let mut now = self.list.iter().map(|e| e.video_id.as_str());
        let starts_like_it = seen.songs.iter().all(|s| now.next() == Some(s.as_str()));
        let goes_on = now.next().is_some_and(|next| seen.songs.last().is_some_and(|s| s == next));
        (of_this_load && starts_like_it && !goes_on).then(|| PlaylistView::whole(seen.songs))
    }

    /// Whether the entries on hand say what a move from `from` to `to` needs: an entry moved down goes
    /// before the one that follows its new place, and "none follows" is true only for the whole list.
    fn shows_move(&self, from: usize, to: usize) -> bool {
        let last = from.max(to);
        last + 1 < self.list.len() || (self.complete && last < self.list.len())
    }
}

pub struct YouTubeMusic {
    server_id: ServerId,
    yt: YtMusic<token::CookieToken>,
    /// The cookies in use, to read them from the browser again when YouTube rotates the session.
    session: Option<token::Session>,
    ytdlp: ytdlp::YtDlp,
    songs: Mutex<Option<CachedSongs>>,
    albums: Mutex<Option<Cached<Album>>>,
    /// Complete playlists by browse id.
    playlist_cache: Mutex<std::collections::HashMap<String, Cached<Song>>>,
    /// When Listen last edited each playlist. YouTube Music shows its own edits with a delay, so a read
    /// shortly after an edit is not cached.
    edited: std::sync::Mutex<std::collections::HashMap<String, Instant>>,
    /// Playlists being loaded page by page: the number of the load and its songs so far.
    playlist_partial: Mutex<std::collections::HashMap<String, (u64, Vec<Song>)>>,
    /// The entries of the playlists read so far, in list order: the ids that
    /// removing and moving address (see [`PlaylistEntry`]).
    playlist_items: std::sync::Mutex<std::collections::HashMap<String, Entries>>,
    /// Numbers the loads of playlists: the same list can be read twice at a time (left and opened again,
    /// or played while its page still loads), and the pages of the two must not mix.
    loads: std::sync::atomic::AtomicU64,
    guest: bool,
    /// The last artist page fetched: the page, the albums, the top songs and the
    /// related artists all come from the same response. It also holds `subscribed` (the
    /// user's state), so subscribing and unsubscribing forget it.
    artist_page: std::sync::Mutex<Option<(String, std::time::Instant, std::sync::Arc<artist::ArtistData>)>>,
    /// What is liked, saved and followed (see [`favorites::Known`]).
    known: std::sync::Mutex<favorites::Known>,
    /// The answers of a unit test, which never reaches YouTube.
    #[cfg(test)]
    fake: std::sync::Mutex<std::collections::VecDeque<Result<String>>>,
    /// The playlist edits a unit test sent.
    #[cfg(test)]
    edits: std::sync::Mutex<Vec<serde_json::Value>>,
    /// `StreamQuality` as a `u8` (see `to_u8`).
    quality: std::sync::atomic::AtomicU8,
}

/// Reads an artist page with ytmapi-rs; when that fails (typically a page with
/// a visual header instead of the immersive one) the raw response is read once
/// with Listen's own parser. Only after [`worth_another_try`].
async fn load_artist<F1, Fut1, F2, Fut2>(primary: F1, fallback: F2) -> Result<artist::ArtistData>
where
    F1: FnOnce() -> Fut1,
    Fut1: std::future::Future<Output = Result<artist::ArtistData>>,
    F2: FnOnce() -> Fut2,
    Fut2: std::future::Future<Output = Result<artist::ArtistData>>,
{
    match primary().await {
        Err(e) if worth_another_try(&e) => {
            tracing::debug!("artist page: {e}; reading the raw response");
            fallback().await
        }
        other => other,
    }
}

/// Whether another request can still give a page that failed with `e`: not without a sign-in, and a request
/// that failed on the way was repeated by [`YouTubeMusic::send`] already.
fn worth_another_try(e: &SourceError) -> bool {
    !matches!(e, SourceError::Auth(_) | SourceError::Network(_))
}

/// Whether a request that failed on the way after `waited` is repeated. Not after the full silence: the
/// next one would most likely wait as long, and the error shows only after the last.
fn ask_again(failed: u64, retries: u64, waited: Duration) -> bool {
    failed < retries && waited < token::SILENCE
}

/// An error text without the request's address: ytmapi-rs hands over reqwest's text, " for url (…)"
/// included, and that is a long line of parameters nobody can use.
pub(crate) fn without_url(text: &str) -> String {
    match text.split_once(" for url (") {
        Some((before, rest)) => format!("{before}{}", rest.split_once(')').map_or("", |(_, after)| after)),
        None => text.to_string(),
    }
}

fn source_err(e: ytmapi_rs::Error) -> SourceError {
    let text = without_url(&e.to_string());
    match e.into_kind() {
        ytmapi_rs::error::ErrorKind::Header | ytmapi_rs::error::ErrorKind::InvalidUserAgent(_) => {
            SourceError::Auth(format!("YouTube Music rejected the sign-in ({text})"))
        }
        ytmapi_rs::error::ErrorKind::OtherErrorCodeInResponse { code: 401 | 403, message } => {
            SourceError::Auth(format!("sign-in expired or invalid: {message}"))
        }
        ytmapi_rs::error::ErrorKind::Web { message } => SourceError::Network(without_url(&message)),
        _ => SourceError::Other(text),
    }
}

/// "3:45" / "1:02:03" → Duration.
pub fn parse_duration(s: &str) -> Duration {
    let secs = s
        .trim()
        .split(':')
        .try_fold(0u64, |acc, part| part.trim().parse::<u64>().ok().map(|n| acc * 60 + n))
        .unwrap_or(0);
    Duration::from_secs(secs)
}

/// Largest thumbnail, as an image reference.
fn thumb(list: &[Thumbnail]) -> Option<ImageRef> {
    list.iter().max_by_key(|t| t.width).map(|t| ImageRef::Url(t.url.clone()))
}

/// Rewrites googleusercontent sizing (`=w120-h120-…`) to the requested size.
pub fn resize_thumbnail(url: &str, size: u32) -> String {
    if let Some(pos) = url.rfind("=w")
        && url.contains("googleusercontent.com")
    {
        return format!("{}=w{size}-h{size}-l90-rj", &url[..pos]);
    }
    url.to_string()
}

fn artist_refs(list: &[ParsedSongArtist]) -> Vec<ArtistRef> {
    list.iter()
        .map(|a| ArtistRef { id: a.id.as_ref().map(|id| id.get_raw().to_string()), name: a.name.clone() })
        .collect()
}

fn name_ref(name: &str) -> Vec<ArtistRef> {
    if name.is_empty() { vec![] } else { vec![ArtistRef { id: None, name: name.to_string() }] }
}

/// Playlist ids need the `VL` prefix for browsing.
/// Gives the albums without a year (history entries) the year of the same album in `library`;
/// albums that aren't saved stay without one.
fn fill_years(albums: &mut [Album], library: &[Album]) {
    let years: std::collections::HashMap<&str, i32> =
        library.iter().filter_map(|a| Some((a.id.as_str(), a.year?))).collect();
    for a in albums.iter_mut().filter(|a| a.year.is_none()) {
        a.year = years.get(a.id.as_str()).copied();
    }
}

/// Whether a raw InnerTube answer counts as signed in: every page a guest gets has the sign-in
/// button, and no page an account gets has it. What has no page (a like, an edit) is refused with
/// error 401 instead.
fn signed_in_answer(guest: bool, text: &str) -> bool {
    guest || !(token::signed_out_page(text) || unauthenticated(text))
}

/// InnerTube's error 401 (a short JSON object; no page is parsed for this).
fn unauthenticated(text: &str) -> bool {
    text.len() < 8192
        && serde_json::from_str::<serde_json::Value>(text)
            .is_ok_and(|json| json.pointer("/error/code").and_then(serde_json::Value::as_u64) == Some(401))
}

/// Every song of Liked Music is a favourite, whether or not its row has a like button: the heart,
/// the like/unlike toggles and the Favorited filter all read `Song::favorite`.
fn mark_liked_music(browse_id: &str, songs: &mut [Song]) {
    if browse_id == LIKED_PLAYLIST {
        songs.iter_mut().for_each(|s| s.favorite = true);
    }
}

fn playlist_browse_id(id: &str) -> String {
    if id.starts_with("VL") || id == UPLOADS_PLAYLIST { id.to_string() } else { format!("VL{id}") }
}

/// Page cursors for [`MusicSource::playlist_page`]: the continuation style, the load the page belongs to
/// and the token.
fn encode_cursor(load: u64, c: &home::Continuation) -> String {
    match c {
        home::Continuation::Body(t) => format!("B{load}|{t}"),
        home::Continuation::Params(t) => format!("P{load}|{t}"),
    }
}

fn decode_cursor(s: &str) -> Option<(u64, home::Continuation)> {
    let (head, token) = s.split_once('|')?;
    let continuation = match head.get(..1)? {
        "B" => home::Continuation::Body(token.to_string()),
        "P" => home::Continuation::Params(token.to_string()),
        _ => return None,
    };
    Some((head[1..].parse().ok()?, continuation))
}

/// Whether a library page is YouTube's "nothing here yet" message.
fn empty_message(json: &serde_json::Value) -> bool {
    json.pointer(
        "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents",
    )
    .and_then(serde_json::Value::as_array)
    .is_some_and(|c| {
        c.len() == 1 && c[0].pointer("/itemSectionRenderer/contents/0/messageRenderer").is_some()
    })
}

/// "Alex • 25 tracks" (a library grid tile's subtitle) → the author and the track count.
fn playlist_subtitle(subtitle: &str) -> (Option<String>, Option<u32>) {
    // List rows start with the type ("Playlist • Alex • 25 tracks").
    let parts: Vec<&str> = subtitle
        .split(" • ")
        .map(str::trim)
        .filter(|p| !p.is_empty() && !p.eq_ignore_ascii_case("playlist"))
        .collect();
    let count = parts.iter().rev().find_map(|p| track_count(p));
    let author = parts.first().filter(|p| track_count(p).is_none()).map(|p| p.to_string());
    (author, count)
}

fn track_count(label: &str) -> Option<u32> {
    label.split_whitespace().next().and_then(|n| n.replace([',', '.'], "").parse().ok())
}

fn year(s: &str) -> Option<i32> {
    s.trim().parse().ok()
}

impl YouTubeMusic {
    /// Signs in with the stored secret: a browser profile to read cookies from
    /// ([`browser::Profile::to_secret`]) or a music.youtube.com cookie export (JSON, Netscape `cookies.txt`
    /// or a raw `Cookie` header). Empty = guest.
    pub async fn connect(server_id: ServerId, secret: &str) -> Result<Self> {
        if let Some(profile) = browser::Profile::from_secret(secret) {
            // The profile, not just its cookies: YouTube rotates the session token while Listen
            // runs, and the cookies have to be read again when it does (see `token::Session`).
            return Self::connect_browser(server_id, profile, false).await;
        }
        let cookie = secret;
        let guest = cookie.trim().is_empty() || cookie.trim() == GUEST_COOKIE;
        let cookie = if guest {
            GUEST_COOKIE.to_string()
        } else {
            cookies::to_header(cookie).map_err(SourceError::Auth)?
        };
        if !cookie.contains("SAPISID=") {
            return Err(SourceError::Auth(
                "no SAPISID cookie found — export the cookies while signed in to music.youtube.com".into(),
            ));
        }
        Self::connect_cookies(server_id, &cookie, None, guest).await
    }

    /// Signs in with a `Cookie` header, acting as the brand-account channel
    /// `page_id` if given. Sends one request to music.youtube.com (the client version), also for a guest.
    pub async fn connect_cookies(
        server_id: ServerId,
        cookie: &str,
        page_id: Option<String>,
        guest: bool,
    ) -> Result<Self> {
        let token = token::CookieToken::new(cookie, page_id).await.map_err(SourceError::Auth)?;
        Self::with_token(server_id, token, guest)
    }

    /// As [`YouTubeMusic::connect_cookies`], reading the cookies from the browser again while Listen
    /// runs: YouTube rotates the session token, and an old one is answered as signed out.
    pub async fn connect_browser(
        server_id: ServerId,
        profile: browser::Profile,
        guest: bool,
    ) -> Result<Self> {
        let page_id = profile.page_id.clone();
        let token = token::CookieToken::from_profile(profile, page_id).await.map_err(SourceError::Auth)?;
        Self::with_token(server_id, token, guest)
    }

    /// A guest built without any request, for unit tests: they never reach a real host, and
    /// [`YouTubeMusic::connect`] fetches music.youtube.com even for a guest.
    #[cfg(test)]
    fn offline_guest(server_id: ServerId) -> Self {
        let token = token::CookieToken::offline(GUEST_COOKIE).expect("the guest cookie has a SAPISID");
        Self::with_token(server_id, token, true).expect("the client builds without a request")
    }

    fn with_token(server_id: ServerId, token: token::CookieToken, guest: bool) -> Result<Self> {
        let session = token.session().can_refresh().then(|| token.session());
        let yt = token::client()
            .and_then(|c| ytmapi_rs::YtMusicBuilder::new_with_client(c).with_auth_token(token).build())
            .map_err(source_err)?;
        Ok(Self {
            session,
            server_id,
            yt,
            ytdlp: ytdlp::YtDlp::new(),
            quality: std::sync::atomic::AtomicU8::new(0),
            songs: Mutex::default(),
            albums: Mutex::default(),
            playlist_cache: Mutex::default(),
            edited: std::sync::Mutex::default(),
            playlist_partial: Mutex::default(),
            playlist_items: std::sync::Mutex::default(),
            loads: std::sync::atomic::AtomicU64::new(0),
            artist_page: std::sync::Mutex::default(),
            known: std::sync::Mutex::default(),
            #[cfg(test)]
            fake: std::sync::Mutex::default(),
            #[cfg(test)]
            edits: std::sync::Mutex::default(),
            guest,
        })
    }

    /// Signed out: no library, likes, playlists or history.
    pub fn is_guest(&self) -> bool {
        self.guest
    }

    pub async fn check_ytdlp(&self) -> std::result::Result<String, String> {
        self.ytdlp.check().await
    }

    /// The song's audio as a local file, fetched into [`audio::cache`] if missing. `Ok(None)`: a background
    /// fetch found no budget slot (try later) or the only format is HLS. A failing edge node gets the
    /// playback retry ladder (backup server, fresh URL, its backup).
    pub async fn fetch_audio(
        &self,
        video_id: &str,
        urgency: Urgency,
    ) -> std::result::Result<Option<audio::Entry>, String> {
        let cache = audio::cache();
        if let Some(e) = cache.lookup(video_id) {
            return Ok(Some(e));
        }
        let lock = cache.fetch_lock(video_id);
        let _fetching = lock.lock().await;
        if let Some(e) = cache.lookup(video_id) {
            return Ok(Some(e));
        }
        if !budget::BUDGET.acquire(urgency, budget::BACKGROUND_MAX_WAIT).await {
            tracing::debug!("no request budget to fetch {video_id} now");
            return Ok(None);
        }
        std::fs::create_dir_all(cache.dir()).map_err(|e| format!("{}: {e}", cache.dir().display()))?;
        let mut last_err = String::from("no URL");
        for attempt in 0..4 {
            let resolved = if attempt < 2 {
                self.ytdlp.resolve_reserved(video_id).await?
            } else {
                if attempt == 2 {
                    self.ytdlp.forget(video_id);
                }
                self.ytdlp.resolve(video_id).await?
            };
            let (Some(name), Some(len)) = (audio::file_name(video_id, &resolved.facts), resolved.facts.clen)
            else {
                tracing::info!("{video_id}: no fetchable audio format ({:?})", resolved.facts.itag);
                return Ok(None);
            };
            let url = if attempt % 2 == 1 {
                match ytdlp::fallback_url(&resolved.url) {
                    Some(u) => u,
                    None => continue,
                }
            } else {
                resolved.url.clone()
            };
            let part = cache.part_path(&name);
            let started = Instant::now();
            match audio::download(audio::http(), &url, &part, len).await {
                Ok(()) => {
                    let path = cache.commit(&name, len).map_err(|e| e.to_string())?;
                    tracing::debug!(
                        "fetched {video_id} (itag {:?}, {len} B) in {:.1}s, attempt {}",
                        resolved.facts.itag,
                        started.elapsed().as_secs_f32(),
                        attempt + 1
                    );
                    return Ok(Some(audio::Entry { path, file: resolved.facts.file_id() }));
                }
                Err(e) => {
                    tracing::warn!("fetching {video_id} failed (attempt {}): {e}", attempt + 1);
                    let _ = std::fs::remove_file(&part);
                    last_err = e;
                }
            }
        }
        Err(format!("could not fetch the audio: {last_err}"))
    }

    fn known(&self) -> std::sync::MutexGuard<'_, favorites::Known> {
        self.known.lock().unwrap_or_else(|e| e.into_inner())
    }

    // One argument per field that ytmapi-rs's various song structs share.
    #[allow(clippy::too_many_arguments)]
    fn song(
        &self,
        video_id: &VideoID<'_>,
        title: &str,
        artists: Vec<ArtistRef>,
        album: Option<&ParsedSongAlbum>,
        duration: &str,
        thumbnails: &[Thumbnail],
        like: Option<&LikeStatus>,
        explicit: &Explicit,
    ) -> Song {
        Song {
            mbz: Default::default(),
            extra: Default::default(),
            id: video_id.get_raw().to_string(),
            server_id: self.server_id.clone(),
            source: SourceKind::YouTubeMusic,
            title: title.to_string(),
            album_artists: artists.clone(),
            artists,
            album: album.map(|a| a.name.clone()),
            album_id: album.map(|a| a.id.get_raw().to_string()),
            image: thumb(thumbnails),
            duration: parse_duration(duration),
            track_number: None,
            disc_number: None,
            year: None,
            genres: vec![],
            codec: None,
            bit_rate: None,
            sample_rate: None,
            bit_depth: None,
            bpm: None,
            favorite: self.known().state(
                ItemKind::Song,
                video_id.get_raw(),
                like.map(|l| matches!(l, LikeStatus::Liked)),
            ),
            rating: None,
            play_count: None,
            gain: GainInfo::default(),
            explicit: matches!(explicit, Explicit::IsExplicit),
            path: None,
            size: None,
            suffix: None,
            channels: None,
            created: None,
            comment: None,
        }
    }

    /// The song radio of `song` with the official audio where YouTube pairs a video with its song:
    /// a music video as the seed is replaced by its song first (a video's radio is made of videos),
    /// and every video entry that has a song version becomes that song (with its album).
    async fn song_radio(&self, song: &Song, count: usize) -> Result<Vec<Song>> {
        let mut seed = song.id.clone();
        if song.album.is_none() {
            let q = library::RawPost::new(
                "next",
                serde_json::json!({"videoId": seed, "isAudioOnly": true, "enablePersistentPlaylistPanel": true}),
            );
            if let Ok(json) = self.raw(&q).await
                && let Some(first) = library::radio_entries(&json).into_iter().next()
                && first.video_id != seed
            {
                tracing::debug!("song radio: {} is a video, starting from its song {}", seed, first.video_id);
                seed = first.video_id;
            }
        }
        if seed == song.id && song.album.is_none() {
            // A video YouTube pairs with no song (its radio would be videos too): find the song.
            for text in listen_core::substitute::queries(song) {
                let Ok(found) = self.search(&text, 10).await else { break };
                if let Some(s) = listen_core::substitute::song_of_video(song, &found.songs) {
                    tracing::debug!("song radio: {} is a video, its song is {} ({})", seed, s.id, s.title);
                    seed = s.id.clone();
                    break;
                }
            }
        }
        let q = library::RawPost::new(
            "next",
            serde_json::json!({
                "videoId": seed,
                "playlistId": format!("RDAMVM{seed}"),
                "isAudioOnly": true,
                "enablePersistentPlaylistPanel": true,
                "tunerSettingValue": "AUTOMIX_SETTING_NORMAL",
            }),
        );
        let json = self.raw(&q).await?;
        let mut seen = std::collections::HashSet::new();
        let mut entries: Vec<library::RadioEntry> = library::radio_entries(&json)
            .into_iter()
            .filter(|e| e.video_id != song.id && e.video_id != seed && seen.insert(e.video_id.clone()))
            .collect();
        // Songs first, then official videos; uploads (covers, fancams, clips) only when the radio
        // has too few of the others. A video-only seed (no song version) gets a video radio.
        entries.sort_by_key(|e| e.kind);
        let proper = entries.iter().filter(|e| e.kind < 2).count();
        if proper >= count.min(10) {
            entries.retain(|e| e.kind < 2);
        }
        Ok(entries.into_iter().take(count).map(|e| self.radio_song(e)).collect())
    }

    fn radio_song(&self, e: library::RadioEntry) -> Song {
        let artists: Vec<ArtistRef> =
            e.artists.into_iter().map(|(name, id)| ArtistRef { id, name }).collect();
        let favorite = self.known().state(ItemKind::Song, &e.video_id, None);
        Song {
            mbz: Default::default(),
            extra: Default::default(),
            id: e.video_id,
            server_id: self.server_id.clone(),
            source: SourceKind::YouTubeMusic,
            title: e.title,
            album_artists: artists.clone(),
            artists,
            album: e.album.as_ref().map(|a| a.0.clone()),
            album_id: e.album.map(|a| a.1),
            image: thumb(&e.thumbnails),
            duration: parse_duration(&e.length),
            track_number: None,
            disc_number: None,
            year: None,
            genres: vec![],
            codec: None,
            bit_rate: None,
            sample_rate: None,
            bit_depth: None,
            bpm: None,
            favorite,
            rating: None,
            play_count: None,
            gain: GainInfo::default(),
            explicit: false,
            path: None,
            size: None,
            suffix: None,
            channels: None,
            created: None,
            comment: None,
        }
    }

    /// Drops the cached library (songs, albums, complete and partial playlists
    /// and the open artist page): the next reads are one fresh burst.
    async fn forget_library(&self) {
        *self.songs.lock().await = None;
        *self.albums.lock().await = None;
        self.playlist_cache.lock().await.clear();
        self.playlist_partial.lock().await.clear();
        self.forget_artist_page();
    }

    /// Drops the cached artist page: the next open reads the page (and `subscribed`) again.
    fn forget_artist_page(&self) {
        *self.artist_page.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    async fn library_list(&self) -> Result<std::sync::Arc<clientside::SongList>> {
        if self.guest {
            return Ok(std::sync::Arc::new(clientside::SongList::new(vec![])));
        }
        let mut cache = self.songs.lock().await;
        if let Some(c) = cache.as_ref().filter(|c| c.at.elapsed() < LIBRARY_TTL) {
            return Ok(c.list.clone());
        }
        // YouTube Music's Library > Songs (liked songs are under Favorites = Liked Music).
        let items = self.browse_songs("FEmusic_liked_videos").await?;
        let list = std::sync::Arc::new(clientside::SongList::new(items));
        *cache = Some(CachedSongs { at: Instant::now(), list: list.clone() });
        Ok(list)
    }

    /// The library as plain songs, for the callers that do not query it (random play).
    async fn library_songs(&self) -> Result<Vec<Song>> {
        Ok(self.library_list().await?.songs().to_vec())
    }

    async fn library_albums(&self) -> Result<Vec<Album>> {
        if self.guest {
            return Ok(vec![]);
        }
        let cache = self.albums.lock().await;
        if let Some(c) = cache.as_ref().filter(|c| c.at.elapsed() < LIBRARY_TTL) {
            return Ok(c.items.clone());
        }
        // Library > Albums on YouTube Music, in its order (recently added first).
        let mut items = Vec::new();
        for item in self.browse_grid(LIBRARY_ALBUMS).await? {
            if let home::Item::Album { id, title, artists, year, thumbs } = item {
                let artists = artists.into_iter().map(|n| ArtistRef { id: n.id, name: n.name }).collect();
                let mut album = self.album_stub(&id, &title, artists, &year, &thumbs);
                album.favorite = self.known().state(ItemKind::Album, &id, Some(true));
                items.push(album);
            }
        }
        self.known().all_on(ItemKind::Album, items.iter().map(|a| a.id.as_str()));
        drop(cache);
        *self.albums.lock().await = Some(Cached { at: Instant::now(), items: items.clone() });
        Ok(items)
    }

    /// An album page and whether the album is saved to the library, from one answer. Asked again (twice)
    /// also when the page can't be read: YouTube sometimes answers with a different layout.
    async fn album_page(&self, id: &str) -> Result<(GetAlbum, bool)> {
        let query = GetAlbumQuery::new(AlbumID::from_raw(id.to_string()));
        let mut attempt = 0;
        loop {
            let read = token::GUEST
                .scope(self.guest, async {
                    let text = self.raw_json(&query).await?;
                    let saved = serde_json::from_str(&text).is_ok_and(|page| favorites::album_saved(&page));
                    ytmapi_rs::process_json::<GetAlbumQuery<'_>, token::CookieToken>(text, &query)
                        .map(|album| (album, saved && !self.guest))
                        .map_err(source_err)
                })
                .await;
            match read {
                Err(e) if attempt < 2 && worth_another_try(&e) => {
                    attempt += 1;
                    tracing::debug!("retrying after: {e}");
                    tokio::time::sleep(Duration::from_millis(400 * attempt)).await;
                }
                other => return other,
            }
        }
    }

    /// The artist page (cached for a minute, so opening an artist is one request).
    async fn artist_data(&self, id: &str) -> Result<std::sync::Arc<artist::ArtistData>> {
        {
            let cache = self.artist_page.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((cached, at, page)) = cache.as_ref()
                && cached == id
                && at.elapsed() < Duration::from_secs(60)
            {
                return Ok(page.clone());
            }
        }
        let page = load_artist(
            || async {
                let query = GetArtistQuery::new(ArtistChannelID::from_raw(id.to_string()));
                let page = self.parse(self.raw_json(&query).await?, &query)?;
                Ok(artist::ArtistData::from(&page))
            },
            || async { artist::parse(&self.raw_browse(id).await?).map_err(SourceError::Other) },
        )
        .await
        .inspect_err(|e| tracing::warn!("artist page {id}: {e}"))?;
        let page = std::sync::Arc::new(page);
        *self.artist_page.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((id.to_string(), std::time::Instant::now(), page.clone()));
        Ok(page)
    }

    fn album_stub(
        &self,
        id: &str,
        name: &str,
        artists: Vec<ArtistRef>,
        year_s: &str,
        thumbs: &[Thumbnail],
    ) -> Album {
        Album {
            release_types: Vec::new(),
            id: id.to_string(),
            server_id: self.server_id.clone(),
            source: SourceKind::YouTubeMusic,
            name: name.to_string(),
            album_artists: artists,
            image: thumb(thumbs),
            year: year(year_s),
            release_type: None,
            genres: vec![],
            song_count: None,
            duration: Duration::ZERO,
            favorite: self.known().state(ItemKind::Album, id, None),
            rating: None,
            play_count: None,
            songs: vec![],
            info: Default::default(),
        }
    }

    /// Albums of recently played songs, most recent first.
    async fn recent_albums(&self) -> Result<Vec<Album>> {
        if self.guest {
            return Ok(vec![]);
        }
        let history = self.query(&GetHistoryQuery).await?;
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for item in history.iter().flat_map(|p| &p.items) {
            if let ytmapi_rs::parse::HistoryItem::Song(s) = item
                && seen.insert(s.album.id.get_raw().to_string())
            {
                out.push(self.album_stub(
                    s.album.id.get_raw(),
                    &s.album.name,
                    artist_refs(&s.artists),
                    "",
                    &s.thumbnails,
                ));
            }
        }
        Ok(out)
    }

    fn page<T: Clone>(items: &[T], start: usize, limit: usize) -> Page<T> {
        let limit = if limit == 0 { 100 } else { limit };
        Page {
            items: items.iter().skip(start).take(limit).cloned().collect(),
            start_index: start,
            total: Some(items.len()),
        }
    }
}

/// What a YouTube Music connection supports: a guest only browses and plays; an account also edits
/// playlists (add, create, rename, delete, remove and move songs), likes and scrobbles.
pub fn capabilities(guest: bool) -> Capabilities {
    let base = Capabilities::SIMILAR_SONGS
        | Capabilities::RADIO
        | Capabilities::LYRICS
        | Capabilities::ARTIST_INFO
        | Capabilities::ITEM_DETAILS;
    if guest {
        base
    } else {
        base | Capabilities::PLAYLIST_RECOMMENDATIONS
            | Capabilities::PLAYLIST_EDIT
            | Capabilities::PLAYLIST_RENAME
            | Capabilities::PLAYLIST_REMOVE
            | Capabilities::PLAYLIST_REORDER
            | Capabilities::PLAYLIST_UPDATE
            | Capabilities::FAVORITE_ITEMS
            | Capabilities::SCROBBLE
    }
}

#[async_trait]
impl MusicSource for YouTubeMusic {
    fn kind(&self) -> SourceKind {
        SourceKind::YouTubeMusic
    }

    async fn refresh(&self) {
        self.forget_library().await;
    }

    fn capabilities(&self) -> Capabilities {
        capabilities(self.guest)
    }

    async fn ping(&self) -> Result<()> {
        if self.guest {
            return self.query(&SearchQuery::<FilteredSearch<SongsFilter>>::from("music")).await.map(|_| ());
        }
        let q = home::BrowseQuery { browse_id: Some(LIBRARY_PLAYLISTS.to_string()), continuation: None };
        // Through raw_json: stale cookies get a 2xx answer too, YouTube's signed-out page.
        self.raw_json(&q).await.map(|_| ())
    }

    fn album_sorts(&self) -> &'static [listen_source::SortOption<AlbumSort>] {
        listen_source::sorting::LIBRARY_ALBUMS
    }

    fn song_sorts(&self) -> &'static [listen_source::SortOption<listen_source::SongSort>] {
        listen_source::sorting::LIBRARY_SONGS
    }

    fn artist_sorts(&self) -> &'static [listen_source::SortOption<listen_source::ArtistSort>] {
        listen_source::sorting::LIBRARY_ARTISTS
    }

    // Library albums carry no likes, genres or artist ids: only the year range filters
    // (recently played albums take their year from the library, see `fill_years`).
    fn album_filters(&self) -> listen_source::QueryFilters {
        listen_source::QueryFilters::YEAR_RANGE
    }

    fn song_filters(&self) -> listen_source::QueryFilters {
        listen_source::QueryFilters::FAVORITE
    }

    fn artist_filters(&self) -> listen_source::QueryFilters {
        listen_source::QueryFilters::empty()
    }

    async fn albums(&self, q: &AlbumQuery) -> Result<Page<Album>> {
        // Search, sort and filters work on the library (Library > Albums), like the list pages
        // of the other sources; the catalogue search is the search page.
        let items = match q.sort {
            AlbumSort::RecentlyPlayed => {
                let mut recent = self.recent_albums().await?;
                // History entries carry no year: a year range would drop every one of them.
                if q.year_min.is_some() || q.year_max.is_some() {
                    match self.library_albums().await {
                        Ok(library) => fill_years(&mut recent, &library),
                        Err(e) => tracing::warn!("recently played albums: no years from the library: {e}"),
                    }
                }
                recent
            }
            _ => self.library_albums().await?,
        };
        let items = query::albums_in(items, q);
        Ok(Self::page(&items, q.start, q.limit))
    }

    async fn album(&self, id: &str) -> Result<Album> {
        let (a, saved) = self.album_page(id).await?;
        let artists = artist_refs(&a.artists);
        let album_ref = ParsedSongAlbum { name: a.title.clone(), id: AlbumID::from_raw(id.to_string()) };
        let songs: Vec<Song> = a
            .tracks
            .iter()
            .map(|t| {
                let mut s = self.song(
                    &t.video_id,
                    &t.title,
                    artists.clone(),
                    Some(&album_ref),
                    &t.duration,
                    &a.thumbnails,
                    Some(&t.like_status),
                    &t.explicit,
                );
                s.track_number = Some(t.track_no as u32);
                s.year = year(&a.year);
                s
            })
            .collect();
        let mut album = self.album_stub(id, &a.title, artists, &a.year, &a.thumbnails);
        album.favorite = self.known().state(ItemKind::Album, id, Some(saved));
        album.duration = songs.iter().map(|s| s.duration).sum();
        album.song_count = Some(songs.len() as u32);
        album.release_type = Some(format!("{:?}", a.category));
        album.info.comment = a.description.clone().filter(|d| !d.trim().is_empty());
        album.info.release_date = year(&a.year).map(|y| y.to_string());
        album.songs = songs;
        Ok(album)
    }

    async fn artists(&self, q: &ListQuery) -> Result<Page<Artist>> {
        if self.guest {
            return Ok(Self::page(&[], 0, 0));
        }
        // The artists you subscribed to (Library > Artists > Subscriptions),
        // music artist channels only.
        let mut found = Vec::new();
        let mut query = library::RawPost::new(
            "browse",
            serde_json::json!({"browseId": "FEmusic_library_corpus_artists"}),
        );
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let json = self.raw(&query).await?;
            let (page, next) = library::artist_page(&json);
            found.extend(page);
            match next {
                Some(c) if seen.insert(c.token().to_string()) => query.continuation = Some(c),
                _ => break,
            }
        }
        self.known().all_on(ItemKind::Artist, found.iter().map(|a| a.id.as_str()));
        // Without page types (a layout change) keep everything rather than nothing.
        if found.iter().any(|a| a.artist) {
            found.retain(|a| a.artist);
        }
        let mut all: Vec<Artist> = found
            .into_iter()
            .map(|a| Artist {
                favorite: self.known().state(ItemKind::Artist, &a.id, Some(true)),
                id: a.id,
                server_id: self.server_id.clone(),
                source: SourceKind::YouTubeMusic,
                name: a.name,
                image: thumb(&a.thumbs),
                album_count: None,
                song_count: None,
                rating: None,
                biography: None,
                similar: vec![],
            })
            .collect();
        let needle = q.search.as_deref().unwrap_or("").to_lowercase();
        all.retain(|a| needle.is_empty() || a.name.to_lowercase().contains(&needle));
        all.sort_by_key(|a| a.name.to_lowercase());
        Ok(Self::page(&all, q.start, q.limit))
    }

    async fn home(&self) -> Result<Vec<HomeShelf>> {
        // The first answer after a connect sometimes arrives without shelves (an older layout or
        // the signed-out page), which parses to an empty feed: ask once more instead of leaving
        // the page empty.
        let mut shelves = Vec::new();
        for attempt in 1..=2 {
            if attempt > 1 {
                tokio::time::sleep(Duration::from_millis(800)).await;
            }
            shelves = self.home_pages().await?;
            if !shelves.is_empty() {
                return Ok(shelves);
            }
            tracing::info!("home feed: no shelves in the answer (attempt {attempt})");
        }
        Ok(shelves)
    }

    async fn artist(&self, id: &str) -> Result<Artist> {
        let a = self.artist_data(id).await?;
        Ok(Artist {
            id: id.to_string(),
            server_id: self.server_id.clone(),
            source: SourceKind::YouTubeMusic,
            name: a.name.clone(),
            image: thumb(&a.thumbnails),
            album_count: Some(a.albums.len() as u32).filter(|n| *n > 0),
            song_count: None,
            favorite: self.known().state(ItemKind::Artist, id, Some(a.subscribed)),
            rating: None,
            biography: a.description.clone(),
            similar: a.related.iter().map(|s| ArtistRef { id: s.id.clone(), name: s.name.clone() }).collect(),
        })
    }

    async fn artist_info(&self, id: &str) -> Result<listen_source::ArtistInfo> {
        let a = self.artist_data(id).await?;
        let related: Vec<(ArtistRef, String)> = a
            .related
            .iter()
            .filter_map(|s| {
                let id = s.id.clone()?;
                Some((ArtistRef { id: Some(id.clone()), name: s.name.clone() }, id))
            })
            .collect();
        Ok(listen_source::ArtistInfo {
            biography: a.description.clone().filter(|b| !b.trim().is_empty()),
            similar: related.iter().map(|(r, _)| r.clone()).collect(),
            // The related shelf has no pictures; the cards show the placeholder.
            similar_artists: related
                .into_iter()
                .map(|(r, id)| Artist {
                    favorite: self.known().state(ItemKind::Artist, &id, None),
                    id,
                    server_id: self.server_id.clone(),
                    source: SourceKind::YouTubeMusic,
                    name: r.name,
                    image: None,
                    album_count: None,
                    song_count: None,
                    biography: None,
                    similar: vec![],
                    rating: None,
                })
                .collect(),
            ..Default::default()
        })
    }

    /// The music videos on the artist's page, as songs (their video ids play like any song).
    async fn artist_videos(&self, artist: &Artist) -> Result<Vec<Song>> {
        let a = self.artist_data(&artist.id).await?;
        Ok(a.videos
            .iter()
            .map(|v| {
                self.song(
                    &VideoID::from_raw(v.video_id.clone()),
                    &v.title,
                    vec![ArtistRef { id: Some(artist.id.clone()), name: v.channel.clone() }],
                    None,
                    &v.length,
                    &v.thumbs,
                    None,
                    &Explicit::NotExplicit,
                )
            })
            .collect())
    }

    async fn artist_songs(&self, artist: &Artist) -> Result<Vec<Song>> {
        // The artist page's top songs: every album would cost a request each, and YouTube limits those.
        self.top_songs(artist, 100).await
    }

    async fn artist_albums(&self, id: &str) -> Result<Vec<Album>> {
        let a = self.artist_data(id).await?;
        let artists = vec![ArtistRef { id: Some(id.to_string()), name: a.name.clone() }];
        let mut out = Vec::new();
        for (group, kind) in [(&a.albums, "album"), (&a.singles, "single")] {
            for r in group {
                let mut album = self.album_stub(&r.id, &r.title, artists.clone(), &r.year, &r.thumbs);
                album.release_type = Some(kind.into());
                out.push(album);
            }
        }
        Ok(out)
    }

    async fn top_songs(&self, artist: &Artist, count: usize) -> Result<Vec<Song>> {
        let a = self.artist_data(&artist.id).await?;
        Ok(a.songs
            .iter()
            .take(count)
            .map(|s| {
                let album = s.album.as_ref().and_then(|al| {
                    Some(ParsedSongAlbum { name: al.name.clone(), id: AlbumID::from_raw(al.id.clone()?) })
                });
                let artists =
                    s.artists.iter().map(|a| ArtistRef { id: a.id.clone(), name: a.name.clone() }).collect();
                let like = s.liked.map(|l| if l { LikeStatus::Liked } else { LikeStatus::Indifferent });
                let explicit = if s.explicit { Explicit::IsExplicit } else { Explicit::NotExplicit };
                let mut song = self.song(
                    &VideoID::from_raw(s.video_id.clone()),
                    &s.title,
                    artists,
                    album.as_ref(),
                    "",
                    &[],
                    like.as_ref(),
                    &explicit,
                );
                song.image = artist.image.clone();
                song
            })
            .collect())
    }

    async fn songs(&self, q: &SongQuery) -> Result<Page<Song>> {
        // The liked playlist is fetched per page anyway, so a one-shot query is
        // cheaper than building and discarding a haystack per song.
        let items = match (q.favorite_filter(), self.guest) {
            (_, true) => query::songs_in(vec![], q),
            (Some(true), false) => {
                let liked = self.playlist_songs(LIKED_PLAYLIST).await?;
                query::songs_in(liked, q)
            }
            (_, false) => {
                let list = self.library_list().await?;
                query::songs_in_list(&list, q)
            }
        };
        Ok(Self::page(&items, q.start, q.limit))
    }

    async fn random_songs(&self, count: usize, _genre: Option<&str>) -> Result<Vec<Song>> {
        let mut songs = self.library_songs().await?;
        songs.shuffle(&mut rand::rng());
        songs.truncate(count);
        Ok(songs)
    }

    async fn similar_songs(&self, song: &Song, count: usize) -> Result<Vec<Song>> {
        match self.song_radio(song, count).await {
            Ok(songs) if !songs.is_empty() => return Ok(songs),
            Ok(_) => tracing::debug!("song radio for {} was empty; using the watch playlist", song.id),
            Err(e) => tracing::debug!("song radio for {}: {e}; using the watch playlist", song.id),
        }
        let seed = VideoID::from_raw(song.id.clone());
        let radio = self.query(&GetWatchPlaylistQuery::new_from_video_id(seed)).await?;
        Ok(radio
            .iter()
            .filter(|t| t.video_id.get_raw() != song.id)
            .take(count)
            .map(|t| {
                self.song(
                    &t.video_id,
                    &t.title,
                    name_ref(&t.author),
                    None,
                    &t.duration,
                    &t.thumbnails,
                    None,
                    &Explicit::NotExplicit,
                )
            })
            .collect())
    }

    async fn search(&self, text: &str, limit: usize) -> Result<SearchResults> {
        let songs = SearchQuery::<FilteredSearch<SongsFilter>>::from(text);
        let albums = SearchQuery::<FilteredSearch<AlbumsFilter>>::from(text);
        let artists = SearchQuery::<FilteredSearch<ArtistsFilter>>::from(text);
        let playlists = SearchQuery::<FilteredSearch<PlaylistsFilter>>::from(text);
        let (songs, albums, artists, playlists) = tokio::join!(
            self.query(&songs),
            self.query(&albums),
            self.query(&artists),
            self.query(&playlists),
        );
        let songs = songs?;
        Ok(SearchResults {
            songs: songs
                .iter()
                .take(limit)
                .map(|s| {
                    self.song(
                        &s.video_id,
                        &s.title,
                        name_ref(&s.artist),
                        s.album.as_ref(),
                        &s.duration,
                        &s.thumbnails,
                        None,
                        &s.explicit,
                    )
                })
                .collect(),
            albums: albums
                .unwrap_or_default()
                .iter()
                .take(limit)
                .map(|a| {
                    self.album_stub(
                        a.album_id.get_raw(),
                        &a.title,
                        name_ref(&a.artist),
                        &a.year,
                        &a.thumbnails,
                    )
                })
                .collect(),
            artists: artists
                .unwrap_or_default()
                .iter()
                .take(limit)
                .map(|a| Artist {
                    id: a.browse_id.get_raw().to_string(),
                    server_id: self.server_id.clone(),
                    source: SourceKind::YouTubeMusic,
                    name: a.artist.clone(),
                    image: thumb(&a.thumbnails),
                    album_count: None,
                    song_count: None,
                    favorite: self.known().state(ItemKind::Artist, a.browse_id.get_raw(), None),
                    rating: None,
                    biography: None,
                    similar: vec![],
                })
                .collect(),
            playlists: playlists
                .unwrap_or_default()
                .iter()
                .take(limit)
                .filter_map(|p| {
                    use ytmapi_rs::parse::SearchResultPlaylist as P;
                    let (id, title, author, thumbs) = match p {
                        P::Featured(f) => (&f.playlist_id, &f.title, &f.author, &f.thumbnails),
                        P::Community(c) => (&c.playlist_id, &c.title, &c.author, &c.thumbnails),
                        _ => return None,
                    };
                    Some(self.playlist_stub(id.get_raw(), title, Some(author.clone()), thumbs, None))
                })
                .collect(),
        })
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        if self.guest {
            return Ok(vec![]);
        }
        let grid = self.browse_grid(LIBRARY_PLAYLISTS).await?;
        let mut out = vec![self.playlist_stub(LIKED_PLAYLIST, "Liked Music", None, &[], None)];
        out[0].editable = false;
        // Uploaded music shows as a list of its own, only if there is any.
        match self.browse_page(UPLOADS_PLAYLIST, self.next_load(), None).await {
            Ok((songs, _)) if !songs.is_empty() => {
                let mut uploads = self.playlist_stub(UPLOADS_PLAYLIST, "Uploads", None, &[], None);
                uploads.editable = false;
                out.push(uploads);
            }
            Ok(_) => tracing::info!("uploaded music: the library page has 0 songs, no Uploads entry"),
            Err(e) => tracing::warn!("uploaded music: {e}"),
        }
        for item in grid {
            let home::Item::Playlist { id, title, subtitle, thumbs } = item else { continue };
            // The grid's ids are browse ids ("VLPL…"); Liked Music is already first.
            let id = id.strip_prefix("VL").unwrap_or(&id);
            if id == "LM" {
                continue;
            }
            let (author, count) = playlist_subtitle(&subtitle);
            out.push(self.playlist_stub(id, &title, author, &thumbs, count));
        }
        Ok(out)
    }

    async fn playlist_songs(&self, id: &str) -> Result<Vec<Song>> {
        let browse_id = playlist_browse_id(id);
        if let Some(songs) = self.cached_playlist(&browse_id).await {
            return Ok(songs);
        }
        let songs = self.browse_songs(&browse_id).await?;
        self.note_liked_music(&browse_id, &songs);
        if self.cacheable(&browse_id) {
            self.playlist_cache
                .lock()
                .await
                .insert(browse_id, Cached { at: Instant::now(), items: songs.clone() });
        }
        Ok(songs)
    }

    async fn playlist_page(&self, id: &str, cursor: Option<&str>) -> Result<(Vec<Song>, Option<String>)> {
        let browse_id = playlist_browse_id(id);
        if cursor.is_none()
            && let Some(songs) = self.cached_playlist(&browse_id).await
        {
            return Ok((songs, None));
        }
        let (load, continuation) = match cursor.and_then(decode_cursor) {
            Some((load, continuation)) => (load, Some(continuation)),
            None => (self.next_load(), None),
        };
        let first = continuation.is_none();
        let (songs, next) = self.browse_page(&browse_id, load, continuation).await?;
        let mut partial = self.playlist_partial.lock().await;
        match partial.get_mut(&browse_id) {
            Some((of, so_far)) if *of == load => so_far.extend(songs.iter().cloned()),
            // A page of an older load that is late changes nothing.
            Some((of, _)) if !first || *of > load => {}
            None if !first => {}
            _ => {
                partial.insert(browse_id.clone(), (load, songs.clone()));
            }
        }
        if next.is_none() && partial.get(&browse_id).is_some_and(|(of, _)| *of == load) {
            // Complete: later opens (and Tracks/Favorites for Liked Music) use the cache.
            let (_, all) = partial.remove(&browse_id).unwrap_or_default();
            self.note_liked_music(&browse_id, &all);
            if self.cacheable(&browse_id) {
                self.playlist_cache.lock().await.insert(browse_id, Cached { at: Instant::now(), items: all });
            }
        }
        Ok((songs, next.map(|n| encode_cursor(load, &n))))
    }

    async fn add_to_playlist(&self, id: &str, songs: &[String]) -> Result<()> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        let raw = id.strip_prefix("VL").unwrap_or(id);
        let actions: Vec<serde_json::Value> = songs
            .iter()
            .map(|v| serde_json::json!({"action": "ACTION_ADD_VIDEO", "addedVideoId": v}))
            .collect();
        self.forget_playlist(&playlist_browse_id(id)).await;
        let q = library::RawPost::new(
            "browse/edit_playlist",
            serde_json::json!({"playlistId": raw, "actions": actions}),
        );
        match library::edit_failure(&self.raw(&q).await?) {
            None => Ok(()),
            Some(why) => Err(SourceError::Other(why)),
        }
    }

    async fn rename_playlist(&self, id: &str, name: &str) -> Result<()> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        let title = library::strip_angle_brackets(name);
        let raw = id.strip_prefix("VL").unwrap_or(id);
        let q = library::RawPost::new(
            "browse/edit_playlist",
            serde_json::json!({"playlistId": raw, "actions": [{"action": "ACTION_SET_PLAYLIST_NAME", "playlistName": title}]}),
        );
        match library::edit_failure(&self.raw(&q).await?) {
            None => Ok(()),
            Some(why) => Err(SourceError::Other(why)),
        }
    }

    async fn delete_playlist(&self, id: &str) -> Result<()> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        let raw = id.strip_prefix("VL").unwrap_or(id);
        self.forget_playlist(&playlist_browse_id(id)).await;
        let q = library::RawPost::new("playlist/delete", serde_json::json!({"playlistId": raw}));
        match library::delete_failure(&self.raw(&q).await?) {
            None => Ok(()),
            Some(why) => Err(SourceError::Other(why)),
        }
    }

    async fn create_playlist(&self, name: &str, songs: &[String]) -> Result<Playlist> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        self.create_playlist_full(
            &listen_source::NewPlaylist { name: name.into(), ..Default::default() },
            songs,
        )
        .await
    }

    async fn create_playlist_full(
        &self,
        new: &listen_source::NewPlaylist,
        songs: &[String],
    ) -> Result<Playlist> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        let q = library::RawPost::new(
            "playlist/create",
            library::create_body(&new.name, &new.comment, new.public, songs),
        );
        let json = self.raw(&q).await?;
        let id = json
            .get("playlistId")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| SourceError::Other("YouTube Music did not create the playlist".into()))?;
        let mut created = self.playlist_stub(
            id,
            &library::strip_angle_brackets(&new.name),
            None,
            &[],
            Some(songs.len() as u32),
        );
        created.description = Some(new.comment.clone()).filter(|c| !c.trim().is_empty());
        created.public = new.public;
        Ok(created)
    }

    async fn remove_from_playlist(&self, id: &str, indices: &[usize]) -> Result<()> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        let Some(need) = indices.iter().max().map(|m| m + 1) else { return Ok(()) };
        let entries = self.entries_of(id, need).await?;
        self.remove_entries(id, &entries, indices).await
    }

    async fn remove_playlist_entries(
        &self,
        id: &str,
        seen: PlaylistView<'_>,
        indices: &[usize],
    ) -> Result<Vec<usize>> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        let locate = |now: &[&str], seen: PlaylistView<'_>| listen_source::locate_entries(now, seen, indices);
        let (known, at) = self.locate_in(id, seen, locate).await?;
        if !at.is_empty() {
            self.remove_entries(id, &known.list, &at).await?;
        }
        Ok(at)
    }

    async fn move_in_playlist(&self, id: &str, from: usize, to: usize) -> Result<()> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        if from == to {
            return Ok(());
        }
        let browse_id = playlist_browse_id(id);
        let mut known = self.known_playlist(&browse_id);
        if !known.shows_move(from, to) {
            self.browse_songs(&browse_id).await?;
            known = self.known_playlist(&browse_id);
        }
        if from.max(to) >= known.list.len() {
            return Err(listen_source::playlist_changed());
        }
        self.move_entry(id, &mut known.list, from, to).await
    }

    async fn move_playlist_entry(
        &self,
        id: &str,
        seen: PlaylistView<'_>,
        from: usize,
        to: usize,
    ) -> Result<(usize, usize)> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        let locate = |now: &[&str], seen: PlaylistView<'_>| listen_source::locate_move(now, seen, from, to);
        let (mut known, mut at) = self.locate_in(id, seen, locate).await?;
        if !known.shows_move(at.0, at.1) {
            // The last row of a view that still loads: what follows it is needed. The two entries keep
            // their ids in the whole list.
            let browse_id = playlist_browse_id(id);
            self.browse_songs(&browse_id).await?;
            let whole = self.known_playlist(&browse_id);
            let find = |i: usize| {
                let set = known.list.get(i)?.set_video_id.as_deref()?;
                whole.list.iter().position(|e| e.set_video_id.as_deref() == Some(set))
            };
            at = find(from)
                .zip(find(to))
                .filter(|_| whole.complete)
                .map(|(entry, other)| (entry, listen_source::place_beside(entry, other, to > from)))
                .ok_or_else(listen_source::playlist_changed)?;
            known = whole;
        }
        if at.0 != at.1 {
            self.move_entry(id, &mut known.list, at.0, at.1).await?;
        }
        Ok(at)
    }

    async fn set_playlist_entries_order(
        &self,
        id: &str,
        seen: PlaylistView<'_>,
        order: &[usize],
    ) -> Result<()> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        if seen.more.is_some() {
            return Err(listen_source::playlist_changed());
        }
        let locate = |now: &[&str], seen: PlaylistView<'_>| listen_source::locate_order(now, seen, order);
        let (mut known, order) = self.locate_in(id, seen, locate).await?;
        for (from, to) in listen_source::reorder_moves(&order) {
            self.move_entry(id, &mut known.list, from, to).await?;
        }
        Ok(())
    }

    async fn update_playlist(&self, id: &str, update: &listen_source::PlaylistUpdate) -> Result<()> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        let actions =
            library::metadata_actions(update.name.as_deref(), update.comment.as_deref(), update.public);
        if actions.is_empty() {
            return Ok(());
        }
        self.forget_cache(&playlist_browse_id(id)).await;
        self.edit_playlist(id, actions).await
    }

    async fn playlists_for_adding(&self, songs: &[String]) -> Result<Vec<Playlist>> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        // What YouTube Music's own "Save to playlist" offers: the playlists you can edit.
        // YouTube sometimes answers with an empty or different page, so an empty
        // answer is asked again before falling back to the library.
        let ids: Vec<&String> = songs.iter().take(1).collect();
        for attempt in 0..if ids.is_empty() { 0 } else { 2 } {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            let q = library::RawPost::new(
                "playlist/get_add_to_playlist",
                serde_json::json!({"videoIds": ids, "excludeWatchLater": true}),
            );
            match self.raw(&q).await.map(|json| library::add_options(&json)) {
                Ok(options) if !options.is_empty() => {
                    return Ok(options
                        .into_iter()
                        .map(|o| {
                            let mut p = self.playlist_stub(&o.id, &o.title, None, &[], None);
                            // Already holds the song: shown, but not offered again.
                            p.editable = !o.contains;
                            p
                        })
                        .collect());
                }
                Ok(_) => tracing::warn!("save-to-playlist list was empty (attempt {})", attempt + 1),
                Err(e) if !worth_another_try(&e) => return Err(e),
                Err(e) => tracing::warn!("save-to-playlist list: {e} (attempt {})", attempt + 1),
            }
        }
        // The library page can also come back in a layout ytmapi-rs reads as
        // "no playlists" (only Liked Music, which isn't offered): ask again.
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(400 * attempt)).await;
            }
            let list: Vec<_> = self.playlists().await?.into_iter().filter(|p| p.editable).collect();
            if !list.is_empty() {
                return Ok(list);
            }
            tracing::warn!("library playlists came back empty (attempt {})", attempt + 1);
        }
        // Never a silent "no playlists": a new one can still be created by name.
        Err(SourceError::Other("YouTube Music sent no playlists. Try again.".into()))
    }

    fn share_url(&self, song: &Song) -> Option<String> {
        Some(format!("https://music.youtube.com/watch?v={}", song.id))
    }

    /// YouTube Music has no file facts: the modal shows the model's fields
    /// and, from here, the link to the item.
    async fn item_details(&self, kind: ItemKind, id: &str) -> Result<listen_source::ItemDetails> {
        let link = match kind {
            ItemKind::Song => format!("https://music.youtube.com/watch?v={id}"),
            ItemKind::Album => format!("https://music.youtube.com/browse/{id}"),
            ItemKind::Artist => format!("https://music.youtube.com/channel/{id}"),
        };
        Ok(listen_source::ItemDetails {
            tags: vec![("YouTube Music link".into(), link)],
            ..Default::default()
        })
    }

    async fn set_favorite(&self, song_ids: &[String], favorite: bool) -> Result<()> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        let status = if favorite { LikeStatus::Liked } else { LikeStatus::Indifferent };
        // Liked Music and the Tracks list change.
        self.forget_playlist(LIKED_PLAYLIST).await;
        *self.songs.lock().await = None;
        for id in song_ids {
            self.query(&RateSongQuery::new(VideoID::from_raw(id.clone()), status.clone())).await?;
            self.known().changed(ItemKind::Song, id, favorite);
        }
        Ok(())
    }

    async fn set_disliked(&self, song_ids: &[String], disliked: bool) -> Result<()> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        let status = if disliked { LikeStatus::Disliked } else { LikeStatus::Indifferent };
        // A liked song that gets disliked leaves Liked Music.
        self.forget_playlist(LIKED_PLAYLIST).await;
        *self.songs.lock().await = None;
        for id in song_ids {
            self.query(&RateSongQuery::new(VideoID::from_raw(id.clone()), status.clone())).await?;
            self.known().changed(ItemKind::Song, id, false);
        }
        Ok(())
    }

    /// Songs are liked; albums are saved to the library (their audio playlist
    /// is liked); artists are subscribed to.
    async fn set_favorite_items(&self, kind: ItemKind, ids: &[String], favorite: bool) -> Result<()> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        match kind {
            ItemKind::Song => self.set_favorite(ids, favorite).await,
            ItemKind::Album => {
                for id in ids {
                    let (album, _) = self.album_page(id).await?;
                    let playlist = album
                        .audio_playlist_id
                        .as_ref()
                        .ok_or_else(|| SourceError::Other("this album has no library playlist".into()))?;
                    self.query(&favorites::album_library(playlist.get_raw(), favorite)).await?;
                    self.known().changed(ItemKind::Album, id, favorite);
                    *self.albums.lock().await = None;
                }
                Ok(())
            }
            ItemKind::Artist => {
                let sent: Result<()> = async {
                    if favorite {
                        for id in ids {
                            self.query(&favorites::subscribe(id)).await?;
                            self.known().changed(ItemKind::Artist, id, true);
                        }
                    } else {
                        self.query(&favorites::unsubscribe(ids)).await?;
                        ids.iter().for_each(|id| self.known().changed(ItemKind::Artist, id, false));
                    }
                    Ok(())
                }
                .await;
                // The cached artist page holds `subscribed`: forget it even after a partial failure,
                // so reopening the artist shows YouTube's state, not the one before the change.
                self.forget_artist_page();
                sent
            }
        }
    }

    /// The albums saved to the library.
    async fn favorite_albums(&self) -> Result<Vec<Album>> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        self.library_albums().await
    }

    /// The artists subscribed to.
    async fn favorite_artists(&self) -> Result<Vec<Artist>> {
        if self.guest {
            return Err(SourceError::Unsupported);
        }
        Ok(self.artists(&ListQuery { search: None, start: 0, limit: usize::MAX }).await?.items)
    }

    async fn scrobble(&self, song: &Song, event: ScrobbleEvent) -> Result<()> {
        // Report plays so YouTube Music history and recommendations stay current.
        if event == ScrobbleEvent::NowPlaying && !self.guest {
            let id = VideoID::from_raw(song.id.clone());
            let url = self.query(&GetSongTrackingUrlQuery::new(id).map_err(source_err)?).await?;
            self.query(&AddHistoryItemQuery::new(url)).await?;
        }
        Ok(())
    }

    fn forget_stream(&self, song: &Song) {
        self.ytdlp.forget(&song.id);
        // If it was the local copy that failed, the next try streams.
        audio::cache().remove(&song.id);
    }

    fn alternate_url(&self, url: &str) -> Option<String> {
        ytdlp::fallback_url(url)
    }

    async fn stream(&self, song: &Song) -> Result<StreamSource> {
        // The local copy is the exact audio that was analysed, seeks are
        // instant and no edge node can refuse it.
        if let Some(path) = audio::cached(&song.id) {
            return Ok(StreamSource::direct(path.to_string_lossy()));
        }
        let quality = StreamQuality::from_u8(self.quality.load(std::sync::atomic::Ordering::Relaxed));
        let r = self.ytdlp.resolve_quality(&song.id, quality).await.map_err(|e| {
            if ytdlp::is_network_error(&e) { SourceError::Network(e) } else { SourceError::Other(e) }
        })?;
        Ok(StreamSource { url: r.url, headers: Default::default(), expires_at: r.expires_at })
    }

    fn set_stream_quality(&self, quality: StreamQuality) {
        self.quality.store(quality.to_u8(), std::sync::atomic::Ordering::Relaxed);
    }

    async fn local_copy(&self, song: &Song) -> Result<Option<std::path::PathBuf>> {
        // The app downloads one song at a time with a pause in between (no bursts).
        let entry = self.fetch_audio(&song.id, Urgency::Now).await.map_err(SourceError::Network)?;
        Ok(entry.map(|e| e.path))
    }

    async fn video_stream(&self, song: &Song) -> Result<Option<StreamSource>> {
        if self.guest {
            return Ok(None);
        }
        // An art track's own video is only the cover; its music video is the counterpart. A music
        // video plays itself (see `library::music_video_id`).
        let q = library::RawPost::new(
            "next",
            serde_json::json!({"videoId": song.id, "isAudioOnly": true, "enablePersistentPlaylistPanel": true}),
        );
        let json = self.raw(&q).await?;
        tracing::info!("video: {} is {:?}", song.id, library::video_type(&json));
        let Some(id) = library::music_video_id(&json, &song.id) else {
            return Ok(None);
        };
        tracing::info!("video: playing the music video {id}");
        let id = id.as_str();
        let url = self.ytdlp.resolve_video(id).await.map_err(SourceError::Other)?;
        Ok(Some(StreamSource { expires_at: ytdlp::expiry(&url), url, headers: Default::default() }))
    }

    fn analysable(&self) -> bool {
        true
    }

    fn pin_mix(&self, song: &Song, pinned: bool) {
        audio::cache().pin_count(&song.id, pinned);
    }

    /// Only a copy that is already in the audio cache (fetched for analysis, a
    /// DJ mix or offline): a waveform never causes a request.
    fn waveform_input(&self, song: &Song) -> Option<AudioInput> {
        audio::cached(&song.id).map(AudioInput::File)
    }

    async fn analysis_source(&self, song: &Song, urgency: Urgency) -> Result<Option<AnalysisSource>> {
        let entry = self.fetch_audio(&song.id, urgency).await.map_err(SourceError::Network)?;
        Ok(entry.map(|e| AnalysisSource { input: AudioInput::File(e.path), file: e.file }))
    }

    async fn mix_input(&self, song: &Song) -> Result<Option<AudioInput>> {
        match self.fetch_audio(&song.id, Urgency::Now).await {
            Ok(entry) => Ok(entry.map(|e| AudioInput::File(e.path))),
            Err(e) => {
                tracing::warn!("no local audio to mix “{}” [{}]: {e}", song.title, song.id);
                Ok(None)
            }
        }
    }

    fn image_url(&self, image: &ImageRef, size: u32) -> Option<String> {
        match image {
            ImageRef::Url(url) => Some(resize_thumbnail(url, size)),
            ImageRef::Id(_) => None,
        }
    }

    async fn lyrics(&self, song: &Song) -> Result<Option<Lyrics>> {
        let query = GetLyricsIDQuery::new(VideoID::from_raw(song.id.clone()));
        let Ok(id) = self.query(&query).await else { return Ok(None) };
        let Ok(l) = self.query(&GetLyricsQuery::new(id)).await else { return Ok(None) };
        Ok(Some(Lyrics {
            provider: l.source.clone(),
            synced: false,
            lines: l.lyrics.lines().map(|t| LyricLine::new(None, t)).collect(),
            matched: None,
        }))
    }
}

impl YouTubeMusic {
    /// A song row as a [`Song`]. `favorite` comes from the row's like button; rows without one
    /// (tiles) take what is known, and [`mark_liked_music`] marks every song of Liked Music.
    fn item_song(&self, item: home::Item) -> Option<Song> {
        let home::Item::Song { video_id, title, artists, album, thumbs, duration, liked, .. } = item else {
            return None;
        };
        let like = liked.map(|l| if l { LikeStatus::Liked } else { LikeStatus::Indifferent });
        let refs: Vec<ArtistRef> =
            artists.iter().map(|n| ArtistRef { id: n.id.clone(), name: n.name.clone() }).collect();
        let album = album.and_then(|a| Some(ParsedSongAlbum { name: a.name, id: AlbumID::from_raw(a.id?) }));
        Some(self.song(
            &VideoID::from_raw(video_id),
            &title,
            refs,
            album.as_ref(),
            &duration,
            &thumbs,
            like.as_ref(),
            &Explicit::NotExplicit,
        ))
    }

    async fn home_pages(&self) -> Result<Vec<HomeShelf>> {
        let mut shelves = Vec::new();
        let mut continuation = None;
        // The first response has ~6 shelves; two more pages cover the usual feed.
        for _ in 0..3 {
            let q = home::HomeQuery { continuation: continuation.take() };
            let raw = self.raw_json(&q).await?;
            let json: serde_json::Value =
                serde_json::from_str(&raw).map_err(|e| SourceError::Other(format!("home feed: {e}")))?;
            let (page, next) = home::parse(&json);
            shelves.extend(page.into_iter().map(|s| self.shelf(s)));
            match next {
                Some(n) => continuation = Some(n),
                None => break,
            }
        }
        Ok(shelves)
    }

    /// Raw InnerTube JSON for reading: asked again when YouTube breaks off a response.
    async fn raw_json<Q: Query<token::CookieToken>>(&self, q: &Q) -> Result<String> {
        self.send(q, 2).await
    }

    /// Runs a ytmapi-rs query and parses its answer.
    async fn query<Q: Query<token::CookieToken>>(&self, q: &Q) -> Result<Q::Output> {
        self.parse(self.send(q, 0).await?, q)
    }

    fn parse<Q: Query<token::CookieToken>>(&self, text: String, q: &Q) -> Result<Q::Output> {
        token::GUEST
            .sync_scope(self.guest, || ytmapi_rs::process_json::<Q, token::CookieToken>(text, q))
            .map_err(source_err)
    }

    /// One request to YouTube Music (a unit test answers it).
    async fn ask<Q: Query<token::CookieToken>>(&self, q: &Q) -> Result<String> {
        #[cfg(test)]
        if let Some(answer) = self.fake.lock().unwrap().pop_front() {
            return answer;
        }
        self.yt.raw_json_query::<Q>(q).await.map_err(source_err)
    }

    /// Every request goes through here. YouTube answers *signed out* once it has rotated the session
    /// cookie in the browser: the cookies are then read again and the request repeated once, because the
    /// page itself parses into an empty library rather than an error, and a like would be lost.
    /// `retries`: how often a request that failed on the way is repeated.
    async fn send<Q: Query<token::CookieToken>>(&self, q: &Q, retries: u64) -> Result<String> {
        let mut failed = 0;
        let mut refreshed = false;
        loop {
            let asked = Instant::now();
            match self.ask(q).await {
                Ok(text) if signed_in_answer(self.guest, &text) => {
                    if let Some(session) = &self.session {
                        session.clear_stale();
                    }
                    return Ok(text);
                }
                Ok(_) => {
                    let Some(session) = &self.session else {
                        return Err(SourceError::Auth("YouTube Music is signed out".into()));
                    };
                    tracing::warn!("YouTube Music answered signed out — reading the browser cookies again");
                    refreshed = !refreshed && session.renew(asked).await;
                    if !refreshed {
                        return Err(SourceError::Auth(
                            "YouTube Music is signed out, even after reading the browser cookies again"
                                .into(),
                        ));
                    }
                }
                Err(SourceError::Auth(e)) => return Err(SourceError::Auth(e)),
                Err(e) if ask_again(failed, retries, asked.elapsed()) => {
                    failed += 1;
                    tracing::debug!("retrying after: {e}");
                    tokio::time::sleep(Duration::from_millis(400 * failed)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Sends a raw InnerTube request and parses the answer.
    async fn raw(&self, q: &library::RawPost) -> Result<serde_json::Value> {
        let text = if q.only_reads() { self.raw_json(q).await? } else { self.send(q, 0).await? };
        serde_json::from_str(&text).map_err(|e| SourceError::Other(format!("{}: {e}", q.path)))
    }

    /// The raw browse response for `browse_id` (diagnostics).
    pub async fn raw_browse(&self, browse_id: &str) -> Result<serde_json::Value> {
        let q = home::BrowseQuery { browse_id: Some(browse_id.to_string()), continuation: None };
        let raw = self.raw_json(&q).await?;
        serde_json::from_str(&raw).map_err(|e| SourceError::Other(e.to_string()))
    }

    /// All items of a library grid (Library > Albums, > Playlists), page by page.
    /// Read with Listen's own parser: ytmapi-rs fails when the grid isn't the
    /// section list's first entry (an empty library, a wrapped grid).
    async fn browse_grid(&self, browse_id: &str) -> Result<Vec<home::Item>> {
        let mut items = Vec::new();
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let q = home::BrowseQuery { browse_id: Some(browse_id.to_string()), continuation: cursor.take() };
            let raw = self.raw_json(&q).await?;
            let json: serde_json::Value =
                serde_json::from_str(&raw).map_err(|e| SourceError::Other(format!("{browse_id}: {e}")))?;
            let (page, next) = home::grid_page(&json);
            if items.is_empty()
                && page.is_empty()
                && cursor.is_none()
                && next.is_none()
                && !empty_message(&json)
            {
                tracing::info!(
                    "{browse_id}: no albums or playlists found; response outline:\n{}",
                    home::outline(&json, 80)
                );
            }
            items.extend(page);
            match next {
                Some(c) if seen.insert(c.token().to_string()) => cursor = Some(c),
                _ => break,
            }
        }
        Ok(items)
    }

    /// All songs of a song list (library songs, a playlist), page by page.
    /// Unreadable entries are skipped rather than failing the list.
    async fn browse_songs(&self, browse_id: &str) -> Result<Vec<Song>> {
        let mut songs = Vec::new();
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        let load = self.next_load();
        for _ in 0..1000 {
            let (page, next) = self.browse_page(browse_id, load, cursor.take()).await?;
            songs.extend(page);
            match next {
                Some(c) if seen.insert(c.token().to_string()) => cursor = Some(c),
                _ => break,
            }
        }
        Ok(songs)
    }

    /// The number of a new load of a playlist (newer loads have higher ones).
    fn next_load(&self) -> u64 {
        self.loads.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }

    /// One page of a song list, as part of `load`.
    async fn browse_page(
        &self,
        browse_id: &str,
        load: u64,
        continuation: Option<home::Continuation>,
    ) -> Result<(Vec<Song>, Option<home::Continuation>)> {
        let first = continuation.is_none();
        let q = home::BrowseQuery { browse_id: Some(browse_id.to_string()), continuation };
        let raw = self.raw_json(&q).await?;
        let json: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| SourceError::Other(format!("{browse_id}: {e}")))?;
        let (page, next) = home::song_page(&json);
        self.note_entries(browse_id, load, first, &page, next.is_none());
        if page.is_empty() && browse_id == UPLOADS_PLAYLIST {
            let keys: Vec<&str> =
                json.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
            tracing::info!(
                "uploaded music: parser found no songs ({} B response, top-level keys {keys:?})",
                raw.len()
            );
        }
        let mut songs: Vec<Song> = page.into_iter().filter_map(|i| self.item_song(i)).collect();
        mark_liked_music(browse_id, &mut songs);
        if browse_id == LIKED_PLAYLIST {
            // A song unliked in Listen can still be listed for a while.
            let mut known = self.known();
            songs.iter_mut().for_each(|s| s.favorite = known.state(ItemKind::Song, &s.id, Some(true)));
        }
        Ok((songs, next))
    }

    /// Whether a playlist read now may be cached (not right after an edit).
    fn cacheable(&self, browse_id: &str) -> bool {
        self.edited
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(browse_id)
            .is_none_or(|at| at.elapsed() > EDIT_SETTLE)
    }

    /// A playlist read before, with the likes as they are now.
    async fn cached_playlist(&self, browse_id: &str) -> Option<Vec<Song>> {
        let cache = self.playlist_cache.lock().await;
        let mut songs = cache.get(browse_id).filter(|c| c.at.elapsed() < LIBRARY_TTL)?.items.clone();
        // Liked Music may leave a liked video out: a song nothing is known of stays as its page showed it.
        let known = self.known();
        songs.iter_mut().for_each(|s| s.favorite = known.get(ItemKind::Song, &s.id).unwrap_or(s.favorite));
        Some(songs)
    }

    /// `songs` is the whole list `browse_id`: for Liked Music that is every liked song.
    fn note_liked_music(&self, browse_id: &str, songs: &[Song]) {
        if browse_id == LIKED_PLAYLIST {
            self.known().all_on(ItemKind::Song, songs.iter().map(|s| s.id.as_str()));
        }
    }

    async fn forget_playlist(&self, browse_id: &str) {
        self.forget_cache(browse_id).await;
        self.playlist_items.lock().unwrap_or_else(|e| e.into_inner()).remove(browse_id);
    }

    /// The playlist was edited: its next read is not cached (the entries
    /// kept for editing are not touched).
    async fn forget_cache(&self, browse_id: &str) {
        self.edited.lock().unwrap_or_else(|e| e.into_inner()).insert(browse_id.to_string(), Instant::now());
        self.playlist_cache.lock().await.remove(browse_id);
    }

    /// Keeps the entry ids of a page of a playlist. The first page of a load starts the list again; the
    /// pages of an older one that is still under way are ignored from then on.
    fn note_entries(&self, browse_id: &str, load: u64, first: bool, page: &[home::Item], complete: bool) {
        let entries = page.iter().filter_map(|i| match i {
            home::Item::Song { video_id, set_video_id, .. } => {
                Some(PlaylistEntry { video_id: video_id.clone(), set_video_id: set_video_id.clone() })
            }
            _ => None,
        });
        let mut all = self.playlist_items.lock().unwrap_or_else(|e| e.into_inner());
        let known = all.get_mut(browse_id);
        if first {
            if known.is_none_or(|k| k.load < load) {
                all.insert(browse_id.to_string(), Entries { load, list: entries.collect(), complete });
            }
        } else if let Some(known) = known.filter(|k| k.load == load) {
            known.list.extend(entries);
            known.complete = complete;
        }
    }

    fn known_playlist(&self, browse_id: &str) -> Entries {
        let all = self.playlist_items.lock().unwrap_or_else(|e| e.into_inner());
        all.get(browse_id).cloned().unwrap_or_default()
    }

    fn known_entries(&self, browse_id: &str) -> Vec<PlaylistEntry> {
        self.known_playlist(browse_id).list
    }

    /// The entries of a playlist, at least `need` of them: those read earlier, else the
    /// playlist is read again.
    async fn entries_of(&self, id: &str, need: usize) -> Result<Vec<PlaylistEntry>> {
        let browse_id = playlist_browse_id(id);
        let mut list = self.known_entries(&browse_id);
        if list.len() < need {
            self.browse_songs(&browse_id).await?;
            list = self.known_entries(&browse_id);
        }
        if list.len() < need {
            return Err(listen_source::playlist_changed());
        }
        Ok(list)
    }

    /// What `locate` finds of the view `seen` in the playlist's entries. They are removed and moved by their
    /// own ids, so the list on hand will do if it has them; else the playlist is read again, unless the view
    /// still loads: entries of another load can't be compared with a part.
    async fn locate_in<T: Send>(
        &self,
        id: &str,
        seen: PlaylistView<'_>,
        locate: impl Fn(&[&str], PlaylistView<'_>) -> Option<T> + Send + Sync,
    ) -> Result<(Entries, T)> {
        let browse_id = playlist_browse_id(id);
        for again in [false, true] {
            if again && seen.more.is_none() {
                self.browse_songs(&browse_id).await?;
            }
            let known = self.known_playlist(&browse_id);
            let now: Vec<&str> = known.list.iter().map(|e| e.video_id.as_str()).collect();
            if let Some(found) = known.comparable(seen).and_then(|seen| locate(&now, seen)) {
                return Ok((known, found));
            }
        }
        Err(listen_source::playlist_changed())
    }

    /// Removes the entries at `indices` of `entries`, which are the playlist's as far as Listen knows.
    async fn remove_entries(&self, id: &str, entries: &[PlaylistEntry], indices: &[usize]) -> Result<()> {
        let mut chosen: Vec<(&str, &str)> = Vec::new();
        for &i in indices {
            let e = &entries[i];
            let set = e
                .set_video_id
                .as_deref()
                .ok_or_else(|| SourceError::Other("YouTube Music did not say which entry this is".into()))?;
            chosen.push((e.video_id.as_str(), set));
        }
        let browse_id = playlist_browse_id(id);
        self.forget_cache(&browse_id).await;
        self.edit_playlist(id, library::remove_actions(&chosen)).await?;
        // The entries that are left keep their ids. The list may have been read again meanwhile.
        let mut all = self.playlist_items.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(known) = all.get_mut(&browse_id) {
            known.list.retain(|e| chosen.iter().all(|(_, set)| e.set_video_id.as_deref() != Some(set)));
        }
        Ok(())
    }

    /// Moves the entry at `from` of `list` (the playlist's entries, see [`Entries::shows_move`]) to `to`, in
    /// `list` too.
    async fn move_entry(
        &self,
        id: &str,
        list: &mut Vec<PlaylistEntry>,
        from: usize,
        to: usize,
    ) -> Result<()> {
        let set = |i: usize| list.get(i).and_then(|e| e.set_video_id.clone());
        let moved = set(from)
            .ok_or_else(|| SourceError::Other("YouTube Music did not say which entry this is".into()))?;
        // The entry goes before the one now at `to` (moving up), or before the one after it (down).
        let before = set(if from > to { to } else { to + 1 });
        let browse_id = playlist_browse_id(id);
        self.forget_cache(&browse_id).await;
        self.edit_playlist(id, vec![library::move_action(&moved, before.as_deref())]).await?;
        let entry = list.remove(from);
        list.insert(to, entry);
        // The kept list may have been read again meanwhile: the entries are found by their ids.
        let mut all = self.playlist_items.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(list) = all.get_mut(&browse_id).map(|k| &mut k.list) {
            let at = |list: &[PlaylistEntry], set: &str| {
                list.iter().position(|e| e.set_video_id.as_deref() == Some(set))
            };
            if let Some(from) = at(list, &moved) {
                let entry = list.remove(from);
                let to = before.and_then(|b| at(list, &b)).unwrap_or(list.len());
                list.insert(to, entry);
            }
        }
        Ok(())
    }

    /// Sends `actions` to `browse/edit_playlist`.
    async fn edit_playlist(&self, id: &str, actions: Vec<serde_json::Value>) -> Result<()> {
        #[cfg(test)]
        self.edits.lock().unwrap().extend(actions.iter().cloned());
        let q = library::RawPost::new("browse/edit_playlist", library::edit_body(id, actions));
        match library::edit_failure(&self.raw(&q).await?) {
            None => Ok(()),
            Some(why) => Err(SourceError::Other(why)),
        }
    }

    fn shelf(&self, shelf: home::Shelf) -> HomeShelf {
        let refs = |list: &[home::Named]| -> Vec<ArtistRef> {
            list.iter().map(|n| ArtistRef { id: n.id.clone(), name: n.name.clone() }).collect()
        };
        let mut out = HomeShelf { title: shelf.title, albums: vec![], playlists: vec![], songs: vec![] };
        for item in shelf.items {
            match item {
                home::Item::Album { id, title, artists, year, thumbs } => {
                    out.albums.push(self.album_stub(&id, &title, refs(&artists), &year, &thumbs));
                }
                home::Item::Playlist { id, title, subtitle, thumbs } => {
                    let mut p = self.playlist_stub(&id, &title, Some(subtitle), &thumbs, None);
                    p.editable = false;
                    out.playlists.push(p);
                }
                song @ home::Item::Song { .. } => out.songs.extend(self.item_song(song)),
            }
        }
        out
    }

    fn playlist_stub(
        &self,
        id: &str,
        name: &str,
        owner: Option<String>,
        thumbs: &[Thumbnail],
        count: Option<u32>,
    ) -> Playlist {
        Playlist {
            id: id.to_string(),
            server_id: self.server_id.clone(),
            source: SourceKind::YouTubeMusic,
            name: name.to_string(),
            description: None,
            owner,
            image: thumb(thumbs),
            song_count: count,
            duration: Duration::ZERO,
            public: false,
            editable: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_playlist_tile_subtitle() {
        assert_eq!(playlist_subtitle("Alex • 1,234 tracks"), (Some("Alex".into()), Some(1234)));
        assert_eq!(playlist_subtitle("Playlist • YouTube Music"), (Some("YouTube Music".into()), None));
        assert_eq!(playlist_subtitle("12 songs"), (None, Some(12)));
        assert_eq!(playlist_subtitle("Playlist • Alex • 42 tracks"), (Some("Alex".into()), Some(42)));
        assert_eq!(playlist_subtitle(""), (None, None));
    }

    #[test]
    fn liked_music_rows_are_favorites() {
        let song = |id: &str| Song::new(id, ServerId("yt".into()), SourceKind::YouTubeMusic, "t");
        let mut liked = vec![song("a"), song("b")];
        mark_liked_music(&playlist_browse_id("LM"), &mut liked);
        assert!(liked.iter().all(|s| s.favorite));
        let mut other = vec![song("c")];
        mark_liked_music(&playlist_browse_id("PL1"), &mut other);
        assert!(!other[0].favorite);
    }

    #[tokio::test]
    async fn refresh_forgets_the_library_caches() {
        let yt = YouTubeMusic::offline_guest(ServerId("yt".into()));
        *yt.songs.lock().await = Some(CachedSongs {
            at: Instant::now(),
            list: std::sync::Arc::new(clientside::SongList::new(vec![])),
        });
        *yt.albums.lock().await = Some(Cached { at: Instant::now(), items: vec![] });
        yt.playlist_cache.lock().await.insert("PL1".into(), Cached { at: Instant::now(), items: vec![] });
        yt.playlist_partial.lock().await.insert("PL2".into(), (1, vec![]));
        yt.refresh().await;
        assert!(yt.songs.lock().await.is_none() && yt.albums.lock().await.is_none());
        assert!(yt.playlist_cache.lock().await.is_empty() && yt.playlist_partial.lock().await.is_empty());
    }

    #[test]
    fn recently_played_albums_keep_their_library_year() {
        let album = |id: &str, year: Option<i32>| Album {
            year,
            ..Album::new(id, ServerId("yt".into()), SourceKind::YouTubeMusic, id)
        };
        let mut recent = vec![album("MPRE1", None), album("MPRE2", None), album("MPRE3", Some(1999))];
        let library = [album("MPRE1", Some(2020)), album("MPRE3", Some(2001))];
        fill_years(&mut recent, &library);
        assert_eq!(recent.iter().map(|a| a.year).collect::<Vec<_>>(), [Some(2020), None, Some(1999)]);
        let q = AlbumQuery {
            sort: AlbumSort::RecentlyPlayed,
            year_min: Some(2010),
            year_max: Some(2025),
            ..Default::default()
        };
        let kept: Vec<_> = query::albums_in(recent, &q).into_iter().map(|a| a.id).collect();
        assert_eq!(kept, ["MPRE1"]);
    }

    #[test]
    fn ping_rejects_the_signed_out_page() {
        let signed_out = r#"{"contents":{"messageRenderer":{"button":{"signInEndpoint":{}}}}}"#;
        assert!(!signed_in_answer(false, signed_out));
        assert!(signed_in_answer(true, signed_out), "a guest's pages always offer to sign in");
        assert!(signed_in_answer(false, r#"{"contents":{"gridRenderer":{}}}"#));
        // ping and every other raw request share raw_json, the one place that checks the answer.
        let code = include_str!("lib.rs").split_once("\nmod tests {").expect("lib.rs has tests").0;
        assert_eq!(code.matches(".raw_json_query::<").count(), 1, "raw JSON goes through raw_json");
    }

    const SIGNED_OUT: &str =
        r#"{"error":{"code":401,"message":"Request is missing required authentication credential"}}"#;

    /// An account whose cookies can be read again (`reads` counts it), with these answers to come.
    fn account(answers: &[&str]) -> (YouTubeMusic, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        account_reading(answers, || {})
    }

    /// As [`account`]; `reading` runs while the browser's cookies are read again.
    fn account_reading(
        answers: &[&str],
        reading: impl Fn() + Send + Sync + 'static,
    ) -> (YouTubeMusic, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let token = token::CookieToken::offline_browser("SAPISID=old", {
            let reads = reads.clone();
            move || {
                reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                reading();
                Ok("SAPISID=new".to_string())
            }
        });
        let yt = YouTubeMusic::with_token(ServerId("yt".into()), token.unwrap(), false).unwrap();
        yt.fake.lock().unwrap().extend(answers.iter().map(|a| Ok(a.to_string())));
        (yt, reads)
    }

    /// The answer to a change of what is followed or saved.
    const DONE: &str = r#"{"actions":[{"addToToastAction":{"item":{"notificationTextRenderer":
        {"successResponseText":{"runs":[{"text":"Done"}]}}}}},
        {"updateSubscribeButtonAction":{"subscribed":false}}]}"#;

    fn left(yt: &YouTubeMusic) -> usize {
        yt.fake.lock().unwrap().len()
    }

    #[tokio::test]
    async fn a_like_refused_as_signed_out_is_repeated_with_new_cookies() {
        use std::sync::atomic::Ordering::SeqCst;
        let (yt, reads) = account(&[SIGNED_OUT, "{}"]);
        yt.set_favorite(&["vidA".into()], true).await.unwrap();
        assert_eq!((left(&yt), reads.load(SeqCst)), (0, 1));
        // The signed-out page (what reading gets) counts the same.
        let page = r#"{"contents":{"messageRenderer":{"button":{"signInEndpoint":{}}}}}"#;
        let (yt, reads) = account(&[page, DONE]);
        yt.set_favorite_items(ItemKind::Artist, &["UC1".into()], true).await.unwrap();
        assert_eq!((left(&yt), reads.load(SeqCst)), (0, 1));
        // Still signed out with the new cookies: a sign-in error, not asked a third time.
        let (yt, reads) = account(&[SIGNED_OUT, SIGNED_OUT, "{}"]);
        let refused = yt.set_favorite(&["vidA".into()], true).await;
        assert!(matches!(refused, Err(SourceError::Auth(_))), "{refused:?}");
        assert_eq!((left(&yt), reads.load(SeqCst)), (1, 1));
    }

    #[tokio::test]
    async fn signed_out_requests_do_not_ask_the_browser_again_and_again() {
        use std::sync::atomic::Ordering::SeqCst;
        // The four parts of a search, all under way before the new cookies are there, and signed out with
        // these, too: one read, each part repeated once.
        let (all_asked, wait) = std::sync::mpsc::channel::<()>();
        let wait = std::sync::Mutex::new(wait);
        let (yt, reads) = account_reading(&[SIGNED_OUT; 8], move || {
            let _ = wait.lock().unwrap().recv();
        });
        let (found, ()) = tokio::join!(yt.search("x", 10), async {
            while left(&yt) > 4 {
                tokio::task::yield_now().await;
            }
            // Lets the reader go on, now and later.
            drop(all_asked);
        });
        assert!(found.is_err());
        assert_eq!((left(&yt), reads.load(SeqCst)), (0, 1));
        // Asked with the new cookies and refused: no other read right after that one, and no repeat.
        let session = yt.session.clone().unwrap();
        let hour = Duration::from_secs(3600);
        session.set_again_at(Instant::now() + hour);
        answers(&yt, &[SIGNED_OUT.into(), "{}".into()]);
        assert!(matches!(yt.set_favorite(&["a".into()], true).await, Err(SourceError::Auth(_))));
        assert_eq!((left(&yt), reads.load(SeqCst)), (1, 1));
        // A moment later the browser may have others.
        session.set_again_at(Instant::now() - token::RETRY_AFTER);
        yt.fake.lock().unwrap().push_front(Ok(SIGNED_OUT.into()));
        yt.set_favorite(&["a".into()], true).await.unwrap();
        assert_eq!((left(&yt), reads.load(SeqCst)), (0, 2));
    }

    #[tokio::test]
    async fn a_like_the_page_showed_stays_when_liked_music_does_not_list_it() {
        let (yt, _) = account(&[]);
        let mut list: serde_json::Value = serde_json::from_str(&page(true, &["a", "b"], None)).unwrap();
        list["contents"]["musicPlaylistShelfRenderer"]["contents"][0]["musicResponsiveListItemRenderer"]["menu"] = serde_json::json!({"menuRenderer": {"topLevelButtons": [{"likeButtonRenderer": {"likeStatus": "LIKE"}}]}});
        answers(&yt, &[list.to_string(), page(true, &["c"], None)]);
        let favorites = async || -> Vec<bool> {
            yt.playlist_songs("PL1").await.unwrap().into_iter().map(|s| s.favorite).collect()
        };
        assert_eq!(favorites().await, [true, false]);
        yt.playlist_songs("LM").await.unwrap();
        assert_eq!((favorites().await, left(&yt)), (vec![true, false], 0));
    }

    #[tokio::test]
    async fn a_change_without_an_answer_is_not_sent_again() {
        let lost = || Err(SourceError::Network("connection reset".into()));
        let (yt, _) = account(&[]);
        // YouTube may have made the playlist before the connection broke: a repeat makes a second one.
        yt.fake.lock().unwrap().extend([lost(), Ok(r#"{"playlistId":"PL2"}"#.into())]);
        assert!(matches!(yt.create_playlist("Road", &[]).await, Err(SourceError::Network(_))));
        assert_eq!(left(&yt), 1);
        // Reading is asked again.
        yt.fake.lock().unwrap().push_front(lost());
        yt.raw(&library::RawPost::new("next", serde_json::json!({}))).await.unwrap();
        assert_eq!(left(&yt), 0);
    }

    #[tokio::test]
    async fn a_lost_connection_is_not_repeated_a_second_time_by_the_page() {
        // `send` has asked three times when the error arrives.
        let asked = |yt: &YouTubeMusic| 12 - left(yt);
        let lost = || {
            let (yt, _) = account(&[]);
            let answers = std::iter::repeat_with(|| Err(SourceError::Network("connection reset".into())));
            yt.fake.lock().unwrap().extend(answers.take(12));
            yt
        };
        let (album, artist, add) = (lost(), lost(), lost());
        let songs = ["a".to_string()];
        let (a, b, c) = tokio::join!(
            album.album_page("MPREb_1"),
            artist.artist_data("UC1"),
            add.playlists_for_adding(&songs)
        );
        assert!(matches!(a.unwrap_err(), SourceError::Network(_)));
        assert!(matches!(b.unwrap_err(), SourceError::Network(_)));
        assert!(matches!(c.unwrap_err(), SourceError::Network(_)));
        assert_eq!((asked(&album), asked(&artist), asked(&add)), (3, 3, 3));
    }

    #[test]
    fn youtube_music_is_asked_once_when_it_says_nothing() {
        let broken_off = Duration::from_secs(1);
        assert!(ask_again(0, 2, broken_off) && ask_again(1, 2, broken_off));
        assert!(!ask_again(2, 2, broken_off));
        assert!(!ask_again(0, 0, broken_off), "a change");
        assert!(!ask_again(0, 2, token::SILENCE), "two more waits before the error shows");
    }

    /// A page of a playlist: its songs, each entry with an id of its own ("a" is entry "S-a", its second
    /// copy "S-a2"), and the token of the next page.
    fn page(first: bool, songs: &[&str], next: Option<&str>) -> String {
        let mut items: Vec<serde_json::Value> = songs
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let copy = songs[..=i].iter().filter(|x| *x == s).count();
                let set = if copy == 1 { format!("S-{s}") } else { format!("S-{s}{copy}") };
                let title = serde_json::json!({"text": {"runs": [{"text": s}]}});
                serde_json::json!({"musicResponsiveListItemRenderer": {
                    "playlistItemData": {"videoId": s, "playlistSetVideoId": set},
                    "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": title}],
                }})
            })
            .collect();
        items.extend(next.map(|t| {
            serde_json::json!({"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": t}}}})
        }));
        if first {
            serde_json::json!({"contents": {"musicPlaylistShelfRenderer": {"contents": items}}}).to_string()
        } else {
            serde_json::json!({"onResponseReceivedActions": [
                {"appendContinuationItemsAction": {"continuationItems": items}}
            ]})
            .to_string()
        }
    }

    fn answers(yt: &YouTubeMusic, answers: &[String]) {
        yt.fake.lock().unwrap().extend(answers.iter().cloned().map(Ok));
    }

    fn entries(yt: &YouTubeMusic) -> Vec<String> {
        yt.known_entries("VLPL1").into_iter().map(|e| e.video_id).collect()
    }

    #[tokio::test]
    async fn two_loads_of_a_playlist_do_not_mix() {
        let (one, two, three) =
            (page(true, &["a", "b"], Some("T2")), page(false, &["c"], Some("T3")), page(false, &["d"], None));
        let all = ["a", "b", "c", "d"];
        // Opened, left while the second page loads, opened again: the old second page comes late.
        let (yt, _) = account(&[]);
        answers(&yt, &[one.clone(), one.clone(), two.clone(), two.clone(), three.clone(), three.clone()]);
        let (_, old) = yt.playlist_page("PL1", None).await.unwrap();
        let (_, new) = yt.playlist_page("PL1", None).await.unwrap();
        let (_, old) = yt.playlist_page("PL1", old.as_deref()).await.unwrap();
        let (_, new) = yt.playlist_page("PL1", new.as_deref()).await.unwrap();
        // The old load ends first: its list is not the whole playlist's.
        yt.playlist_page("PL1", old.as_deref()).await.unwrap();
        assert!(yt.cached_playlist("VLPL1").await.is_none());
        yt.playlist_page("PL1", new.as_deref()).await.unwrap();
        assert_eq!(entries(&yt), all);
        let cached: Vec<String> =
            yt.cached_playlist("VLPL1").await.unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(cached, all);

        // Played while its page still loads: the page goes on and does not append to the other read.
        let (yt, _) = account(&[]);
        answers(&yt, &[one.clone(), one, two.clone(), three.clone(), two, three]);
        let (_, next) = yt.playlist_page("PL1", None).await.unwrap();
        assert_eq!(yt.playlist_songs("PL1").await.unwrap().len(), 4);
        let (_, next) = yt.playlist_page("PL1", next.as_deref()).await.unwrap();
        yt.playlist_page("PL1", next.as_deref()).await.unwrap();
        assert_eq!(entries(&yt), all);
        assert_eq!(yt.cached_playlist("VLPL1").await.unwrap().len(), 4);
    }

    fn ids(songs: &[&str]) -> Vec<String> {
        songs.iter().map(|s| s.to_string()).collect()
    }

    const EDITED: &str = r#"{"status":"STATUS_SUCCEEDED"}"#;

    #[tokio::test]
    async fn removing_a_song_from_a_changed_playlist_takes_that_song() {
        let (yt, _) = account(&[]);
        answers(&yt, &[page(true, &["a", "b", "c", "d"], None), EDITED.into(), EDITED.into()]);
        yt.playlist_songs("PL1").await.unwrap();
        // Two removals from the view that has all four, the second after the first.
        let seen = ids(&["a", "b", "c", "d"]);
        let seen = PlaylistView::whole(&seen);
        assert_eq!(yt.remove_playlist_entries("PL1", seen, &[0]).await.unwrap(), [0]);
        assert_eq!(yt.remove_playlist_entries("PL1", seen, &[2]).await.unwrap(), [1]);
        assert_eq!((entries(&yt), left(&yt)), (ids(&["b", "d"]), 0));
        // Another device added "x" and "y" at the top; the user sees them, this list does not have them.
        answers(&yt, &[page(true, &["x", "y", "b", "d"], None), EDITED.into()]);
        let newer = ids(&["x", "y", "b", "d"]);
        assert_eq!(yt.remove_playlist_entries("PL1", PlaylistView::whole(&newer), &[1]).await.unwrap(), [1]);
        assert_eq!((entries(&yt), left(&yt)), (ids(&["x", "b", "d"]), 0));
        // A song that is gone: nothing is removed in its place.
        answers(&yt, &[page(true, &["b", "d"], None), EDITED.into()]);
        assert!(yt.remove_playlist_entries("PL1", seen, &[0, 1]).await.is_err());
        assert_eq!((entries(&yt).len(), left(&yt)), (2, 1));
    }

    #[tokio::test]
    async fn the_copy_of_a_song_the_user_chose_is_removed() {
        let seen = ids(&["a", "b", "a"]);
        let seen = PlaylistView::whole(&seen);
        let removed = |yt: &YouTubeMusic| -> Vec<String> {
            let edits = yt.edits.lock().unwrap();
            edits.iter().map(|e| e["setVideoId"].as_str().unwrap().to_string()).collect()
        };
        // Both copies, one after the other from the same view.
        let (yt, _) = account(&[]);
        answers(&yt, &[page(true, &["a", "b", "a"], None), EDITED.into(), page(true, &["b", "a"], None)]);
        yt.playlist_songs("PL1").await.unwrap();
        yt.remove_playlist_entries("PL1", seen, &[2]).await.unwrap();
        // One copy left where the view has two: it can't be told which one it is.
        assert!(yt.remove_playlist_entries("PL1", seen, &[0]).await.is_err());
        assert_eq!((removed(&yt), left(&yt)), (ids(&["S-a2"]), 0));
        // The answer to a removal gets lost: the same entry again, not the other copy.
        let (yt, _) = account(&[]);
        answers(&yt, &[page(true, &["a", "b", "a"], None)]);
        yt.playlist_songs("PL1").await.unwrap();
        yt.fake.lock().unwrap().push_back(Err(SourceError::Network("timed out".into())));
        answers(&yt, &[EDITED.into()]);
        assert!(yt.remove_playlist_entries("PL1", seen, &[0]).await.is_err());
        yt.remove_playlist_entries("PL1", seen, &[0]).await.unwrap();
        assert_eq!((removed(&yt), left(&yt)), (ids(&["S-a", "S-a"]), 0));
        // A song on top since: the second copy is still the second.
        let (yt, _) = account(&[]);
        answers(&yt, &[page(true, &["z", "a", "b", "a"], None), EDITED.into()]);
        yt.playlist_songs("PL1").await.unwrap();
        assert_eq!(yt.remove_playlist_entries("PL1", seen, &[2]).await.unwrap(), [3]);
        assert_eq!(removed(&yt), ["S-a2"]);
    }

    #[tokio::test]
    async fn a_view_that_still_loads_is_edited_only_with_its_own_pages() {
        let first = || page(true, &["a"], Some("T2"));
        let (yt, _) = account(&[]);
        answers(&yt, &[first(), EDITED.into(), first()]);
        let (_, next) = yt.playlist_page("PL1", None).await.unwrap();
        let seen = ids(&["a"]);
        let part = PlaylistView { songs: &seen, more: next.as_deref() };
        assert_eq!(yt.remove_playlist_entries("PL1", part, &[0]).await.unwrap(), [0]);
        // Read again elsewhere meanwhile: this "a" can be a later copy moved up. Nothing is sent.
        let (_, newer) = yt.playlist_page("PL1", None).await.unwrap();
        assert!(newer.is_some());
        assert!(yt.remove_playlist_entries("PL1", part, &[0]).await.is_err());
        assert!(yt.move_playlist_entry("PL1", part, 0, 0).await.is_err());
        assert_eq!((yt.edits.lock().unwrap().len(), left(&yt)), (1, 0));
    }

    #[tokio::test]
    async fn a_move_in_a_partly_read_playlist_goes_to_its_place_not_to_the_end() {
        let done = r#"{"status":"STATUS_SUCCEEDED"}"#.to_string();
        let (one, two) = (page(true, &["a", "b"], Some("T2")), page(false, &["c", "d"], None));
        for by_song in [false, true] {
            // Only the first page is read; "a" goes to its last place.
            let (yt, _) = account(&[]);
            answers(&yt, &[one.clone(), one.clone(), two.clone(), done.clone(), done.clone()]);
            let (_, next) = yt.playlist_page("PL1", None).await.unwrap();
            if by_song {
                let seen = ids(&["a", "b"]);
                let part = PlaylistView { songs: &seen, more: next.as_deref() };
                assert_eq!(yt.move_playlist_entry("PL1", part, 0, 1).await.unwrap(), (0, 1));
            } else {
                yt.move_in_playlist("PL1", 0, 1).await.unwrap();
            }
            assert_eq!(*yt.edits.lock().unwrap(), [library::move_action("S-a", Some("S-c"))]);
            assert_eq!(entries(&yt), ["b", "a", "c", "d"]);
            // The whole list is known now: the last place is the end, without reading it again.
            yt.move_in_playlist("PL1", 0, 3).await.unwrap();
            assert_eq!(yt.edits.lock().unwrap()[1], library::move_action("S-b", None));
            assert_eq!((entries(&yt), left(&yt)), (["a", "c", "d", "b"].map(String::from).to_vec(), 0));
        }
    }

    #[tokio::test]
    async fn moving_in_a_changed_playlist_moves_the_chosen_song() {
        let (yt, _) = account(&[]);
        answers(&yt, &[page(true, &["b", "c", "d"], None), EDITED.into()]);
        yt.playlist_songs("PL1").await.unwrap();
        // The user's view still has "a" at the top.
        let seen = ids(&["a", "b", "c", "d"]);
        let moved = yt.move_playlist_entry("PL1", PlaylistView::whole(&seen), 3, 2).await.unwrap();
        assert_eq!(moved, (2, 1));
        assert_eq!(*yt.edits.lock().unwrap(), [library::move_action("S-d", Some("S-c"))]);
        // The whole order, from a view with the songs in the old order: d, c, b.
        answers(&yt, &[EDITED.into(), EDITED.into()]);
        let old = ids(&["b", "c", "d"]);
        yt.set_playlist_entries_order("PL1", PlaylistView::whole(&old), &[2, 1, 0]).await.unwrap();
        assert_eq!((entries(&yt), left(&yt)), (ids(&["d", "c", "b"]), 0));
        // The user's view has another song (the list is read again): the order is not saved.
        answers(&yt, &[page(true, &["d", "c", "b", "x"], None)]);
        let sent = yt.edits.lock().unwrap().len();
        let other = ids(&["d", "c", "b", "gone"]);
        let other = PlaylistView::whole(&other);
        assert!(yt.set_playlist_entries_order("PL1", other, &[3, 2, 1, 0]).await.is_err());
        assert_eq!((yt.edits.lock().unwrap().len(), left(&yt)), (sent, 0));
    }

    #[tokio::test]
    async fn a_like_shows_in_a_playlist_read_before() {
        let (yt, _) = account(&[]);
        let favorites = async || -> Vec<bool> {
            yt.playlist_songs("PL1").await.unwrap().into_iter().map(|s| s.favorite).collect()
        };
        answers(&yt, &[page(true, &["a", "b"], None), "{}".into()]);
        assert_eq!(favorites().await, [false, false]);
        yt.set_favorite(&["b".into()], true).await.unwrap();
        assert_eq!(favorites().await, [false, true]);
        // Refused: the playlist keeps showing what YouTube has.
        answers(&yt, &[r#"{"error":{"code":400,"message":"no"}}"#.into(), "{}".into()]);
        assert!(yt.set_favorite(&["a".into()], true).await.is_err());
        assert_eq!(favorites().await, [false, true]);
        yt.set_disliked(&["b".into()], true).await.unwrap();
        assert_eq!((favorites().await, left(&yt)), (vec![false, false], 0));
    }

    #[tokio::test]
    async fn songs_and_albums_on_the_home_page_show_what_is_known_of_them() {
        // Neither the song tile "vid1" nor the album "MPREb_y" of the home feed says whether it is liked.
        let home = include_str!("../tests/fixtures/home.json").to_string();
        let (yt, _) = account(&[]);
        let shown = async || {
            answers(&yt, &[home.clone(), "{}".into()]);
            let shelves = yt.home().await.unwrap();
            let songs = shelves.iter().flat_map(|s| &s.songs).find(|s| s.id == "vid1").unwrap().favorite;
            (songs, shelves.iter().flat_map(|s| &s.albums).find(|a| a.id == "MPREb_y").unwrap().favorite)
        };
        assert_eq!(shown().await, (false, false));
        let album = |id: &str| {
            serde_json::json!({"musicTwoRowItemRenderer": {
                "title": {"runs": [{"text": "Album"}]},
                "navigationEndpoint": {"browseEndpoint": {"browseId": id, "browseEndpointContextSupportedConfigs":
                    {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ALBUM"}}}},
            }})
        };
        let grid = |ids: &[&str]| {
            let items: Vec<_> = ids.iter().map(|id| album(id)).collect();
            serde_json::json!({"gridRenderer": {"items": items}}).to_string()
        };
        answers(&yt, &[page(true, &["vid1", "vid2"], None), grid(&["MPREb_y", "MPREb_z"])]);
        yt.playlist_songs("LM").await.unwrap();
        yt.library_albums().await.unwrap();
        assert_eq!(shown().await, (true, true));
        // Taken out on another device: Refresh reads the lists again.
        yt.refresh().await;
        answers(&yt, &[page(true, &["vid2"], None), grid(&["MPREb_z"])]);
        yt.playlist_page("LM", None).await.unwrap();
        yt.library_albums().await.unwrap();
        assert_eq!((shown().await, left(&yt)), ((false, false), 0));
    }

    #[tokio::test]
    async fn a_followed_artist_is_followed_everywhere() {
        let (yt, _) = account(&[DONE, DONE]);
        let page = std::sync::Arc::new(artist::ArtistData {
            related: vec![home::Named { id: Some("UC2".into()), name: "B".into() }],
            ..Default::default()
        });
        *yt.artist_page.lock().unwrap() = Some(("UC1".into(), std::time::Instant::now(), page.clone()));
        assert!(!yt.artist_info("UC1").await.unwrap().similar_artists[0].favorite);
        yt.set_favorite_items(ItemKind::Artist, &["UC2".into()], true).await.unwrap();
        *yt.artist_page.lock().unwrap() = Some(("UC1".into(), std::time::Instant::now(), page));
        assert!(yt.artist_info("UC1").await.unwrap().similar_artists[0].favorite);
        yt.set_favorite_items(ItemKind::Artist, &["UC2".into()], false).await.unwrap();
        assert!(!yt.known().state(ItemKind::Artist, "UC2", None));
    }

    #[tokio::test]
    async fn subscribing_forgets_the_cached_artist_page() {
        let yt = YouTubeMusic::offline_guest(ServerId("yt".into()));
        let page = std::sync::Arc::new(artist::ArtistData { subscribed: false, ..Default::default() });
        *yt.artist_page.lock().unwrap() = Some(("UC1".into(), std::time::Instant::now(), page));
        yt.forget_artist_page();
        assert!(yt.artist_page.lock().unwrap().is_none());
    }

    /// Every way to connect fetches music.youtube.com, so the unit tests of this crate build their
    /// source with `offline_guest` (live tests live in tests/ and are opt-in).
    #[test]
    fn unit_tests_never_reach_a_real_host() {
        let calls = [
            ["YouTubeMusic", "::connect"].concat(),
            ["CookieToken", "::new("].concat(),
            ["CookieToken", "::from_profile("].concat(),
            ["channels", "::list("].concat(),
            [".get(", "YTM)"].concat(),
        ];
        let sources = [
            ("artist.rs", include_str!("artist.rs")),
            ("audio.rs", include_str!("audio.rs")),
            ("browser.rs", include_str!("browser.rs")),
            ("budget.rs", include_str!("budget.rs")),
            ("channels.rs", include_str!("channels.rs")),
            ("cookies.rs", include_str!("cookies.rs")),
            ("favorites.rs", include_str!("favorites.rs")),
            ("home.rs", include_str!("home.rs")),
            ("lib.rs", include_str!("lib.rs")),
            ("library.rs", include_str!("library.rs")),
            ("loudness.rs", include_str!("loudness.rs")),
            ("query.rs", include_str!("query.rs")),
            ("token.rs", include_str!("token.rs")),
            ("ytdlp.rs", include_str!("ytdlp.rs")),
        ];
        for (file, src) in sources {
            let Some((_, tests)) = src.split_once("\nmod tests {") else { continue };
            for call in &calls {
                assert!(
                    !tests.contains(call.as_str()),
                    "{file}: a unit test calls {call}, which reaches the network"
                );
            }
        }
    }

    #[test]
    fn signed_in_account_keeps_every_playlist_and_like_capability() {
        let c = capabilities(false);
        for flag in [
            Capabilities::PLAYLIST_ADD,
            Capabilities::PLAYLIST_CREATE,
            Capabilities::PLAYLIST_DELETE,
            Capabilities::PLAYLIST_RENAME,
            Capabilities::SCROBBLE,
            Capabilities::RADIO,
            Capabilities::FAVORITE_ITEMS,
        ] {
            assert!(c.contains(flag), "{flag:?}");
        }
        for flag in
            [Capabilities::PLAYLIST_REMOVE, Capabilities::PLAYLIST_REORDER, Capabilities::PLAYLIST_UPDATE]
        {
            assert!(c.contains(flag), "{flag:?}");
        }
        // Offline downloads are not offered for YouTube Music.
        assert!(!c.contains(Capabilities::DOWNLOAD));
        assert!(!capabilities(true).intersects(
            Capabilities::PLAYLIST_EDIT
                | Capabilities::PLAYLIST_RENAME
                | Capabilities::PLAYLIST_REMOVE
                | Capabilities::PLAYLIST_REORDER
                | Capabilities::PLAYLIST_UPDATE
                | Capabilities::FAVORITE_ITEMS
        ));
    }

    #[test]
    fn a_network_error_does_not_show_the_address() {
        let text =
            "error sending request for url (https://music.youtube.com/youtubei/v1/search?alt=json&key=AIza)";
        let web = ytmapi_rs::error::ErrorKind::Web { message: text.into() };
        assert_eq!(source_err(web.into()).to_string(), "network error: error sending request");
        assert_eq!(
            without_url(&format!("Web error <{text}> received.")),
            "Web error <error sending request> received."
        );
        assert_eq!(without_url("timed out"), "timed out");
    }

    #[test]
    fn playlist_track_counts() {
        assert_eq!(track_count("1,234 songs"), Some(1234));
        assert_eq!(track_count("1.234 Titel"), Some(1234));
        assert_eq!(track_count("12 tracks"), Some(12));
        assert_eq!(track_count(""), None);
        assert_eq!(track_count("Auto playlist"), None);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("3:45"), Duration::from_secs(225));
        assert_eq!(parse_duration("1:02:03"), Duration::from_secs(3723));
        assert_eq!(parse_duration(""), Duration::ZERO);
        assert_eq!(parse_duration("n/a"), Duration::ZERO);
    }

    #[test]
    fn thumbnail_resizing() {
        let u = "https://lh3.googleusercontent.com/abc=w120-h120-l90-rj";
        assert_eq!(resize_thumbnail(u, 300), "https://lh3.googleusercontent.com/abc=w300-h300-l90-rj");
        let v = "https://i.ytimg.com/vi/x/hqdefault.jpg";
        assert_eq!(resize_thumbnail(v, 300), v);
    }
}

#[cfg(test)]
mod artist_fallback_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn data() -> artist::ArtistData {
        artist::ArtistData { name: "x".into(), ..Default::default() }
    }

    #[tokio::test]
    async fn failing_primary_parse_falls_back_exactly_once() {
        let (p, f) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let got = load_artist(
            || async {
                p.fetch_add(1, Ordering::SeqCst);
                Err(SourceError::Other("Key /header/musicImmersiveHeaderRenderer not found".into()))
            },
            || async {
                f.fetch_add(1, Ordering::SeqCst);
                Ok(data())
            },
        )
        .await
        .unwrap();
        assert_eq!(got.name, "x");
        assert_eq!((p.load(Ordering::SeqCst), f.load(Ordering::SeqCst)), (1, 1));
    }

    #[tokio::test]
    async fn working_primary_skips_the_fallback_and_auth_errors_stay() {
        let f = AtomicUsize::new(0);
        load_artist(
            || async { Ok(data()) },
            || async {
                f.fetch_add(1, Ordering::SeqCst);
                Ok(data())
            },
        )
        .await
        .unwrap();
        let err = load_artist(
            || async { Err(SourceError::Auth("no".into())) },
            || async {
                f.fetch_add(1, Ordering::SeqCst);
                Ok(data())
            },
        )
        .await;
        assert!(matches!(err, Err(SourceError::Auth(_))));
        assert_eq!(f.load(Ordering::SeqCst), 0);
    }
}
