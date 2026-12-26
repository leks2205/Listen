//! Local music folder backend: scans a directory once on connect, reads tags
//! and cover art with `lofty`, and serves the library from memory.

mod cache;
pub mod details;
mod lyrics;
mod scan;
pub mod tags;

pub use scan::{Scanned, load_cover, scan};

use async_trait::async_trait;
use listen_core::model::{
    Album, Artist, ArtistRef, Genre, ImageRef, Lyrics, Page, Playlist, SearchResults, ServerId, Song,
    SourceKind,
};
use listen_source::{
    AlbumQuery, AlbumSort, Capabilities, ItemDetails, ItemKind, ListQuery, MusicSource, Result, SongQuery,
    SongSort, SortOrder, SourceError, StreamSource,
};
use rand::SeedableRng;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

const UNKNOWN_ARTIST: &str = "Unknown Artist";
const VARIOUS_ARTISTS: &str = "Various Artists";

pub(crate) fn fnv1a(text: &str) -> u64 {
    fnv1a_bytes(text.as_bytes())
}

pub(crate) fn fnv1a_bytes(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3))
}

fn artist_id(name: &str) -> String {
    format!("ar-{:016x}", fnv1a(&name.to_lowercase()))
}

fn file_url(path: &Path) -> Option<String> {
    url::Url::from_file_path(path).ok().map(String::from)
}

struct Track {
    song: Song,
    path: PathBuf,
    added: SystemTime,
    /// Lower-cased "title artist album" for search.
    haystack: String,
}

struct Entry {
    album: Album,
    added: SystemTime,
    /// Indices into `Index::tracks`, in disc/track order.
    tracks: Vec<usize>,
    artist_ids: HashSet<String>,
}

struct Index {
    tracks: Vec<Track>,
    by_id: HashMap<String, usize>,
    albums: Vec<Entry>,
    album_by_id: HashMap<String, usize>,
    artists: Vec<Artist>,
    artist_by_id: HashMap<String, usize>,
    genres: Vec<Genre>,
}

fn refs(names: &[String]) -> Vec<ArtistRef> {
    names.iter().map(|n| ArtistRef { id: Some(artist_id(n)), name: n.clone() }).collect()
}

impl Index {
    fn build(server: &ServerId, files: Vec<Scanned>) -> Self {
        // Group into albums: same album name and album artist; without an album
        // artist, tracks of the same folder (so unrelated "Greatest Hits" stay apart).
        let mut groups: HashMap<(String, String, String), Vec<usize>> = HashMap::new();
        for (i, f) in files.iter().enumerate() {
            let Some(album) = &f.album else { continue };
            let (artist, dir) = match &f.album_artist {
                Some(a) => (a.to_lowercase(), String::new()),
                None => (
                    String::new(),
                    f.path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                ),
            };
            groups.entry((album.to_lowercase(), artist, dir)).or_default().push(i);
        }

        let in_order = |idx: &mut Vec<usize>| {
            idx.sort_by_key(|&i| {
                (files[i].disc.unwrap_or(1), files[i].track.unwrap_or(0), files[i].rel.clone())
            })
        };
        // One id names one album: groups whose ids are equal are merged. The id uses the resolved
        // artist, so in one folder the tracks with an album artist X and those without one whose
        // track artist is X are two groups but one album.
        let mut merged: Vec<(String, String, Vec<usize>)> = Vec::new();
        let mut merged_at: HashMap<String, usize> = HashMap::new();
        let mut group_list: Vec<_> = groups.into_iter().collect();
        group_list.sort_by(|a, b| a.0.cmp(&b.0));
        for ((_, _, _), mut idx) in group_list {
            in_order(&mut idx);
            let first = &files[idx[0]];
            let album_artist = match &first.album_artist {
                Some(a) => a.clone(),
                None => {
                    let distinct: HashSet<String> = idx
                        .iter()
                        .map(|&i| files[i].artists.first().cloned().unwrap_or_else(|| UNKNOWN_ARTIST.into()))
                        .collect();
                    if distinct.len() > 1 {
                        VARIOUS_ARTISTS.to_string()
                    } else {
                        distinct.into_iter().next().unwrap_or_else(|| UNKNOWN_ARTIST.into())
                    }
                }
            };
            let id = format!(
                "al-{:016x}",
                fnv1a(&format!(
                    "{}\u{1}{}\u{1}{}",
                    first.album.as_deref().unwrap_or_default().to_lowercase(),
                    album_artist.to_lowercase(),
                    first.path.parent().map(|p| p.to_string_lossy()).unwrap_or_default()
                ))
            );
            match merged_at.get(&id) {
                Some(&at) => merged[at].2.extend(idx),
                None => {
                    merged_at.insert(id.clone(), merged.len());
                    merged.push((id, album_artist, idx));
                }
            }
        }

        let mut album_of: HashMap<usize, String> = HashMap::new();
        let mut album_cover: HashMap<String, Option<String>> = HashMap::new();
        let mut entries: Vec<(Album, Vec<usize>)> = Vec::with_capacity(merged.len());
        for (id, album_artist, mut idx) in merged {
            in_order(&mut idx);
            let album_name = files[idx[0]].album.clone().unwrap_or_default();
            let cover = idx
                .iter()
                .find_map(|&i| files[i].folder_art.as_ref())
                .or_else(|| idx.iter().find(|&&i| files[i].embedded_art).map(|&i| &files[i].path))
                .and_then(|p| file_url(p));
            let mut genres: Vec<String> = Vec::new();
            for &i in &idx {
                for g in &files[i].genres {
                    if !genres.contains(g) {
                        genres.push(g.clone());
                    }
                }
            }
            for &i in &idx {
                album_of.insert(i, id.clone());
            }
            album_cover.insert(id.clone(), cover.clone());
            let album = Album {
                release_types: Vec::new(),
                id,
                server_id: server.clone(),
                source: SourceKind::Local,
                name: album_name,
                album_artists: refs(&[album_artist]),
                image: cover.map(ImageRef::Url),
                year: idx.iter().find_map(|&i| files[i].year),
                release_type: None,
                genres,
                song_count: Some(idx.len() as u32),
                duration: idx.iter().map(|&i| files[i].duration).sum(),
                favorite: false,
                rating: None,
                play_count: None,
                songs: Vec::new(),
                info: Default::default(),
            };
            entries.push((album, idx));
        }

        // Tracks, in file order; `files` index -> tracks index is the identity.
        // Album ids are unique (merged above).
        let entry_by_id: HashMap<String, usize> =
            entries.iter().enumerate().map(|(i, (album, _))| (album.id.clone(), i)).collect();
        let mut tracks: Vec<Track> = Vec::with_capacity(files.len());
        for (i, f) in files.iter().enumerate() {
            let album_id = album_of.get(&i).cloned();
            let album_artists = album_id
                .as_ref()
                .and_then(|id| entry_by_id.get(id))
                .map(|&i| entries[i].0.album_artists.clone())
                .unwrap_or_default();
            let artist_names: Vec<String> =
                if f.artists.is_empty() { vec![UNKNOWN_ARTIST.into()] } else { f.artists.clone() };
            let image = album_id
                .as_ref()
                .and_then(|id| album_cover.get(id).cloned().flatten())
                .or_else(|| {
                    f.folder_art.as_ref().or(f.embedded_art.then_some(&f.path)).and_then(|p| file_url(p))
                })
                .map(ImageRef::Url);
            let song = Song {
                mbz: Default::default(),
                extra: Default::default(),
                id: format!("{:016x}", fnv1a(&f.rel)),
                server_id: server.clone(),
                source: SourceKind::Local,
                title: f.title.clone(),
                artists: refs(&artist_names),
                album_artists,
                album: f.album.clone(),
                album_id,
                image,
                duration: f.duration,
                track_number: f.track,
                disc_number: f.disc,
                year: f.year,
                genres: f.genres.clone(),
                codec: f.codec.clone(),
                bit_rate: f.bit_rate,
                sample_rate: f.sample_rate,
                bit_depth: f.bit_depth,
                bpm: f.bpm,
                favorite: false,
                rating: None,
                play_count: None,
                gain: f.gain.clone(),
                explicit: false,
                path: None,
                size: None,
                suffix: None,
                channels: None,
                created: None,
                comment: None,
            };
            let haystack =
                format!("{} {} {}", song.title, artist_names.join(" "), f.album.clone().unwrap_or_default())
                    .to_lowercase();
            tracks.push(Track {
                song,
                path: f.path.clone(),
                added: f.modified.unwrap_or(SystemTime::UNIX_EPOCH),
                haystack,
            });
        }
        let by_id: HashMap<String, usize> =
            tracks.iter().enumerate().map(|(i, t)| (t.song.id.clone(), i)).collect();

        let mut albums: Vec<Entry> = entries
            .into_iter()
            .map(|(album, idx)| {
                let mut artist_ids: HashSet<String> =
                    album.album_artists.iter().filter_map(|a| a.id.clone()).collect();
                for &i in &idx {
                    artist_ids.extend(tracks[i].song.artists.iter().filter_map(|a| a.id.clone()));
                }
                let added = idx.iter().map(|&i| tracks[i].added).max().unwrap_or(SystemTime::UNIX_EPOCH);
                Entry { album, added, tracks: idx, artist_ids }
            })
            .collect();
        albums.sort_by_key(|e| e.album.name.to_lowercase());
        let album_by_id = albums.iter().enumerate().map(|(i, e)| (e.album.id.clone(), i)).collect();
        // One pass over the albums; each album's artist ids are a set, so no album
        // is counted twice for the same artist.
        let mut album_count_by_artist: HashMap<&str, u32> = HashMap::new();
        for e in &albums {
            for id in &e.artist_ids {
                *album_count_by_artist.entry(id.as_str()).or_default() += 1;
            }
        }

        // Artists: every name that is a track artist or album artist.
        let mut names: HashMap<String, String> = HashMap::new();
        let mut song_counts: HashMap<String, u32> = HashMap::new();
        for t in &tracks {
            for a in &t.song.artists {
                if let Some(id) = &a.id {
                    names.entry(id.clone()).or_insert_with(|| a.name.clone());
                    *song_counts.entry(id.clone()).or_default() += 1;
                }
            }
        }
        for e in &albums {
            for a in &e.album.album_artists {
                if let Some(id) = &a.id {
                    names.entry(id.clone()).or_insert_with(|| a.name.clone());
                }
            }
        }
        let mut artists: Vec<Artist> = names
            .into_iter()
            .map(|(id, name)| Artist {
                album_count: Some(album_count_by_artist.get(id.as_str()).copied().unwrap_or(0)),
                song_count: song_counts.get(&id).copied(),
                id,
                server_id: server.clone(),
                source: SourceKind::Local,
                name,
                image: None,
                favorite: false,
                rating: None,
                biography: None,
                similar: Vec::new(),
            })
            .collect();
        artists.sort_by_key(|a| a.name.to_lowercase());
        let artist_by_id = artists.iter().enumerate().map(|(i, a)| (a.id.clone(), i)).collect();

        let mut genre_map: HashMap<String, (HashSet<String>, u32)> = HashMap::new();
        for t in &tracks {
            for g in &t.song.genres {
                let e = genre_map.entry(g.clone()).or_default();
                e.1 += 1;
                if let Some(a) = &t.song.album_id {
                    e.0.insert(a.clone());
                }
            }
        }
        let mut genres: Vec<Genre> = genre_map
            .into_iter()
            .map(|(name, (albums, songs))| Genre {
                id: name.clone(),
                name,
                album_count: Some(albums.len() as u32),
                song_count: Some(songs),
            })
            .collect();
        genres.sort_by_key(|g| g.name.to_lowercase());

        Index { tracks, by_id, albums, album_by_id, artists, artist_by_id, genres }
    }

    fn album_songs(&self, entry: &Entry) -> Vec<Song> {
        entry.tracks.iter().map(|&i| self.tracks[i].song.clone()).collect()
    }
}

fn page<T: Clone>(all: Vec<T>, start: usize, limit: usize) -> Page<T> {
    let total = all.len();
    let items = all.into_iter().skip(start).take(if limit == 0 { usize::MAX } else { limit }).collect();
    Page { items, start_index: start, total: Some(total) }
}

/// `needle` is already lower-cased: the caller hoists that out of its row loop.
fn contains(haystack: &str, needle_lower: &str) -> bool {
    haystack.to_lowercase().contains(needle_lower)
}

/// Scans `root` with this server's persistent tag cache; `full` ignores and
/// rewrites it (a "Full rescan", for editors that preserve modification times).
pub fn scan_cached(server: &ServerId, root: &Path, full: bool) -> Vec<Scanned> {
    let cache = cache::cache_file(server, root);
    scan::scan_with_cache(root, cache.as_deref(), full)
}

/// Deletes every scan cache of this server, for a removed server or a changed local folder
/// path. Takes no root: the old folder may be gone, and the file name of its cache depends on
/// how the path resolved when it was written. Missing cache folders/files are fine.
pub fn forget_cache(server: &ServerId) {
    let Some(dir) = cache::cache_dir() else { return };
    let deleted = cache::forget_in(&dir, server);
    tracing::debug!("removed {deleted} scan caches of {}", server.0);
}

/// A folder on this computer, scanned into memory.
pub struct LocalFolder {
    server_id: ServerId,
    root: PathBuf,
    index: Arc<Index>,
    /// The order of each random list, by its query: the pages after the first go on with it.
    orders: Arc<Mutex<HashMap<String, u64>>>,
}

impl LocalFolder {
    /// The random numbers for a list's `query` (written without its start): the same for every page of it, new
    /// ones for its first page.
    fn order_of(&self, query: String, start: usize) -> StdRng {
        let mut orders = self.orders.lock().unwrap_or_else(|e| e.into_inner());
        if start == 0 {
            if orders.len() > 50 {
                orders.clear();
            }
            orders.insert(query.clone(), rand::random());
        }
        StdRng::seed_from_u64(*orders.entry(query).or_insert_with(rand::random))
    }

    /// Scans `root` (off the async executor); fails if it is not a folder.
    pub async fn connect(server_id: ServerId, root: &str) -> Result<Self> {
        Self::connect_with(server_id, root, false).await
    }

    /// Like [`LocalFolder::connect`], but re-reads every tag and rewrites the cache.
    pub async fn connect_full(server_id: ServerId, root: &str) -> Result<Self> {
        Self::connect_with(server_id, root, true).await
    }

    async fn connect_with(server_id: ServerId, root: &str, full: bool) -> Result<Self> {
        let cache = cache::cache_file(&server_id, Path::new(root.trim()));
        Self::connect_in(server_id, root, full, cache).await
    }

    /// Like [`Self::connect_with`], with the scan cache at `cache` (`None`: no cache). Tests pass a
    /// file inside their temp folder, so they never write into the user's platform cache folder.
    pub(crate) async fn connect_in(
        server_id: ServerId,
        root: &str,
        full: bool,
        cache: Option<PathBuf>,
    ) -> Result<Self> {
        let root = PathBuf::from(root.trim());
        if !root.is_dir() {
            return Err(SourceError::Other(format!("{} is not a folder.", root.display())));
        }
        let (scan_root, id) = (root.clone(), server_id.clone());
        let index = tokio::task::spawn_blocking(move || {
            let started = std::time::Instant::now();
            let files = scan::scan_with_cache(&scan_root, cache.as_deref(), full);
            let scanned = started.elapsed();
            let index = Index::build(&id, files);
            tracing::info!(
                "scanned {} songs in {:?} ({scanned:?} reading tags)",
                index.tracks.len(),
                started.elapsed()
            );
            index
        })
        .await
        .map_err(|e| SourceError::Other(e.to_string()))?;
        Ok(Self { server_id, root, index: Arc::new(index), orders: Default::default() })
    }

    pub fn server_id(&self) -> &ServerId {
        &self.server_id
    }

    pub fn song_count(&self) -> usize {
        self.index.tracks.len()
    }

    fn sorted_songs(&self, query: &SongQuery) -> Vec<Song> {
        let needle = query.search.as_deref().map(str::to_lowercase);
        let mut tracks: Vec<&Track> = self
            .index
            .tracks
            .iter()
            .filter(|t| {
                query.genre.as_ref().is_none_or(|g| t.song.genres.iter().any(|x| x.eq_ignore_ascii_case(g)))
            })
            .filter(|t| needle.as_ref().is_none_or(|s| t.haystack.contains(s)))
            .filter(|_| !query.favorites_only)
            .collect();
        match query.sort {
            SongSort::Name => tracks.sort_by_cached_key(|t| t.song.title.to_lowercase()),
            SongSort::Album => tracks.sort_by_cached_key(|t| {
                (
                    t.song.album.clone().unwrap_or_default().to_lowercase(),
                    t.song.disc_number.unwrap_or(1),
                    t.song.track_number.unwrap_or(0),
                )
            }),
            SongSort::Artist => tracks.sort_by_cached_key(|t| t.song.artist_line().to_lowercase()),
            SongSort::Year => tracks.sort_by_key(|t| t.song.year.unwrap_or(0)),
            SongSort::RecentlyAdded => tracks.sort_by_key(|t| std::cmp::Reverse(t.added)),
            SongSort::Random => {
                let list = format!("{:?}", SongQuery { start: 0, ..query.clone() });
                tracks.shuffle(&mut self.order_of(list, query.start));
            }
            // The rest has no data in a folder.
            _ => {}
        }
        if query.order == SortOrder::Descending && !matches!(query.sort, SongSort::Random) {
            tracks.reverse();
        }
        tracks.into_iter().map(|t| t.song.clone()).collect()
    }

    fn sorted_albums(&self, query: &AlbumQuery) -> Vec<Album> {
        let needle = query.search.as_deref().map(str::to_lowercase);
        let mut albums: Vec<&Entry> = self
            .index
            .albums
            .iter()
            .filter(|e| {
                query.genre.as_ref().is_none_or(|g| e.album.genres.iter().any(|x| x.eq_ignore_ascii_case(g)))
            })
            // Album artists and track artists, as on the artist page (`artist_albums`).
            .filter(|e| query.artist_id.as_ref().is_none_or(|a| e.artist_ids.contains(a)))
            .filter(|e| {
                query.artist_ids.is_empty() || query.artist_ids.iter().any(|a| e.artist_ids.contains(a))
            })
            .filter(|e| {
                needle
                    .as_ref()
                    .is_none_or(|n| contains(&e.album.name, n) || contains(&e.album.artist_line(), n))
            })
            .filter(|_| !query.favorites_only)
            .collect();
        match query.sort {
            AlbumSort::Artist | AlbumSort::AlbumArtist => {
                albums.sort_by_key(|e| e.album.artist_line().to_lowercase())
            }
            AlbumSort::Year => albums.sort_by_key(|e| e.album.year.unwrap_or(0)),
            AlbumSort::RecentlyAdded => albums.sort_by_key(|e| std::cmp::Reverse(e.added)),
            AlbumSort::Random => {
                let list = format!("{:?}", AlbumQuery { start: 0, ..query.clone() });
                albums.shuffle(&mut self.order_of(list, query.start));
            }
            _ => {}
        }
        if query.order == SortOrder::Descending && !matches!(query.sort, AlbumSort::Random) {
            albums.reverse();
        }
        albums.into_iter().map(|e| e.album.clone()).collect()
    }
}

#[async_trait]
impl MusicSource for LocalFolder {
    fn kind(&self) -> SourceKind {
        SourceKind::Local
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::GENRES | Capabilities::ALBUM_ARTISTS | Capabilities::ITEM_DETAILS
    }

    async fn ping(&self) -> Result<()> {
        if self.root.is_dir() {
            Ok(())
        } else {
            Err(SourceError::Other(format!("{} is gone.", self.root.display())))
        }
    }

    fn album_sorts(&self) -> &'static [listen_source::SortOption<AlbumSort>] {
        listen_source::sorting::LOCAL_ALBUMS
    }

    fn song_sorts(&self) -> &'static [listen_source::SortOption<SongSort>] {
        listen_source::sorting::LOCAL_SONGS
    }

    fn artist_sorts(&self) -> &'static [listen_source::SortOption<listen_source::ArtistSort>] {
        listen_source::sorting::LIBRARY_ARTISTS
    }

    fn album_filters(&self) -> listen_source::QueryFilters {
        listen_source::QueryFilters::GENRES
            | listen_source::QueryFilters::ARTISTS
            | listen_source::QueryFilters::YEAR_RANGE
            | listen_source::QueryFilters::MULTI
    }

    fn song_filters(&self) -> listen_source::QueryFilters {
        listen_source::QueryFilters::GENRES
            | listen_source::QueryFilters::YEAR_RANGE
            | listen_source::QueryFilters::MULTI
    }

    fn artist_filters(&self) -> listen_source::QueryFilters {
        listen_source::QueryFilters::empty()
    }

    async fn albums(&self, query: &AlbumQuery) -> Result<Page<Album>> {
        // `sorted_albums` sorted and applied genre, artists and search; the shared pass adds the
        // year range and genre lists (order untouched). Its artist filter knows only album
        // artists, so the artists are cleared for it.
        let rest = AlbumQuery {
            sort: AlbumSort::Id,
            order: SortOrder::Ascending,
            artist_id: None,
            artist_ids: Vec::new(),
            ..query.clone()
        };
        Ok(page(
            listen_source::clientside::albums(self.sorted_albums(query), &rest),
            query.start,
            query.limit,
        ))
    }

    async fn album(&self, id: &str) -> Result<Album> {
        let entry =
            self.index.album_by_id.get(id).map(|&i| &self.index.albums[i]).ok_or(SourceError::NotFound)?;
        let mut album = entry.album.clone();
        album.songs = self.index.album_songs(entry);
        Ok(album)
    }

    async fn artists(&self, query: &ListQuery) -> Result<Page<Artist>> {
        let query = listen_source::ArtistQuery {
            search: query.search.clone(),
            start: query.start,
            limit: query.limit,
            ..Default::default()
        };
        self.artists_query(&query).await
    }

    async fn artists_query(&self, query: &listen_source::ArtistQuery) -> Result<Page<Artist>> {
        let needle = query.search.as_deref().map(str::to_lowercase);
        let of_albums: HashSet<&str> = self
            .index
            .albums
            .iter()
            .flat_map(|e| &e.album.album_artists)
            .filter_map(|a| a.id.as_deref())
            .collect();
        let all: Vec<Artist> = self
            .index
            .artists
            .iter()
            .filter(|a| !query.album_artists || of_albums.contains(a.id.as_str()))
            .filter(|a| needle.as_ref().is_none_or(|n| contains(&a.name, n)))
            .cloned()
            .collect();
        Ok(page(all, query.start, query.limit))
    }

    async fn artist(&self, id: &str) -> Result<Artist> {
        self.index.artist_by_id.get(id).map(|&i| self.index.artists[i].clone()).ok_or(SourceError::NotFound)
    }

    async fn artist_albums(&self, id: &str) -> Result<Vec<Album>> {
        let q = AlbumQuery { sort: AlbumSort::Year, artist_id: Some(id.to_string()), ..Default::default() };
        Ok(self.sorted_albums(&q))
    }

    async fn top_songs(&self, artist: &Artist, count: usize) -> Result<Vec<Song>> {
        Ok(self
            .index
            .tracks
            .iter()
            .filter(|t| t.song.artists.iter().any(|a| a.id.as_deref() == Some(artist.id.as_str())))
            .take(count)
            .map(|t| t.song.clone())
            .collect())
    }

    async fn songs(&self, query: &SongQuery) -> Result<Page<Song>> {
        let rest = SongQuery { sort: SongSort::Id, order: SortOrder::Ascending, ..query.clone() };
        Ok(page(listen_source::clientside::songs(self.sorted_songs(query), &rest), query.start, query.limit))
    }

    async fn random_songs(&self, count: usize, genre: Option<&str>) -> Result<Vec<Song>> {
        let q = SongQuery {
            sort: SongSort::Random,
            genre: genre.map(String::from),
            limit: count,
            ..Default::default()
        };
        Ok(self.sorted_songs(&q).into_iter().take(count).collect())
    }

    async fn genres(&self) -> Result<Vec<Genre>> {
        Ok(self.index.genres.clone())
    }

    async fn search(&self, text: &str, limit: usize) -> Result<SearchResults> {
        let limit = if limit == 0 { usize::MAX } else { limit };
        let songs = self
            .sorted_songs(&SongQuery { search: Some(text.to_string()), ..Default::default() })
            .into_iter()
            .take(limit)
            .collect();
        let albums = self
            .sorted_albums(&AlbumQuery { search: Some(text.to_string()), ..Default::default() })
            .into_iter()
            .take(limit)
            .collect();
        let needle = text.to_lowercase();
        let artists =
            self.index.artists.iter().filter(|a| contains(&a.name, &needle)).take(limit).cloned().collect();
        Ok(SearchResults { songs, albums, artists, playlists: Vec::new() })
    }

    async fn playlists(&self) -> Result<Vec<Playlist>> {
        Ok(Vec::new())
    }

    async fn playlist_songs(&self, _id: &str) -> Result<Vec<Song>> {
        Err(SourceError::NotFound)
    }

    async fn set_favorite(&self, _song_ids: &[String], _favorite: bool) -> Result<()> {
        Err(SourceError::Unsupported)
    }

    async fn stream(&self, song: &Song) -> Result<StreamSource> {
        let track =
            self.index.by_id.get(&song.id).map(|&i| &self.index.tracks[i]).ok_or(SourceError::NotFound)?;
        if !track.path.is_file() {
            return Err(SourceError::NotFound);
        }
        let url = file_url(&track.path).ok_or_else(|| SourceError::Other("invalid path".into()))?;
        Ok(StreamSource::direct(url))
    }

    fn local_path(&self, song: &Song) -> Option<PathBuf> {
        let track = self.index.by_id.get(&song.id).map(|&i| &self.index.tracks[i])?;
        Some(track.path.clone())
    }

    async fn item_details(&self, kind: ItemKind, id: &str) -> Result<ItemDetails> {
        if kind != ItemKind::Song {
            return Ok(ItemDetails::default());
        }
        let path = self
            .index
            .by_id
            .get(id)
            .map(|&i| self.index.tracks[i].path.clone())
            .ok_or(SourceError::NotFound)?;
        tokio::task::spawn_blocking(move || details::song(&path))
            .await
            .map_err(|e| SourceError::Other(e.to_string()))?
            .map_err(SourceError::Other)
    }

    async fn lyrics(&self, song: &Song) -> Result<Option<Lyrics>> {
        let at = *self.index.by_id.get(&song.id).ok_or(SourceError::NotFound)?;
        let path = self.index.tracks[at].path.clone();
        tokio::task::spawn_blocking(move || lyrics::of(&path))
            .await
            .map_err(|e| SourceError::Other(e.to_string()))
    }

    fn image_url(&self, image: &ImageRef, _size: u32) -> Option<String> {
        match image {
            ImageRef::Url(u) => Some(u.clone()),
            ImageRef::Id(_) => None,
        }
    }
}

#[cfg(test)]
mod tests;
