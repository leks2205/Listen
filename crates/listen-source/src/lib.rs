//! The [`MusicSource`] trait (Feishin's `ControllerEndpoint`), implemented by every backend on top
//! of `listen_core::model` types.

use async_trait::async_trait;
use bitflags::bitflags;
use listen_core::analysis::FileId;
use listen_core::model::{
    Album, Artist, Folder, Genre, Lyrics, Page, Playlist, SearchResults, Song, SourceKind,
};
use rand::seq::SliceRandom;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, SystemTime};

/// How many playlist songs the default [`MusicSource::playlist_recommendations`] seeds from.
pub const RECOMMENDATION_SEEDS: usize = 3;

pub mod album_play;
pub mod clientside;
pub mod nsp;
pub mod sorting;
pub use sorting::{QueryFilters, SortOption};

bitflags! {
    /// Optional features; the UI hides what a source does not support.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Capabilities: u32 {
        const FOLDERS         = 1 << 0;
        const RATINGS         = 1 << 1;
        const GENRES          = 1 << 2;
        /// [`Self::PLAYLIST_ADD`] + [`Self::PLAYLIST_CREATE`] + [`Self::PLAYLIST_DELETE`]; not removing
        /// songs or renaming. The UI checks the finer flags.
        const PLAYLIST_EDIT   = Self::PLAYLIST_ADD.bits() | Self::PLAYLIST_CREATE.bits() | Self::PLAYLIST_DELETE.bits();
        const PLAY_QUEUE_SYNC = 1 << 4;
        const SCROBBLE        = 1 << 5;
        const LYRICS          = 1 << 6;
        const SIMILAR_SONGS   = 1 << 7;
        const RADIO           = 1 << 8;
        const HOME_FEED       = 1 << 9;
        const ALBUM_ARTISTS   = 1 << 10;
        /// Songs of a playlist can be reordered.
        const PLAYLIST_REORDER = 1 << 11;
        /// Playlists can be renamed.
        const PLAYLIST_RENAME = 1 << 12;
        const DOWNLOAD        = 1 << 13;
        /// Internet radio stations (list/create/update/delete).
        const INTERNET_RADIO  = 1 << 14;
        /// Share links ([`MusicSource::create_share`] / [`MusicSource::shares`]).
        const SHARES          = 1 << 15;
        /// [`MusicSource::item_details`] (the "Get info" data).
        const ITEM_DETAILS    = 1 << 16;
        /// [`MusicSource::artist_info`] (bio, external links).
        const ARTIST_INFO     = 1 << 17;
        /// Smart (rule based) playlists.
        const SMART_PLAYLISTS = 1 << 18;
        /// [`MusicSource::upload_playlist_image`].
        const PLAYLIST_IMAGE  = 1 << 19;
        /// [`MusicSource::update_playlist`] (comment, public flag).
        const PLAYLIST_UPDATE = 1 << 20;
        /// Albums and artists can be favourited (`set_favorite_items` with a non-song kind).
        const FAVORITE_ITEMS  = 1 << 21;
        /// [`MusicSource::folder_tree`].
        const FOLDER_TREE     = 1 << 22;
        /// Songs can be added to an existing playlist.
        const PLAYLIST_ADD    = 1 << 23;
        /// New playlists can be created.
        const PLAYLIST_CREATE = 1 << 24;
        /// Playlists can be deleted.
        const PLAYLIST_DELETE = 1 << 25;
        /// Songs can be removed from a playlist ([`MusicSource::remove_from_playlist`]).
        const PLAYLIST_REMOVE = 1 << 26;
        /// The server speaks `jukeboxControl`; it may still refuse, so probe with [`MusicSource::jukebox`].
        const JUKEBOX         = 1 << 27;
        /// [`MusicSource::playlist_recommendations`]: songs that fit a playlist, for the
        /// "Recommended" strip under its rows.
        const PLAYLIST_RECOMMENDATIONS = 1 << 28;
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("authentication failed: {0}")]
    Auth(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("server error {code}: {message}")]
    Server { code: i32, message: String },
    #[error("unexpected response: {0}")]
    Parse(String),
    #[error("not found")]
    NotFound,
    #[error("not supported by this source")]
    Unsupported,
    /// The server asked us to slow down (HTTP 429); try again later.
    #[error("too many requests, try again in a minute")]
    RateLimited,
    #[error("{0}")]
    Other(String),
}

/// Why an https address of a server that only speaks http does not work ([`error_text`]). Nothing goes on with
/// http by itself: the password would be readable on its way.
pub const SPEAKS_HTTP: &str = "the server speaks http, not https";

/// The text of a failed request for [`SourceError::Network`]: what failed, and why ("error sending request:
/// Connection refused"). HTTP clients say the reason only in the innermost cause. Never an address: the
/// caller removes it from `e` itself (reqwest's `without_url`), a cause that names one is left out.
pub fn error_text(e: &dyn std::error::Error) -> String {
    let text = e.to_string();
    let Some(cause) = std::iter::successors(e.source(), |e| e.source()).last() else { return text };
    let cause = match cause.downcast_ref::<std::io::Error>() {
        // The same words on every system and in every language of it.
        Some(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => "Connection refused".to_string(),
        _ => cause.to_string(),
    };
    // How rustls says that the answer to its greeting is plain text.
    if cause.contains("InvalidContentType") {
        return format!("{text}: {SPEAKS_HTTP}");
    }
    // A certificate for another address is told with both addresses.
    let cause = cause.split(" for name ").next().unwrap_or_default();
    let cause = cause.split(" (os error ").next().unwrap_or_default();
    if cause.is_empty() || cause.contains("://") || text.contains(cause) {
        return text;
    }
    format!("{text}: {cause}")
}

/// Whether a redirect from `from` to `to` (URLs) leaves the encryption: the password or token of a request
/// would go on readable, so the clients of the servers don't follow it ([`LEAVES_HTTPS`]).
pub fn leaves_https(from: &str, to: &str) -> bool {
    from.starts_with("https:") && !to.starts_with("https:")
}

/// Why a redirect is not followed ([`leaves_https`]).
pub const LEAVES_HTTPS: &str = "the server sends on from https to http";

/// For every client that opens a server's addresses: redirects are followed like reqwest does, except from
/// https to http and to an address [`home_only`] refuses.
pub fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|hop| {
        let from = hop.previous().last();
        if from.is_some_and(|from| leaves_https(from.as_str(), hop.url().as_str())) {
            return hop.error(LEAVES_HTTPS);
        }
        if public_http(hop.url()) {
            return hop.error(PUBLIC_HTTP);
        }
        reqwest::redirect::Policy::default().redirect(hop)
    })
}

/// Set by [`plain_http_at_home_only`].
static HOME_ONLY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Why an http address is refused ([`plain_http_at_home_only`]).
pub const PUBLIC_HTTP: &str = "plain http is only for the home network and VPNs";

/// From now on the servers' clients use plain http only inside the home network or a VPN. Off unless an app
/// asks for it, as the phone app does: it is carried through networks nobody at home runs.
pub fn plain_http_at_home_only() {
    HOME_ONLY.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn at_home_only() -> bool {
    HOME_ONLY.load(std::sync::atomic::Ordering::Relaxed)
}

/// This device, the home network, or a VPN (Tailscale's 100.64.0.0/10, IPv6 unique local addresses).
pub fn is_home(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let shared = ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64;
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || shared
        }
        IpAddr::V6(ip) => {
            // The last one is the older name of a unique local address.
            ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.segments()[0] & 0xffc0 == 0xfec0
        }
    }
}

/// Plain http to an IP address that is not at home. Names are looked up when they are used ([`AtHome`]).
fn public_http(url: &reqwest::Url) -> bool {
    let ip = url.host_str().and_then(|h| h.trim_matches(['[', ']']).parse().ok());
    at_home_only() && url.scheme() == "http" && ip.is_some_and(|ip| !is_home(ip))
}

/// Finds only the home addresses of a name, so that a request can't go anywhere else, whatever the name
/// means a moment later.
struct AtHome;

impl reqwest::dns::Resolve for AtHome {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            Ok(Box::new(home_addresses(found)?.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn home_addresses(
    found: impl Iterator<Item = SocketAddr>,
) -> std::result::Result<Vec<SocketAddr>, &'static str> {
    let home: Vec<_> = found.filter(|a| is_home(a.ip())).collect();
    if home.is_empty() { Err(PUBLIC_HTTP) } else { Ok(home) }
}

/// Every client of a server is built from this, `url` is the server's address: with
/// [`plain_http_at_home_only`] an http server is only reached at home. Its redirects stay there, too.
pub fn home_only(client: reqwest::ClientBuilder, url: &reqwest::Url) -> Result<reqwest::ClientBuilder> {
    if public_http(url) {
        return Err(SourceError::Network(PUBLIC_HTTP.into()));
    }
    let http = at_home_only() && url.scheme() == "http";
    Ok(if http { client.dns_resolver(std::sync::Arc::new(AtHome)) } else { client })
}

pub type Result<T> = std::result::Result<T, SourceError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    #[default]
    Ascending,
    Descending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AlbumSort {
    #[default]
    Name,
    Artist,
    Year,
    RecentlyAdded,
    RecentlyPlayed,
    MostPlayed,
    Random,
    Favorited,
    /// Album artist (Navidrome `album_artist`, Subsonic `alphabeticalByArtist`).
    AlbumArtist,
    /// The server's own order (no sort given).
    Id,
    Duration,
    Rating,
    SongCount,
    CommunityRating,
    CriticRating,
    ReleaseDate,
}

#[derive(Debug, Clone, Default)]
pub struct AlbumQuery {
    pub sort: AlbumSort,
    pub order: SortOrder,
    pub genre: Option<String>,
    pub artist_id: Option<String>,
    pub favorites_only: bool,
    /// Rated at least this many stars (1-5).
    pub min_rating: Option<u8>,
    /// Release year range, inclusive.
    pub year_min: Option<i32>,
    pub year_max: Option<i32>,
    /// Any of these genres (in addition to `genre`).
    pub genres: Vec<String>,
    /// Any of these artists (in addition to `artist_id`).
    pub artist_ids: Vec<String>,
    /// Favourited (`Some(true)`) or not (`Some(false)`); `favorites_only` is the same as `Some(true)`.
    pub favorite: Option<bool>,
    /// Has a rating / has none (Navidrome `has_rating`).
    pub has_rating: Option<bool>,
    /// Is / is not a compilation.
    pub compilation: Option<bool>,
    /// Only albums that were played (Navidrome `recently_played`).
    pub recently_played: bool,
    /// Custom tag filters: tag name and the picked value ids (Navidrome `/api/tag`).
    pub tags: Vec<(String, Vec<String>)>,
    pub search: Option<String>,
    pub start: usize,
    /// Page size; set it (`usize::MAX` asks for everything). 0 means the source's default, which differs:
    /// 100 on servers and YouTube Music, everything on a local folder.
    pub limit: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SongSort {
    #[default]
    Name,
    Album,
    Artist,
    Year,
    RecentlyAdded,
    MostPlayed,
    Random,
    AlbumArtist,
    Bpm,
    Channels,
    Comment,
    Duration,
    Favorited,
    Genre,
    Id,
    Rating,
    RecentlyPlayed,
    ReleaseYear,
    ReleaseDate,
}

#[derive(Debug, Clone, Default)]
pub struct SongQuery {
    pub sort: SongSort,
    pub order: SortOrder,
    pub genre: Option<String>,
    pub favorites_only: bool,
    /// Rated at least this many stars (1-5).
    pub min_rating: Option<u8>,
    /// Release year range, inclusive.
    pub year_min: Option<i32>,
    pub year_max: Option<i32>,
    /// Any of these genres (in addition to `genre`).
    pub genres: Vec<String>,
    /// Any of these artists.
    pub artist_ids: Vec<String>,
    /// Favourited (`Some(true)`) or not (`Some(false)`); `favorites_only` is the same as `Some(true)`.
    pub favorite: Option<bool>,
    pub has_rating: Option<bool>,
    /// Custom tag filters: tag name and the picked value ids.
    pub tags: Vec<(String, Vec<String>)>,
    pub search: Option<String>,
    pub start: usize,
    /// Page size; set it (`usize::MAX` asks for everything). 0 means the source's default, which differs:
    /// 100 on servers and YouTube Music, everything on a local folder.
    pub limit: usize,
}

/// A tag the server can filter by (Navidrome mood, release type, ...) and its values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagFilter {
    /// The tag as the server names it (the query parameter).
    pub name: String,
    /// (value id, value) sorted by value.
    pub options: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArtistSort {
    #[default]
    Name,
    AlbumCount,
    SongCount,
    Favorited,
    Rating,
    RecentlyAdded,
    Random,
    MostPlayed,
    Duration,
    /// Number of albums the artist is on (Jellyfin sorts by album name).
    Album,
}

/// Filters and sorting for [`MusicSource::artists_query`].
#[derive(Debug, Clone, Default)]
pub struct ArtistQuery {
    /// Only artists that are the album artist of something; otherwise everyone credited on a track, too.
    /// Sources that can't tell them apart (other Subsonic servers, YouTube Music) have one list for both.
    pub album_artists: bool,
    pub sort: ArtistSort,
    pub order: SortOrder,
    pub favorites_only: bool,
    pub favorite: Option<bool>,
    pub min_rating: Option<u8>,
    pub genres: Vec<String>,
    pub search: Option<String>,
    pub start: usize,
    /// Page size; set it (`usize::MAX` asks for everything). 0 means the source's default, which differs:
    /// 100 on servers and YouTube Music, everything on a local folder.
    pub limit: usize,
}

impl AlbumQuery {
    /// The favourite filter, folding in `favorites_only`.
    pub fn favorite_filter(&self) -> Option<bool> {
        if self.favorites_only { Some(true) } else { self.favorite }
    }
}

impl SongQuery {
    /// The favourite filter, folding in `favorites_only`.
    pub fn favorite_filter(&self) -> Option<bool> {
        if self.favorites_only { Some(true) } else { self.favorite }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    pub search: Option<String>,
    pub start: usize,
    /// Page size; set it (`usize::MAX` asks for everything). 0 means the source's default, which differs:
    /// 100 on servers and YouTube Music, everything on a local folder.
    pub limit: usize,
}

/// Pseudo-header (never sent) marking a stream whose invalid certificate is accepted ("ignore SSL").
pub const INSECURE_TLS_HEADER: &str = "x-listen-insecure-tls";

/// What the player should open for a song.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamSource {
    pub url: String,
    /// Extra HTTP headers the stream needs (YouTube).
    pub headers: HashMap<String, String>,
    /// When the URL stops working (YouTube URLs expire after hours).
    pub expires_at: Option<SystemTime>,
}

impl StreamSource {
    /// Marks the stream as served with an invalid certificate that is accepted.
    pub fn insecure_tls(mut self, insecure: bool) -> Self {
        if insecure {
            self.headers.insert(INSECURE_TLS_HEADER.into(), "1".into());
        }
        self
    }

    pub fn direct(url: impl Into<String>) -> Self {
        Self { url: url.into(), headers: HashMap::new(), expires_at: None }
    }

    /// True if the URL expires within `margin` (or already has).
    pub fn expires_within(&self, margin: Duration) -> bool {
        self.expires_at
            .is_some_and(|t| t.duration_since(SystemTime::now()).map_or(true, |left| left < margin))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrobbleEvent {
    NowPlaying,
    Submission,
}

/// Audio for the analyser or a DJ deck.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioInput {
    Url(String),
    File(std::path::PathBuf),
}

impl AudioInput {
    /// What mpv is given (URL or path).
    pub fn as_mpv_arg(&self) -> String {
        match self {
            AudioInput::Url(u) => u.clone(),
            AudioInput::File(p) => p.to_string_lossy().into_owned(),
        }
    }
}

/// The audio to analyse and which exact file it is (stored in the record).
#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisSource {
    pub input: AudioInput,
    pub file: FileId,
}

/// How soon an analysis is needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    /// Playing, next or about to be picked: a transition depends on it.
    Now,
    /// Library or candidate-pool work that can wait.
    Background,
}

/// What a favourite, rating, share or details call is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemKind {
    Song,
    Album,
    Artist,
}

/// Server data about an item beyond the list model, for the "Get info" modal; all optional.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ItemDetails {
    pub title: String,
    pub path: Option<String>,
    pub size: Option<u64>,
    pub suffix: Option<String>,
    pub bit_rate: Option<u32>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    pub channels: Option<u32>,
    pub duration: Option<Duration>,
    pub bpm: Option<u32>,
    /// When the server added it (as sent).
    pub created: Option<String>,
    /// When the file or entry last changed (as sent).
    pub updated: Option<String>,
    pub last_played: Option<String>,
    pub play_count: Option<u32>,
    pub comment: Option<String>,
    /// The main MusicBrainz id of the item (recording / release / artist).
    pub musicbrainz_id: Option<String>,
    /// Further MusicBrainz ids as (label, id): "Track", "Album", "Artist", ...
    pub mbids: Vec<(String, String)>,
    pub gain: listen_core::model::GainInfo,
    pub explicit: Option<bool>,
    pub compilation: Option<bool>,
    /// The song has lyrics (embedded or on the server).
    pub has_lyrics: Option<bool>,
    pub record_labels: Vec<String>,
    pub release_type: Option<String>,
    pub version: Option<String>,
    /// Additional participants as (role, name).
    pub participants: Vec<(String, String)>,
    /// Further tag name/value pairs as the server has them.
    pub tags: Vec<(String, String)>,
}

/// Links to an artist on other sites.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalLinks {
    pub musicbrainz_url: Option<String>,
    pub lastfm_url: Option<String>,
}

/// Artist biography and external links ([`MusicSource::artist_info`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArtistInfo {
    /// May contain HTML links (Last.fm).
    pub biography: Option<String>,
    pub links: ExternalLinks,
    /// MusicBrainz id, where the server knows one.
    pub musicbrainz_id: Option<String>,
    pub similar: Vec<listen_core::model::ArtistRef>,
    /// The similar artists that are in the library, with their images.
    pub similar_artists: Vec<Artist>,
    /// Genres of the artist, if the server has them (else the page derives them from the albums).
    pub genres: Vec<String>,
}

/// A saved play queue to sync between clients (Subsonic `getPlayQueue`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlayQueue {
    pub songs: Vec<Song>,
    /// The song that was playing.
    pub current: Option<String>,
    pub position: Duration,
    /// Which client saved it.
    pub changed_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Share {
    pub id: String,
    pub url: String,
    pub description: Option<String>,
    pub expires: Option<SystemTime>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InternetRadio {
    /// Empty when creating.
    pub id: String,
    pub name: String,
    pub stream_url: String,
    pub home_page_url: Option<String>,
    /// The station's picture: the server's `coverArt` id (Subsonic).
    pub image_id: Option<String>,
}

/// A `jukeboxControl` request (server-side playback, Subsonic API).
#[derive(Debug, Clone, PartialEq)]
pub enum JukeboxCmd {
    /// Only the status (also the support probe).
    Status,
    /// Replaces the jukebox queue with these song ids.
    Set(Vec<String>),
    Add(Vec<String>),
    Clear,
    Start,
    Stop,
    /// Jumps to queue entry `index`, `offset_secs` into it.
    Skip {
        index: usize,
        offset_secs: u32,
    },
    /// Volume, 0.0 to 1.0.
    SetGain(f32),
}

/// What the jukebox is doing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JukeboxStatus {
    /// Index in the jukebox queue; -1 when nothing is queued.
    pub current_index: i64,
    pub playing: bool,
    pub gain: f32,
    pub position_secs: u32,
}

/// Changes to a playlist's metadata; `None` leaves a field alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistUpdate {
    pub name: Option<String>,
    pub comment: Option<String>,
    pub public: Option<bool>,
}

impl PlaylistUpdate {
    /// Changes the entry of a list like the playlist on the server.
    pub fn apply_to(&self, playlist: &mut Playlist) {
        if let Some(name) = &self.name {
            playlist.name.clone_from(name);
        }
        if let Some(comment) = &self.comment {
            playlist.description = Some(comment.clone()).filter(|c| !c.trim().is_empty());
        }
        if let Some(public) = self.public {
            playlist.public = public;
        }
    }
}

/// What a new playlist is created with (Feishin's create form: name, description, public).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewPlaylist {
    pub name: String,
    pub comment: String,
    pub public: bool,
}

impl NewPlaylist {
    /// What of the description and visibility asked for `created` does not have.
    pub fn missing_in(&self, created: &Playlist) -> PlaylistUpdate {
        let comment = self.comment.trim();
        let has = created.description.as_deref().unwrap_or_default().trim() == comment;
        PlaylistUpdate {
            name: None,
            comment: (!comment.is_empty() && !has).then(|| self.comment.clone()),
            public: (self.public && !created.public).then_some(true),
        }
    }
}

/// Whether `order` holds each of `0..order.len()` exactly once.
fn is_permutation(order: &[usize]) -> bool {
    let mut seen = vec![false; order.len()];
    order.iter().all(|&i| i < seen.len() && !std::mem::replace(&mut seen[i], true))
}

/// `(from, to)` moves turning `0..n` into `order` (`order[i]`: current index of the song for
/// position `i`). Each move applies after the previous ones, as [`MusicSource::move_in_playlist`].
/// `order` must be a permutation of `0..n`; values it cannot place are skipped.
pub fn reorder_moves(order: &[usize]) -> Vec<(usize, usize)> {
    let mut current: Vec<usize> = (0..order.len()).collect();
    let mut moves = Vec::new();
    for (to, want) in order.iter().enumerate() {
        let Some(from) = current.iter().position(|c| c == want) else { continue };
        if from != to {
            let item = current.remove(from);
            current.insert(to, item);
            moves.push((from, to));
        }
    }
    moves
}

/// A playlist as the user sees it, for an edit of it ([`MusicSource::remove_playlist_entries`]): the view may
/// be older than the playlist, and only all of its songs tell which entry was meant when a song is in it
/// more than once.
///
/// The app doesn't start a second edit of a row while its removal is under way: until the row is gone from the
/// view, the same row could stand for the next copy of the song.
#[derive(Debug, Clone, Copy)]
pub struct PlaylistView<'a> {
    /// The ids of all its songs, in the playlist's order (not a sorted or filtered one).
    pub songs: &'a [String],
    /// `None` only when these are all of them. While the playlist still loads, and after a page that failed
    /// to load, the cursor of the next page ([`MusicSource::playlist_page`]).
    pub more: Option<&'a str>,
}

impl<'a> PlaylistView<'a> {
    /// The view of a playlist that is loaded to its end, and of no other: a missing row could be the copy that
    /// tells which entry is meant.
    pub fn whole(songs: &'a [String]) -> Self {
        Self { songs, more: None }
    }
}

/// Where the entries at `indices` of the view `seen` are in the playlist as it is now (`now`: its song ids),
/// in the order of `indices`. While the playlist starts like the view they are where they were. Else each is
/// the same copy of its song, counted from the start, as long as there are as many copies as in the view.
/// `None` when that can't be told: a copy was removed or added, or the view isn't loaded to its end (rows the
/// user doesn't see yet could be further copies). Nothing is guessed.
pub fn locate_entries(now: &[&str], seen: PlaylistView<'_>, indices: &[usize]) -> Option<Vec<usize>> {
    fn copies(list: &[&str], song: &str) -> Vec<usize> {
        list.iter().enumerate().filter(|(_, s)| **s == song).map(|(i, _)| i).collect()
    }
    let songs: Vec<&str> = seen.songs.iter().map(String::as_str).collect();
    if seen.more.is_some() || indices.iter().any(|i| *i >= songs.len()) {
        return None;
    }
    if now.starts_with(&songs) {
        return Some(indices.to_vec());
    }
    let locate = |i: &usize| {
        let (then, now) = (copies(&songs, songs[*i]), copies(now, songs[*i]));
        let copy = then.iter().position(|at| at == i)?;
        (then.len() == now.len()).then(|| now[copy])
    };
    indices.iter().map(locate).collect()
}

/// The place of an entry at `from` that is put beside the one at `other`: before it, or `after` it.
pub fn place_beside(from: usize, other: usize, after: bool) -> usize {
    other - usize::from(from < other) + usize::from(after)
}

/// The move of the entry at `from` of the view `seen` to its row `to`, in the playlist as it is now, as
/// (from, to): it goes before (moving up) or after (moving down) the entry the user saw at `to`. `None` when
/// one of the two can't be told ([`locate_entries`]).
pub fn locate_move(now: &[&str], seen: PlaylistView<'_>, from: usize, to: usize) -> Option<(usize, usize)> {
    let at = locate_entries(now, seen, &[from, to])?;
    Some((at[0], place_beside(at[0], at[1], to > from)))
}

/// `order` (`order[i]`: the row of the view `seen` that goes to position `i`) for the playlist as it is now, as
/// [`MusicSource::set_playlist_order`] takes it. `None` when the playlist has other songs than the view.
pub fn locate_order(now: &[&str], seen: PlaylistView<'_>, order: &[usize]) -> Option<Vec<usize>> {
    let fits = now.len() == seen.songs.len() && order.len() == now.len() && is_permutation(order);
    locate_entries(now, seen, order).filter(|_| fits)
}

/// The text of [`playlist_changed`], a key for the apps' translations.
pub const PLAYLIST_CHANGED: &str = "the playlist changed on the server; open it again";

/// The error for a playlist edit that no longer fits the playlist (another device changed it), or whose
/// view still loads and can't be compared with it. The app reads the playlist again.
pub fn playlist_changed() -> SourceError {
    SourceError::Other(PLAYLIST_CHANGED.into())
}

/// Whether `e` is [`playlist_changed`].
pub fn is_playlist_changed(e: &SourceError) -> bool {
    matches!(e, SourceError::Other(text) if text == PLAYLIST_CHANGED)
}

/// The text of [`playlist_songs_missing`], a key for the apps' translations.
pub const PLAYLIST_SONGS_MISSING: &str =
    "songs whose files are missing right now would get lost; try again when they are back";

/// The error for a new order of a playlist with songs the server hides (their files are missing right now)
/// and doesn't name: written without them they would be lost. Nothing was changed.
pub fn playlist_songs_missing() -> SourceError {
    SourceError::Other(PLAYLIST_SONGS_MISSING.into())
}

/// Whether `e` is [`playlist_songs_missing`].
pub fn is_playlist_songs_missing(e: &SourceError) -> bool {
    matches!(e, SourceError::Other(text) if text == PLAYLIST_SONGS_MISSING)
}

/// Ids of playlists that differ from the others ([`MusicSource::playlist_marks`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaylistMarks {
    /// See [`MusicSource::smart_playlist_ids`].
    pub smart: Vec<String>,
    /// Those with a cover that was uploaded ([`Capabilities::PLAYLIST_IMAGE`]); the others show one the server
    /// made from their songs. Empty where nothing tells them apart.
    pub uploaded_covers: Vec<String>,
}

/// A Navidrome smart playlist as the editor saves and loads it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SmartPlaylistDef {
    pub name: String,
    pub comment: String,
    pub public: bool,
    /// Navidrome re-evaluates the rules whenever the playlist is read ("auto-refresh").
    pub sync: bool,
    pub rules: nsp::Nsp,
}

/// One node of the folder tree ([`MusicSource::folder_tree`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderNode {
    pub id: String,
    pub name: String,
    pub children: Vec<FolderNode>,
}

/// A labelled row of items on the home page (YouTube Music shelves, "Recently added", ...).
#[derive(Debug, Clone)]
pub struct HomeShelf {
    pub title: String,
    pub albums: Vec<Album>,
    pub playlists: Vec<Playlist>,
    pub songs: Vec<Song>,
}

#[async_trait]
pub trait MusicSource: Send + Sync {
    fn kind(&self) -> SourceKind;
    fn capabilities(&self) -> Capabilities;

    /// Checks the credentials; called once when a server is added or selected.
    async fn ping(&self) -> Result<()>;

    // What the list headers offer (sort options and filters) for this server.
    fn album_sorts(&self) -> &'static [SortOption<AlbumSort>] {
        sorting::SUBSONIC_ALBUMS
    }
    fn song_sorts(&self) -> &'static [SortOption<SongSort>] {
        sorting::SUBSONIC_SONGS
    }
    fn artist_sorts(&self) -> &'static [SortOption<ArtistSort>] {
        sorting::SUBSONIC_ARTISTS
    }
    fn album_filters(&self) -> QueryFilters {
        QueryFilters::FAVORITE | QueryFilters::GENRES | QueryFilters::ARTISTS | QueryFilters::YEAR_RANGE
    }
    fn song_filters(&self) -> QueryFilters {
        QueryFilters::empty()
    }
    fn artist_filters(&self) -> QueryFilters {
        QueryFilters::FAVORITE
    }

    /// Drops cached library data so the next reads refetch it (the list header's Refresh).
    async fn refresh(&self) {}

    /// Tags a list can be filtered by ([`QueryFilters::TAGS`]); `kind` is `Album` or `Song`.
    async fn tag_filters(&self, kind: ItemKind) -> Result<Vec<TagFilter>> {
        let _ = kind;
        Err(SourceError::Unsupported)
    }

    // Albums
    async fn albums(&self, query: &AlbumQuery) -> Result<Page<Album>>;
    /// Album with its `songs` filled in.
    async fn album(&self, id: &str) -> Result<Album>;

    // Artists
    async fn artists(&self, query: &ListQuery) -> Result<Page<Artist>>;
    async fn artist(&self, id: &str) -> Result<Artist>;
    async fn artist_albums(&self, id: &str) -> Result<Vec<Album>>;
    async fn top_songs(&self, artist: &Artist, count: usize) -> Result<Vec<Song>>;

    // Songs
    async fn songs(&self, query: &SongQuery) -> Result<Page<Song>>;
    async fn random_songs(&self, count: usize, genre: Option<&str>) -> Result<Vec<Song>>;
    /// At most `count` songs similar to `song`, never `song` itself: implementations filter it out even
    /// where the server's answer contains it, so callers that want the seed first prepend it.
    async fn similar_songs(&self, song: &Song, count: usize) -> Result<Vec<Song>> {
        let _ = (song, count);
        Err(SourceError::Unsupported)
    }

    // Browse
    async fn genres(&self) -> Result<Vec<Genre>> {
        Err(SourceError::Unsupported)
    }
    async fn folder(&self, id: Option<&str>) -> Result<Folder> {
        let _ = id;
        Err(SourceError::Unsupported)
    }
    /// Songs, albums and artists matching `text`, at most `limit` of each kind (callers pass at least 1).
    async fn search(&self, text: &str, limit: usize) -> Result<SearchResults>;
    async fn home(&self) -> Result<Vec<HomeShelf>> {
        Err(SourceError::Unsupported)
    }

    // Playlists
    async fn playlists(&self) -> Result<Vec<Playlist>>;
    async fn playlist_songs(&self, id: &str) -> Result<Vec<Song>>;
    /// One page of a playlist and the cursor of the next; sources without paging return everything.
    async fn playlist_page(&self, id: &str, cursor: Option<&str>) -> Result<(Vec<Song>, Option<String>)> {
        match cursor {
            None => Ok((self.playlist_songs(id).await?, None)),
            Some(_) => Ok((vec![], None)),
        }
    }
    /// Songs that fit a playlist, for the "Recommended" strip under its rows
    /// ([`Capabilities::PLAYLIST_RECOMMENDATIONS`]). `songs` are the rows the page shows (the
    /// playlist's own songs); anything among them is left out. The default seeds the source's own
    /// similarity with a few of them and picks at random, so asking again reshuffles. It errs with
    /// `Unsupported`, or with the first seed's error when every seed's similarity request failed (the
    /// app shows that with a Retry button); a seed that fails while another answers is just skipped.
    async fn playlist_recommendations(&self, songs: &[Song], limit: usize) -> Result<Vec<Song>> {
        if !self.capabilities().contains(Capabilities::PLAYLIST_RECOMMENDATIONS) {
            return Err(SourceError::Unsupported);
        }
        if songs.is_empty() || limit == 0 {
            return Ok(vec![]);
        }
        // Seeds spread over the playlist: its last, first and middle song.
        let mut seeds: Vec<&Song> = Vec::new();
        for at in [songs.len() - 1, 0, songs.len() / 2] {
            let Some(song) = songs.get(at) else { continue };
            if seeds.len() < RECOMMENDATION_SEEDS && !seeds.iter().any(|s| s.id == song.id) {
                seeds.push(song);
            }
        }
        seeds.shuffle(&mut rand::rng());
        let have: std::collections::HashSet<&str> = songs.iter().map(|s| s.id.as_str()).collect();
        let mut pool: Vec<Song> = Vec::new();
        let mut first_error = None;
        let mut answered = false;
        for seed in seeds {
            // One similarity request per seed, and only until there are enough candidates.
            let similar = match self.similar_songs(seed, limit * 3).await {
                Ok(similar) => similar,
                Err(e) => {
                    first_error.get_or_insert(e);
                    continue;
                }
            };
            answered = true;
            for song in similar {
                if have.contains(song.id.as_str()) || pool.iter().any(|p| p.id == song.id) {
                    continue;
                }
                pool.push(song);
            }
            if pool.len() >= limit * 2 {
                break;
            }
        }
        if let (false, Some(e)) = (answered, first_error) {
            return Err(e);
        }
        pool.shuffle(&mut rand::rng());
        pool.truncate(limit);
        Ok(pool)
    }
    async fn create_playlist(&self, name: &str, songs: &[String]) -> Result<Playlist> {
        let _ = (name, songs);
        Err(SourceError::Unsupported)
    }
    async fn add_to_playlist(&self, id: &str, songs: &[String]) -> Result<()> {
        let _ = (id, songs);
        Err(SourceError::Unsupported)
    }
    /// Removes entries by 0-based position in the order [`Self::playlist_songs`] returns (the server's
    /// order, not a sorted view), in any order, each at most once. A position past the end is an error.
    async fn remove_from_playlist(&self, id: &str, indices: &[usize]) -> Result<()> {
        let _ = (id, indices);
        Err(SourceError::Unsupported)
    }
    /// Removes the entries at `indices` (each at most once) of the view the user chose them in. That view may
    /// be old, so the playlist is looked at again and [`locate_entries`] says where the entries are now; when
    /// that can't be told nothing is removed ([`playlist_changed`]). Answers the positions that were removed,
    /// in the order of `indices`: when they differ from these, the caller's view is out of date.
    async fn remove_playlist_entries(
        &self,
        id: &str,
        seen: PlaylistView<'_>,
        indices: &[usize],
    ) -> Result<Vec<usize>> {
        let songs = self.playlist_songs(id).await?;
        let now: Vec<&str> = songs.iter().map(|s| s.id.as_str()).collect();
        let at = locate_entries(&now, seen, indices).ok_or_else(playlist_changed)?;
        self.remove_from_playlist(id, &at).await?;
        Ok(at)
    }
    /// The rules of a smart playlist (`Ok(None)`: a plain playlist). Navidrome only.
    async fn smart_playlist(&self, id: &str) -> Result<Option<SmartPlaylistDef>> {
        let _ = id;
        Err(SourceError::Unsupported)
    }
    /// Ids of the smart playlists, for the "smart" badge. Empty where there are none.
    async fn smart_playlist_ids(&self) -> Result<Vec<String>> {
        Ok(vec![])
    }
    /// What only the server's own list of the playlists tells, asked for once.
    async fn playlist_marks(&self) -> Result<PlaylistMarks> {
        Ok(PlaylistMarks { smart: self.smart_playlist_ids().await?, ..PlaylistMarks::default() })
    }
    async fn create_smart_playlist(&self, def: &SmartPlaylistDef) -> Result<Playlist> {
        let _ = def;
        Err(SourceError::Unsupported)
    }
    async fn update_smart_playlist(&self, id: &str, def: &SmartPlaylistDef) -> Result<()> {
        let _ = (id, def);
        Err(SourceError::Unsupported)
    }
    /// Playlists `songs` can be added to ("Add to playlist"): the user's own.
    async fn playlists_for_adding(&self, songs: &[String]) -> Result<Vec<Playlist>> {
        let _ = songs;
        Ok(self.playlists().await?.into_iter().filter(|p| p.editable).collect())
    }
    /// Streaming quality for songs played from now on; ignored by sources without a choice.
    fn set_stream_quality(&self, quality: listen_core::settings::StreamQuality) {
        let _ = quality;
    }
    /// Explicit transcoding for songs played from now on, overriding the stream quality while
    /// enabled; ignored by sources that can't transcode.
    fn set_transcode(&self, transcode: &listen_core::settings::Transcode) {
        let _ = transcode;
    }
    /// URL of the song's original file for analysis and DJ mixing. `None`: no direct URL
    /// (YouTube Music uses [`Self::analysis_source`]).
    fn analysis_url(&self, song: &Song) -> Option<String> {
        let _ = song;
        None
    }
    /// Audio to draw a waveform from without a new request (local file, cached copy, direct URL).
    /// `None`: no waveform.
    fn waveform_input(&self, song: &Song) -> Option<AudioInput> {
        self.local_path(song).map(AudioInput::File).or_else(|| self.analysis_url(song).map(AudioInput::Url))
    }
    /// Songs of this source can be analysed and DJ-mixed.
    fn analysable(&self) -> bool {
        false
    }
    /// Where the analyser reads the song's audio, and which file it is. Budgeted sources may delay
    /// or refuse `Background` requests; `Ok(None)`: not analysable.
    async fn analysis_source(&self, song: &Song, urgency: Urgency) -> Result<Option<AnalysisSource>> {
        let _ = urgency;
        Ok(self
            .analysis_url(song)
            .map(|url| AnalysisSource { input: AudioInput::Url(url), file: FileId::of(song) }))
    }
    /// What the second deck plays when mixing into `song`: the analysed audio, a prefetched local
    /// copy for YouTube. `Ok(None)`: no mix.
    async fn mix_input(&self, song: &Song) -> Result<Option<AudioInput>> {
        Ok(self.analysis_url(song).map(AudioInput::Url))
    }
    /// Pins or releases the local copy from [`Self::mix_input`], so cache eviction can't remove it
    /// while a deck plays it.
    fn pin_mix(&self, song: &Song, pinned: bool) {
        let _ = (song, pinned);
    }
    /// Download URL of the song's original file. `None`: use [`Self::local_copy`] if the source has
    /// [`Capabilities::DOWNLOAD`].
    fn download_url(&self, song: &Song) -> Option<String> {
        let _ = song;
        None
    }
    /// A finished local file of the song's audio for the caller to copy; `Ok(None)`: none.
    async fn local_copy(&self, song: &Song) -> Result<Option<std::path::PathBuf>> {
        let _ = song;
        Ok(None)
    }
    /// The song's music video stream; `None` if it has none.
    async fn video_stream(&self, song: &Song) -> Result<Option<StreamSource>> {
        let _ = song;
        Ok(None)
    }
    /// The song's local file, for "Show in file manager" and the tag editor.
    fn local_path(&self, song: &Song) -> Option<std::path::PathBuf> {
        let _ = song;
        None
    }
    /// A link to the song to share, if the source has public ones.
    fn share_url(&self, song: &Song) -> Option<String> {
        let _ = song;
        None
    }
    async fn delete_playlist(&self, id: &str) -> Result<()> {
        let _ = id;
        Err(SourceError::Unsupported)
    }
    async fn rename_playlist(&self, id: &str, name: &str) -> Result<()> {
        let _ = (id, name);
        Err(SourceError::Unsupported)
    }
    /// Creates a playlist with description and visibility. Default: [`Self::create_playlist`], then
    /// [`Self::update_playlist`] if needed. When only the second fails the playlist is there all the same:
    /// it is returned as it is, and [`NewPlaylist::missing_in`] tells what it lacks.
    async fn create_playlist_full(&self, new: &NewPlaylist, songs: &[String]) -> Result<Playlist> {
        let mut created = self.create_playlist(&new.name, songs).await?;
        let missing = new.missing_in(&created);
        if missing != PlaylistUpdate::default() {
            match self.update_playlist(&created.id, &missing).await {
                Ok(()) => missing.apply_to(&mut created),
                Err(e) => tracing::warn!("description and visibility of the new playlist: {e}"),
            }
        }
        Ok(created)
    }
    /// Saves a new order (`order[i]`: current index of the song for position `i`). `order` must be a
    /// permutation of `0..len`, `len` being the playlist's current length; anything else is an error and
    /// changes nothing. Default: one [`Self::move_in_playlist`] per moved song.
    async fn set_playlist_order(&self, id: &str, order: &[usize]) -> Result<()> {
        if !is_permutation(order) {
            return Err(SourceError::Other(
                "the new playlist order is not a reordering of the playlist".into(),
            ));
        }
        for (from, to) in reorder_moves(order) {
            self.move_in_playlist(id, from, to).await?;
        }
        Ok(())
    }
    /// Removes the uploaded cover ([`Capabilities::PLAYLIST_IMAGE`]).
    async fn delete_playlist_image(&self, id: &str) -> Result<()> {
        let _ = id;
        Err(SourceError::Unsupported)
    }
    /// Moves the song at `from` to `to` (indices into the playlist as it is now).
    async fn move_in_playlist(&self, id: &str, from: usize, to: usize) -> Result<()> {
        let _ = (id, from, to);
        Err(SourceError::Unsupported)
    }

    /// Moves the entry at `from` of the view the user looks at to its row `to`. The view may be old: see
    /// [`locate_move`]; when the place can't be told nothing moves ([`playlist_changed`]). Answers (from, to)
    /// as it was done: when they differ from the given ones, the caller's view is out of date.
    async fn move_playlist_entry(
        &self,
        id: &str,
        seen: PlaylistView<'_>,
        from: usize,
        to: usize,
    ) -> Result<(usize, usize)> {
        let songs = self.playlist_songs(id).await?;
        let now: Vec<&str> = songs.iter().map(|s| s.id.as_str()).collect();
        let (from, to) = locate_move(&now, seen, from, to).ok_or_else(playlist_changed)?;
        if from != to {
            self.move_in_playlist(id, from, to).await?;
        }
        Ok((from, to))
    }
    /// Saves a new order of the view the user sorted (`order[i]`: the row of the view that goes to position
    /// `i`). A playlist that has other songs by now is left alone ([`playlist_changed`]).
    async fn set_playlist_entries_order(
        &self,
        id: &str,
        seen: PlaylistView<'_>,
        order: &[usize],
    ) -> Result<()> {
        let songs = self.playlist_songs(id).await?;
        let now: Vec<&str> = songs.iter().map(|s| s.id.as_str()).collect();
        let order = locate_order(&now, seen, order).ok_or_else(playlist_changed)?;
        self.set_playlist_order(id, &order).await
    }

    // User data
    async fn set_favorite(&self, song_ids: &[String], favorite: bool) -> Result<()>;
    /// Marks songs as disliked (`true`) or takes the dislike back (YouTube Music; "Not interested").
    async fn set_disliked(&self, song_ids: &[String], disliked: bool) -> Result<()> {
        let _ = (song_ids, disliked);
        Err(SourceError::Unsupported)
    }
    /// Favourites songs, albums or artists; non-song kinds need [`Capabilities::FAVORITE_ITEMS`].
    async fn set_favorite_items(&self, kind: ItemKind, ids: &[String], favorite: bool) -> Result<()> {
        match kind {
            ItemKind::Song => self.set_favorite(ids, favorite).await,
            ItemKind::Album | ItemKind::Artist => Err(SourceError::Unsupported),
        }
    }
    /// Every favourite album ([`Capabilities::FAVORITE_ITEMS`]); saved albums on YouTube Music.
    async fn favorite_albums(&self) -> Result<Vec<Album>> {
        Err(SourceError::Unsupported)
    }
    /// Every favourite artist ([`Capabilities::FAVORITE_ITEMS`]); subscriptions on YouTube Music.
    async fn favorite_artists(&self) -> Result<Vec<Artist>> {
        Err(SourceError::Unsupported)
    }
    async fn set_rating(&self, id: &str, rating: u8) -> Result<()> {
        let _ = (id, rating);
        Err(SourceError::Unsupported)
    }
    /// Rates a song, album or artist (0 clears). Songs go through [`Self::set_rating`].
    async fn set_item_rating(&self, kind: ItemKind, id: &str, rating: u8) -> Result<()> {
        match kind {
            ItemKind::Song => self.set_rating(id, rating).await,
            ItemKind::Album | ItemKind::Artist => Err(SourceError::Unsupported),
        }
    }
    /// The play queue saved on the server ([`Capabilities::PLAY_QUEUE_SYNC`]); `Ok(None)`: none saved.
    async fn play_queue(&self) -> Result<Option<PlayQueue>> {
        Err(SourceError::Unsupported)
    }
    async fn save_play_queue(&self, queue: &PlayQueue) -> Result<()> {
        let _ = queue;
        Err(SourceError::Unsupported)
    }

    // Sharing ([`Capabilities::SHARES`])
    /// A public link to the items, optionally expiring.
    async fn create_share(
        &self,
        kind: ItemKind,
        ids: &[String],
        description: Option<&str>,
        expires: Option<SystemTime>,
    ) -> Result<Share> {
        let _ = (kind, ids, description, expires);
        Err(SourceError::Unsupported)
    }
    async fn shares(&self) -> Result<Vec<Share>> {
        Err(SourceError::Unsupported)
    }

    // Internet radio ([`Capabilities::INTERNET_RADIO`])
    async fn internet_radios(&self) -> Result<Vec<InternetRadio>> {
        Err(SourceError::Unsupported)
    }
    async fn create_internet_radio(&self, radio: &InternetRadio) -> Result<InternetRadio> {
        let _ = radio;
        Err(SourceError::Unsupported)
    }
    async fn update_internet_radio(&self, radio: &InternetRadio) -> Result<()> {
        let _ = radio;
        Err(SourceError::Unsupported)
    }
    async fn delete_internet_radio(&self, id: &str) -> Result<()> {
        let _ = id;
        Err(SourceError::Unsupported)
    }

    /// Server-side playback ([`Capabilities::JUKEBOX`]).
    async fn jukebox(&self, cmd: &JukeboxCmd) -> Result<JukeboxStatus> {
        let _ = cmd;
        Err(SourceError::Unsupported)
    }

    // Details ([`Capabilities::ITEM_DETAILS`], [`Capabilities::ARTIST_INFO`])
    async fn item_details(&self, kind: ItemKind, id: &str) -> Result<ItemDetails> {
        let _ = (kind, id);
        Err(SourceError::Unsupported)
    }
    /// Biography, similar artists and links to MusicBrainz / Last.fm.
    async fn artist_info(&self, id: &str) -> Result<ArtistInfo> {
        let _ = id;
        Err(SourceError::Unsupported)
    }
    /// Albums the artist appears on without being the album artist; empty if unknown.
    async fn appears_on(&self, artist: &Artist) -> Result<Vec<Album>> {
        let _ = artist;
        Ok(Vec::new())
    }
    /// Music videos of the artist (YouTube Music's Videos shelf), as songs.
    async fn artist_videos(&self, artist: &Artist) -> Result<Vec<Song>> {
        let _ = artist;
        Ok(Vec::new())
    }
    /// Every song of the artist, album by album, as in Feishin. Override where cheaper.
    async fn artist_songs(&self, artist: &Artist) -> Result<Vec<Song>> {
        // Newest first like the page's default order, then the albums the artist guests on.
        let mut albums = self.artist_albums(&artist.id).await?;
        albums.sort_by_key(|a| std::cmp::Reverse(a.year.unwrap_or(0)));
        albums.extend(self.appears_on(artist).await.unwrap_or_default());
        use futures::StreamExt;
        let ids: Vec<String> = albums.iter().map(|a| a.id.clone()).collect();
        let loaded: Vec<_> = futures::stream::iter(ids)
            .map(|id| async move { self.album(&id).await })
            .buffered(6)
            .collect()
            .await;
        let mut songs = Vec::new();
        for album in loaded.into_iter().flatten() {
            songs.extend(album.songs.into_iter().filter(|s| is_by(s, artist)));
        }
        Ok(songs)
    }
    /// Songs for "Artist radio", at most `count` (0 counts as 1). The default: the artist's top song,
    /// then songs similar to it; overrides may return the server's own mix instead.
    async fn artist_radio(&self, artist: &Artist, count: usize) -> Result<Vec<Song>> {
        let seed = self.top_songs(artist, 1).await?.into_iter().next().ok_or(SourceError::NotFound)?;
        let mut songs = vec![seed.clone()];
        // `similar_songs` never returns the seed; the filter keeps a source that breaks that from doubling it.
        let similar = self.similar_songs(&seed, count.saturating_sub(1).max(1)).await?;
        songs.extend(similar.into_iter().filter(|s| s.id != seed.id));
        songs.truncate(count.max(1));
        Ok(songs)
    }
    /// Artists with filters and sorting; the default applies only search and paging.
    async fn artists_query(&self, query: &ArtistQuery) -> Result<Page<Artist>> {
        self.artists(&ListQuery { search: query.search.clone(), start: query.start, limit: query.limit })
            .await
    }
    /// The whole folder hierarchy ([`Capabilities::FOLDER_TREE`]).
    async fn folder_tree(&self) -> Result<Vec<FolderNode>> {
        Err(SourceError::Unsupported)
    }

    // Playlist metadata ([`Capabilities::PLAYLIST_UPDATE`], [`Capabilities::PLAYLIST_IMAGE`])
    async fn update_playlist(&self, id: &str, update: &PlaylistUpdate) -> Result<()> {
        let _ = (id, update);
        Err(SourceError::Unsupported)
    }
    /// Sets the playlist cover from an image file's bytes (`mime` e.g. `image/png`).
    async fn upload_playlist_image(&self, id: &str, image: &[u8], mime: &str) -> Result<()> {
        let _ = (id, image, mime);
        Err(SourceError::Unsupported)
    }
    async fn scrobble(&self, song: &Song, event: ScrobbleEvent) -> Result<()> {
        let _ = (song, event);
        Ok(())
    }

    // Media
    async fn stream(&self, song: &Song) -> Result<StreamSource>;
    /// Drops a cached stream URL that failed, so the next [`MusicSource::stream`] resolves a new one.
    fn forget_stream(&self, _song: &Song) {}
    /// The same stream from a backup server, if any (YouTube edge nodes sometimes refuse).
    fn alternate_url(&self, _url: &str) -> Option<String> {
        None
    }
    /// URL for artwork at roughly `size` pixels (the image cache fetches it).
    fn image_url(&self, image: &listen_core::model::ImageRef, size: u32) -> Option<String>;
    async fn lyrics(&self, song: &Song) -> Result<Option<Lyrics>> {
        let _ = song;
        Ok(None)
    }

    // Library maintenance
    /// Starts a library scan on the server (Navidrome: admins only).
    async fn start_scan(&self) -> Result<ScanStatus> {
        Err(SourceError::Unsupported)
    }
    async fn scan_status(&self) -> Result<ScanStatus> {
        Err(SourceError::Unsupported)
    }
}

/// Whether the artist is one of the song's artists or album artists.
pub fn is_by(song: &Song, artist: &Artist) -> bool {
    song.artists.iter().chain(&song.album_artists).any(|a| match &a.id {
        Some(id) => *id == artist.id,
        None => a.name.eq_ignore_ascii_case(&artist.name),
    })
}

/// A server's library scan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanStatus {
    pub scanning: bool,
    /// Files seen so far (Navidrome's `count`).
    pub count: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reorder_moves_turn_the_playlist_into_the_order() {
        let apply = |order: &[usize]| {
            let mut v: Vec<usize> = (0..order.len()).collect();
            for (from, to) in reorder_moves(order) {
                let x = v.remove(from);
                v.insert(to, x);
            }
            v
        };
        for order in [vec![0, 1, 2, 3], vec![3, 2, 1, 0], vec![1, 2, 3, 0], vec![2, 0, 3, 1], vec![]] {
            assert_eq!(apply(&order), order);
        }
        assert!(reorder_moves(&[0, 1, 2]).is_empty());
        // A single song moved to the front is one move.
        assert_eq!(reorder_moves(&[2, 0, 1]), vec![(2, 0)]);
    }

    #[test]
    fn stream_expiry() {
        let s = StreamSource::direct("http://x");
        assert!(!s.expires_within(Duration::from_secs(60)));
        let soon = StreamSource {
            expires_at: Some(SystemTime::now() + Duration::from_secs(30)),
            ..StreamSource::direct("http://x")
        };
        assert!(soon.expires_within(Duration::from_secs(60)));
        assert!(!soon.expires_within(Duration::from_secs(5)));
    }

    use listen_core::model::ImageRef;
    use std::sync::Mutex;

    /// Implements only the required methods; records what `set_favorite` / `set_rating` got. With
    /// `similar` set it also answers `similar_songs` and claims playlist recommendations.
    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<String>>,
        similar: Option<SimilarFn>,
        playlist: Vec<Song>,
        refuses_updates: bool,
    }

    type SimilarFn = fn(&Song) -> Result<Vec<Song>>;

    fn song(id: &str) -> Song {
        Song::new(id, listen_core::model::ServerId("s".into()), SourceKind::Subsonic, id)
    }

    fn songs(ids: &[&str]) -> Vec<Song> {
        ids.iter().map(|id| song(id)).collect()
    }

    #[async_trait]
    impl MusicSource for Fake {
        fn kind(&self) -> SourceKind {
            SourceKind::Subsonic
        }
        fn capabilities(&self) -> Capabilities {
            if self.similar.is_some() {
                Capabilities::PLAYLIST_RECOMMENDATIONS
            } else {
                Capabilities::empty()
            }
        }
        async fn ping(&self) -> Result<()> {
            Ok(())
        }
        async fn similar_songs(&self, song: &Song, _: usize) -> Result<Vec<Song>> {
            self.calls.lock().unwrap().push(format!("similar {}", song.id));
            self.similar.ok_or(SourceError::Unsupported)?(song)
        }
        async fn albums(&self, _: &AlbumQuery) -> Result<Page<Album>> {
            Ok(Page { items: vec![], start_index: 0, total: Some(0) })
        }
        async fn album(&self, _: &str) -> Result<Album> {
            Err(SourceError::NotFound)
        }
        async fn artists(&self, q: &ListQuery) -> Result<Page<Artist>> {
            self.calls.lock().unwrap().push(format!("artists search={:?}", q.search));
            Ok(Page { items: vec![], start_index: q.start, total: Some(0) })
        }
        async fn artist(&self, _: &str) -> Result<Artist> {
            Err(SourceError::NotFound)
        }
        async fn artist_albums(&self, _: &str) -> Result<Vec<Album>> {
            Ok(vec![])
        }
        async fn top_songs(&self, _: &Artist, _: usize) -> Result<Vec<Song>> {
            Ok(if self.similar.is_some() { songs(&["top"]) } else { vec![] })
        }
        async fn songs(&self, _: &SongQuery) -> Result<Page<Song>> {
            Ok(Page { items: vec![], start_index: 0, total: Some(0) })
        }
        async fn random_songs(&self, _: usize, _: Option<&str>) -> Result<Vec<Song>> {
            Ok(vec![])
        }
        async fn search(&self, _: &str, _: usize) -> Result<SearchResults> {
            Ok(SearchResults::default())
        }
        async fn playlists(&self) -> Result<Vec<Playlist>> {
            Ok(vec![])
        }
        async fn playlist_songs(&self, _: &str) -> Result<Vec<Song>> {
            Ok(self.playlist.clone())
        }
        async fn remove_from_playlist(&self, id: &str, indices: &[usize]) -> Result<()> {
            self.calls.lock().unwrap().push(format!("remove {id} {indices:?}"));
            Ok(())
        }
        async fn create_playlist(&self, name: &str, _: &[String]) -> Result<Playlist> {
            self.calls.lock().unwrap().push(format!("create {name}"));
            Ok(Playlist {
                id: "new".into(),
                server_id: listen_core::model::ServerId("s".into()),
                source: SourceKind::Subsonic,
                name: name.into(),
                description: None,
                owner: None,
                image: None,
                song_count: Some(0),
                duration: Duration::ZERO,
                public: false,
                editable: true,
            })
        }
        async fn update_playlist(&self, id: &str, _: &PlaylistUpdate) -> Result<()> {
            if id != "new" {
                return Err(SourceError::Unsupported);
            }
            self.calls.lock().unwrap().push(format!("update {id}"));
            if self.refuses_updates { Err(SourceError::Network("down".into())) } else { Ok(()) }
        }
        async fn set_favorite(&self, ids: &[String], favorite: bool) -> Result<()> {
            self.calls.lock().unwrap().push(format!("favorite {ids:?} {favorite}"));
            Ok(())
        }
        async fn set_rating(&self, id: &str, rating: u8) -> Result<()> {
            self.calls.lock().unwrap().push(format!("rating {id} {rating}"));
            Ok(())
        }
        async fn move_in_playlist(&self, id: &str, from: usize, to: usize) -> Result<()> {
            self.calls.lock().unwrap().push(format!("move {id} {from} {to}"));
            Ok(())
        }
        async fn stream(&self, _: &Song) -> Result<StreamSource> {
            Err(SourceError::Unsupported)
        }
        fn image_url(&self, _: &ImageRef, _: u32) -> Option<String> {
            None
        }
    }

    #[test]
    fn playlist_edit_is_add_create_delete_only() {
        let e = Capabilities::PLAYLIST_EDIT;
        assert!(e.contains(
            Capabilities::PLAYLIST_ADD | Capabilities::PLAYLIST_CREATE | Capabilities::PLAYLIST_DELETE
        ));
        assert!(!e.contains(Capabilities::PLAYLIST_REMOVE));
        assert!(!Capabilities::PLAYLIST_ADD.contains(Capabilities::PLAYLIST_EDIT));
    }

    #[tokio::test]
    async fn song_favorites_and_ratings_delegate_to_the_old_methods() {
        let f = Fake::default();
        f.set_favorite_items(ItemKind::Song, &["a".into()], true).await.unwrap();
        f.set_item_rating(ItemKind::Song, "a", 4).await.unwrap();
        assert_eq!(*f.calls.lock().unwrap(), vec!["favorite [\"a\"] true", "rating a 4"]);
        assert!(matches!(
            f.set_favorite_items(ItemKind::Album, &["x".into()], true).await,
            Err(SourceError::Unsupported)
        ));
        assert!(matches!(f.set_item_rating(ItemKind::Artist, "x", 3).await, Err(SourceError::Unsupported)));
    }

    #[tokio::test]
    async fn a_playlist_that_was_created_is_no_error_when_its_description_is_refused() {
        let new = NewPlaylist { name: "Road".into(), comment: "for the car".into(), public: true };
        let refused = Fake { refuses_updates: true, ..Fake::default() };
        let made = refused.create_playlist_full(&new, &[]).await.unwrap();
        assert_eq!((made.name.as_str(), &made.description, made.public), ("Road", &None, false));
        assert_eq!(*refused.calls.lock().unwrap(), ["create Road", "update new"]);
        let missing = new.missing_in(&made);
        assert_eq!((missing.comment.as_deref(), missing.public), (Some("for the car"), Some(true)));

        let f = Fake::default();
        let made = f.create_playlist_full(&new, &[]).await.unwrap();
        assert_eq!((made.description.as_deref(), made.public), (Some("for the car"), true));
        assert_eq!(new.missing_in(&made), PlaylistUpdate::default());
    }

    #[tokio::test]
    async fn new_methods_are_unsupported_by_default() {
        let f = Fake::default();
        assert!(matches!(f.play_queue().await, Err(SourceError::Unsupported)));
        assert!(matches!(f.save_play_queue(&PlayQueue::default()).await, Err(SourceError::Unsupported)));
        assert!(matches!(f.shares().await, Err(SourceError::Unsupported)));
        assert!(matches!(f.internet_radios().await, Err(SourceError::Unsupported)));
        assert!(matches!(f.item_details(ItemKind::Song, "a").await, Err(SourceError::Unsupported)));
        assert!(matches!(f.artist_info("a").await, Err(SourceError::Unsupported)));
        assert!(matches!(f.folder_tree().await, Err(SourceError::Unsupported)));
        assert!(matches!(
            f.update_playlist("p", &PlaylistUpdate::default()).await,
            Err(SourceError::Unsupported)
        ));
        assert!(matches!(
            f.upload_playlist_image("p", &[], "image/png").await,
            Err(SourceError::Unsupported)
        ));
    }

    #[tokio::test]
    async fn recommendations_report_the_error_when_every_seed_fails() {
        let playlist = songs(&["a", "b", "c", "d", "e", "f"]);
        let down = Fake { similar: Some(|_| Err(SourceError::Network("down".into()))), ..Fake::default() };
        assert!(matches!(down.playlist_recommendations(&playlist, 5).await, Err(SourceError::Network(_))));
        assert_eq!(down.calls.lock().unwrap().len(), RECOMMENDATION_SEEDS, "every seed was asked");
        // One seed failing while another answers still gives recommendations.
        let flaky = Fake {
            similar: Some(|s| {
                if s.id == "f" { Err(SourceError::Network("down".into())) } else { Ok(songs(&["x", "y"])) }
            }),
            ..Fake::default()
        };
        let mut got: Vec<String> =
            flaky.playlist_recommendations(&playlist, 5).await.unwrap().into_iter().map(|s| s.id).collect();
        got.sort();
        assert_eq!(got, vec!["x", "y"]);
        // Seeds that answer with nothing are not an error.
        let empty = Fake { similar: Some(|_| Ok(vec![])), ..Fake::default() };
        assert!(empty.playlist_recommendations(&playlist, 5).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn artist_radio_starts_with_the_seed_once() {
        // A source that breaks the `similar_songs` contract and echoes the seed.
        let f = Fake { similar: Some(|seed| Ok(songs(&[&seed.id, "x", "y"]))), ..Fake::default() };
        let artist = Artist {
            id: "a".into(),
            server_id: listen_core::model::ServerId("s".into()),
            source: SourceKind::Subsonic,
            name: "A".into(),
            image: None,
            album_count: None,
            song_count: None,
            favorite: false,
            rating: None,
            biography: None,
            similar: vec![],
        };
        let ids: Vec<String> = f.artist_radio(&artist, 10).await.unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(ids, vec!["top", "x", "y"]);
    }

    #[tokio::test]
    async fn default_set_playlist_order_rejects_a_non_permutation() {
        let f = Fake::default();
        for bad in [&[0, 0][..], &[0, 2], &[1]] {
            assert!(matches!(f.set_playlist_order("p", bad).await, Err(SourceError::Other(_))), "{bad:?}");
        }
        assert!(f.calls.lock().unwrap().is_empty(), "nothing moved");
        f.set_playlist_order("p", &[1, 0]).await.unwrap();
        assert_eq!(*f.calls.lock().unwrap(), vec!["move p 1 0"]);
    }

    fn ids(songs: &[&str]) -> Vec<String> {
        songs.iter().map(|s| s.to_string()).collect()
    }

    /// An error with a cause.
    #[derive(Debug, thiserror::Error)]
    #[error("{0}")]
    struct Outer(&'static str, #[source] Box<dyn std::error::Error + Send + Sync>);

    #[test]
    fn a_network_error_says_why_and_never_where() {
        let text = |cause: Box<dyn std::error::Error + Send + Sync>| {
            error_text(&Outer("error sending request", Box::new(Outer("client error (Connect)", cause))))
        };
        let io = |kind, text: &str| Box::new(std::io::Error::new(kind, text.to_string()));
        use std::io::ErrorKind::{ConnectionRefused, InvalidData};
        // Windows says it in its own words and language.
        assert_eq!(
            text(io(ConnectionRefused, "No connection could be made")),
            "error sending request: Connection refused"
        );
        assert_eq!(
            text("Network is unreachable (os error 101)".into()),
            "error sending request: Network is unreachable"
        );
        assert_eq!(
            text(io(InvalidData, "invalid peer certificate: UnknownIssuer")),
            "error sending request: invalid peer certificate: UnknownIssuer"
        );
        let other_name = "invalid peer certificate: certificate not valid for name \"music.example.com\"; \
                          certificate is only valid for DnsName(\"nas.example.com\")";
        assert_eq!(
            text(io(InvalidData, other_name)),
            "error sending request: invalid peer certificate: certificate not valid"
        );
        assert_eq!(
            text(io(InvalidData, "received corrupt message of type InvalidContentType")),
            format!("error sending request: {SPEAKS_HTTP}")
        );
        // A cause with an address, one that says the same again, and none.
        assert_eq!(text("no route to http://music.example.com/x?p=1".into()), "error sending request");
        assert_eq!(text("error sending request".into()), "error sending request");
        assert_eq!(error_text(&std::fmt::Error), std::fmt::Error.to_string());
    }

    #[test]
    fn only_a_redirect_that_leaves_https_is_refused() {
        let (http, https) = ("http://music.example.com/a", "https://music.example.com/b");
        assert!(leaves_https(https, http));
        assert!(!leaves_https(http, https) && !leaves_https(http, http) && !leaves_https(https, https));
    }

    #[test]
    fn home_is_this_device_the_local_network_and_vpns() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        for home in [
            "127.0.0.1",
            "10.0.2.2",
            "172.16.0.1",
            "172.31.255.1",
            "192.168.1.5",
            "169.254.3.4",
            "100.64.0.1",
            "100.127.255.254",
            "::1",
            "fd7a:115c:a1e0::1",
            "fc00::1",
            "fe80::1",
            "fec0::1",
            "::ffff:192.168.1.5",
        ] {
            assert!(is_home(ip(home)), "{home}");
        }
        for public in [
            "0.0.0.0",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.1",
            "172.32.0.1",
            "172.15.0.1",
            "192.169.0.1",
            "11.0.0.1",
            "2a00:1450::1",
            "2003:c0::1",
            "fe00::1",
            "::",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_home(ip(public)), "{public}");
        }
    }

    #[test]
    fn a_name_is_only_reached_at_its_home_addresses() {
        let at = |ips: &[&str]| -> Vec<SocketAddr> {
            ips.iter().map(|ip| SocketAddr::new(ip.parse().unwrap(), 0)).collect()
        };
        let home = |ips: &[&str]| home_addresses(at(ips).into_iter());
        assert_eq!(home(&["93.184.216.34"]), Err(PUBLIC_HTTP));
        assert_eq!(home(&["2003:c0::1", "192.168.1.5"]), Ok(at(&["192.168.1.5"])));
        assert_eq!(home(&["fd00::5", "192.168.1.5"]), Ok(at(&["fd00::5", "192.168.1.5"])));
    }

    #[test]
    fn a_playlist_entry_is_found_where_it_is_now() {
        let at = |now: &[&str], seen: &[&str], i: &[usize]| {
            locate_entries(now, PlaylistView::whole(&ids(seen)), i)
        };
        assert_eq!(at(&["a", "b", "c"], &["a", "b", "c"], &[2, 1]), Some(vec![2, 1]));
        // Another device removed "a", or added "x" on top: the songs the user chose moved.
        assert_eq!(at(&["b", "c", "d"], &["a", "b", "c", "d"], &[1, 3]), Some(vec![0, 2]));
        assert_eq!(at(&["x", "a", "b"], &["a", "b"], &[1]), Some(vec![2]));
        // The song is gone, or the row was never there.
        assert_eq!(at(&["b", "c"], &["a", "b", "c"], &[0]), None);
        assert_eq!(at(&["a"], &["a"], &[1]), None);
        assert_eq!(at(&[], &["a"], &[0]), None);
        assert_eq!(at(&["a"], &["b"], &[]), Some(vec![]));
    }

    #[test]
    fn a_copy_of_a_song_is_never_taken_for_another() {
        let at = |now: &[&str], seen: &[&str], i: &[usize]| {
            locate_entries(now, PlaylistView::whole(&ids(seen)), i)
        };
        // One copy is gone already (another device, or an own removal whose answer was lost).
        assert_eq!(at(&["b", "a"], &["a", "b", "a"], &[0]), None);
        assert_eq!(at(&["b", "a"], &["a", "b", "a"], &[0, 2]), None);
        // Songs before it are gone: the first copy, although the second is now where the first was.
        assert_eq!(at(&["a", "b", "a"], &["x", "y", "a", "b", "a"], &[2]), Some(vec![0]));
        assert_eq!(at(&["a", "b", "a"], &["x", "y", "a", "b", "a"], &[4, 2]), Some(vec![2, 0]));
        // A song on top: the second copy stays the second.
        assert_eq!(at(&["z", "a", "b", "a"], &["a", "b", "a"], &[2]), Some(vec![3]));
        // Another copy on top: it can't be told which one is meant. At the end it can.
        assert_eq!(at(&["a", "a", "b"], &["a", "b"], &[0]), None);
        assert_eq!(at(&["a", "b", "a"], &["a", "b"], &[0]), Some(vec![0]));
        // A view that still loads: "a" could be a copy the user doesn't see yet.
        let seen = ids(&["a", "b"]);
        let part = PlaylistView { songs: &seen, more: Some("next") };
        assert_eq!(locate_entries(&["b", "a"], part, &[0]), None);
    }

    /// Small random playlists with many copies, changed at random elsewhere: what is found is the entry the
    /// user chose, never another copy.
    #[test]
    fn a_chosen_entry_is_found_or_refused_for_any_change() {
        let mut seed = 1u64;
        let mut dice = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        let (mut found, mut refused) = (0, 0);
        for _ in 0..50_000 {
            // (song, which entry it is).
            let then: Vec<(&str, usize)> = (0..1 + dice(6)).map(|i| (["a", "b", "c"][dice(3)], i)).collect();
            let mut chosen: Vec<usize> = (0..then.len()).filter(|_| dice(3) == 0).collect();
            if dice(2) == 0 {
                chosen.reverse();
            }
            let (mut now, mut copied) = (then.clone(), false);
            for _ in 0..dice(4) {
                match dice(3) {
                    0 if !now.is_empty() => drop(now.remove(dice(now.len()))),
                    1 => now.insert(dice(now.len() + 1), ("x", 99)),
                    2 if dice(3) == 0 => {
                        copied = true;
                        now.insert(dice(now.len() + 1), (["a", "b", "c"][dice(3)], 99));
                    }
                    _ => {}
                }
            }
            let seen: Vec<String> = then.iter().map(|(song, _)| song.to_string()).collect();
            let songs: Vec<&str> = now.iter().map(|(song, _)| *song).collect();
            let count = |list: &[(&str, usize)], song: &str| list.iter().filter(|e| e.0 == song).count();
            match locate_entries(&songs, PlaylistView::whole(&seen), &chosen) {
                Some(at) => {
                    found += 1;
                    let hit: Vec<(&str, usize)> = at.iter().map(|i| now[*i]).collect();
                    let wanted: Vec<(&str, usize)> = chosen.iter().map(|i| then[*i]).collect();
                    if copied {
                        // A copy put in where one was taken out can't be told from it; no copy is lost.
                        let song = |list: &[(&str, usize)]| list.iter().map(|e| e.0.to_string()).collect();
                        let (hit, wanted): (Vec<String>, Vec<String>) = (song(&hit), song(&wanted));
                        assert_eq!(hit, wanted, "{then:?} {now:?}");
                        assert!(chosen.iter().all(|i| count(&now, then[*i].0) >= count(&then, then[*i].0)));
                    } else {
                        assert_eq!(hit, wanted, "{then:?} {now:?}");
                    }
                }
                None => {
                    refused += 1;
                    let changed = |i: &usize| count(&now, then[*i].0) != count(&then, then[*i].0);
                    assert!(chosen.iter().any(changed), "refused without a reason: {then:?} {now:?}");
                }
            }
        }
        assert!(found > 10_000 && refused > 1_000, "{found} {refused}");
    }

    #[tokio::test]
    async fn removing_entries_from_a_changed_playlist_never_takes_another_song() {
        // The user saw a, b, c, d; another device removed "a" since.
        let f = Fake { playlist: songs(&["b", "c", "d"]), ..Fake::default() };
        let seen = ids(&["a", "b", "c", "d"]);
        let seen = PlaylistView::whole(&seen);
        assert_eq!(f.remove_playlist_entries("p", seen, &[2]).await.unwrap(), [1]);
        assert_eq!(*f.calls.lock().unwrap(), vec!["remove p [1]"]);
        // A song that is gone: an error, and nothing else is removed in its place.
        let gone = f.remove_playlist_entries("p", seen, &[0, 1]).await.unwrap_err();
        assert!(is_playlist_changed(&gone) && gone.to_string() == PLAYLIST_CHANGED);
        assert!(!is_playlist_changed(&SourceError::Other("something else".into())));
        assert_eq!(f.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_move_goes_beside_the_row_the_user_saw() {
        let to = |now: &[&str], seen: &[&str], from, to| {
            locate_move(now, PlaylistView::whole(&ids(seen)), from, to)
        };
        let seen = ["a", "b", "c", "d"];
        for (from, row) in [(0, 2), (3, 1), (1, 2), (2, 1), (0, 3), (3, 0), (2, 2)] {
            assert_eq!(to(&seen, &seen, from, row), Some((from, row)));
        }
        // "a" is gone: "d" goes before "c", "b" after "d".
        assert_eq!(to(&["b", "c", "d"], &seen, 3, 2), Some((2, 1)));
        assert_eq!(to(&["b", "c", "d"], &seen, 1, 3), Some((0, 2)));
        // The move was done already (its answer was lost): the same again.
        assert_eq!(to(&["a", "b", "d", "c"], &seen, 3, 2), Some((2, 2)));
        // The other copy of "a", and one that can't be told.
        assert_eq!(to(&["x", "a", "b", "a"], &["a", "b", "a"], 2, 1), Some((3, 2)));
        assert_eq!(to(&["b", "a"], &["a", "b", "a"], 2, 1), None);
        // The row it should go to is gone.
        assert_eq!(to(&["b", "c", "d"], &seen, 1, 0), None);
    }

    #[tokio::test]
    async fn moving_in_a_changed_playlist_moves_the_chosen_song() {
        // The user saw a, b, c, d; another device removed "a" since.
        let f = Fake { playlist: songs(&["b", "c", "d"]), ..Fake::default() };
        let seen = ids(&["a", "b", "c", "d"]);
        let seen = PlaylistView::whole(&seen);
        assert_eq!(f.move_playlist_entry("p", seen, 3, 2).await.unwrap(), (2, 1));
        assert_eq!(f.move_playlist_entry("p", seen, 1, 3).await.unwrap(), (0, 2));
        assert_eq!(*f.calls.lock().unwrap(), vec!["move p 2 1", "move p 0 2"]);
        // The song is gone, or it stays where it is: nothing moves.
        assert!(f.move_playlist_entry("p", seen, 0, 2).await.is_err());
        assert_eq!(f.move_playlist_entry("p", seen, 1, 1).await.unwrap(), (0, 0));
        assert_eq!(f.calls.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn sorting_a_changed_playlist_keeps_the_chosen_order_or_changes_nothing() {
        // The user saw a, b, c and wants c, a, b; another device swapped "a" and "b" since.
        let seen = ids(&["a", "b", "c"]);
        let seen = PlaylistView::whole(&seen);
        let f = Fake { playlist: songs(&["b", "a", "c"]), ..Fake::default() };
        f.set_playlist_entries_order("p", seen, &[2, 0, 1]).await.unwrap();
        assert_eq!(*f.calls.lock().unwrap(), vec!["move p 2 0", "move p 2 1"]);
        // Another device added or removed a song, or the order is none: nothing changes.
        for (now, order) in [
            (&["a", "b", "c", "d"][..], &[2, 0, 1][..]),
            (&["a", "b"], &[2, 0, 1]),
            (&["a", "b", "c"], &[2, 0, 0]),
            (&["a", "b", "c"], &[1, 0]),
        ] {
            let f = Fake { playlist: songs(now), ..Fake::default() };
            assert!(f.set_playlist_entries_order("p", seen, order).await.is_err());
            assert!(f.calls.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn artist_query_falls_back_to_the_plain_artist_list() {
        let f = Fake::default();
        let q = ArtistQuery { search: Some("abba".into()), ..Default::default() };
        f.artists_query(&q).await.unwrap();
        assert_eq!(*f.calls.lock().unwrap(), vec!["artists search=Some(\"abba\")"]);
    }
}
