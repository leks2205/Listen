//! How the library pages load from a server: page by page, again after a failure, and each server's
//! lists on their own when switching between them.

mod common;

use async_trait::async_trait;
use iced::Task;
use iced_test::simulator::Simulator;
use listen::Args;
use listen::app::library_extra::ExtraMsg;
use listen::app::list::{FavoritesTab, ListId, ListMsg};
use listen::app::{Listen, Message, Route, ScrollState, SourceHandle};
use listen_core::config::ServerConfig;
use listen_core::model::{
    Album, Artist, Folder, FolderEntry, Genre, ImageRef, Page, Playlist, SearchResults, ServerId, Song,
    SourceKind,
};
use listen_core::settings::GenreTarget;
use listen_source::{
    AlbumQuery, AlbumSort, ArtistQuery, Capabilities, ListQuery, MusicSource, Result, SongQuery, SongSort,
    SourceError, StreamSource,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const SIZE: iced::Size = iced::Size::new(1600.0, 950.0);
/// Everyone on the server; every other one is the artist of an album.
const ARTISTS: usize = 1200;
const ROWS: usize = 450;

/// A server that can be down, and notes what it was asked for.
struct Server {
    id: &'static str,
    down: AtomicBool,
    asked: Mutex<Vec<String>>,
}

impl Server {
    fn answer<T>(&self, what: impl Into<String>, rows: T) -> Result<T> {
        self.asked.lock().unwrap().push(what.into());
        if self.down.load(Ordering::SeqCst) { Err(SourceError::Other("down".into())) } else { Ok(rows) }
    }

    fn page<T>(&self, all: Vec<T>, start: usize, limit: usize) -> Page<T> {
        let total = Some(all.len());
        Page { items: all.into_iter().skip(start).take(limit.min(500)).collect(), start_index: start, total }
    }

    fn artist_row(&self, n: usize) -> Artist {
        Artist {
            id: format!("ar{n}"),
            server_id: ServerId(self.id.into()),
            source: SourceKind::Subsonic,
            name: if n.is_multiple_of(2) {
                format!("{} Band {n:04}", self.id)
            } else {
                format!("{} Guest {n:04}", self.id)
            },
            image: None,
            album_count: None,
            song_count: None,
            favorite: false,
            rating: None,
            biography: None,
            similar: vec![],
        }
    }

    fn album_rows(&self) -> Vec<Album> {
        let row = |n| {
            let name = format!("{} Album {n:04}", self.id);
            Album::new(format!("al{n}"), ServerId(self.id.into()), SourceKind::Subsonic, name)
        };
        (0..ROWS).map(row).collect()
    }

    fn song_rows(&self) -> Vec<Song> {
        let row = |n| {
            let title = format!("{} Song {n:04}", self.id);
            Song::new(format!("so{n}"), ServerId(self.id.into()), SourceKind::Subsonic, title)
        };
        (0..ROWS).map(row).collect()
    }
}

#[async_trait]
impl MusicSource for Server {
    fn kind(&self) -> SourceKind {
        SourceKind::Subsonic
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::ALBUM_ARTISTS | Capabilities::FAVORITE_ITEMS | Capabilities::GENRES
    }
    async fn ping(&self) -> Result<()> {
        Ok(())
    }
    async fn albums(&self, q: &AlbumQuery) -> Result<Page<Album>> {
        // The rows of the Home page are not what these tests look at.
        let what = if q.sort == AlbumSort::Name { "albums" } else { "home" };
        self.answer(format!("{what} {}", q.start), self.page(self.album_rows(), q.start, q.limit))
    }
    async fn album(&self, _: &str) -> Result<Album> {
        Err(SourceError::NotFound)
    }
    async fn artists(&self, q: &ListQuery) -> Result<Page<Artist>> {
        self.artists_query(&ArtistQuery { start: q.start, limit: q.limit, ..Default::default() }).await
    }
    async fn artists_query(&self, q: &ArtistQuery) -> Result<Page<Artist>> {
        let of_album = |n: &usize| !q.album_artists || n.is_multiple_of(2);
        let all = (0..ARTISTS).filter(of_album).map(|n| self.artist_row(n)).collect();
        let what = if q.album_artists { "album artists" } else { "artists" };
        self.answer(format!("{what} {}", q.start), self.page(all, q.start, q.limit))
    }
    async fn artist(&self, _: &str) -> Result<Artist> {
        self.answer("artist", self.artist_row(0))
    }
    async fn artist_albums(&self, _: &str) -> Result<Vec<Album>> {
        Ok(vec![])
    }
    async fn top_songs(&self, _: &Artist, _: usize) -> Result<Vec<Song>> {
        Ok(vec![])
    }
    async fn songs(&self, q: &SongQuery) -> Result<Page<Song>> {
        let what = match q.sort {
            _ if q.favorites_only => "favorites",
            SongSort::Name => "songs",
            _ => "home",
        };
        self.answer(format!("{what} {}", q.start), self.page(self.song_rows(), q.start, q.limit))
    }
    async fn genres(&self) -> Result<Vec<Genre>> {
        let name = format!("{} Rock", self.id);
        self.answer(
            "genres",
            vec![Genre { id: name.clone(), name, album_count: Some(1), song_count: Some(1) }],
        )
    }
    async fn folder(&self, id: Option<&str>) -> Result<Folder> {
        let sub = format!("{} Folder", self.id);
        let folders = if id.is_none() { vec![FolderEntry { id: sub.clone(), name: sub }] } else { vec![] };
        let id = id.unwrap_or_default().to_string();
        self.answer("folder", Folder { name: id.clone(), id, parent_id: None, folders, songs: vec![] })
    }
    async fn favorite_albums(&self) -> Result<Vec<Album>> {
        self.answer("favorite albums", self.album_rows())
    }
    async fn favorite_artists(&self) -> Result<Vec<Artist>> {
        self.answer("favorite artists", vec![self.artist_row(0)])
    }
    async fn random_songs(&self, _: usize, _: Option<&str>) -> Result<Vec<Song>> {
        Ok(vec![])
    }
    async fn search(&self, _: &str, _: usize) -> Result<SearchResults> {
        Ok(SearchResults::default())
    }
    async fn playlists(&self) -> Result<Vec<Playlist>> {
        self.answer("playlists", vec![])
    }
    async fn playlist_songs(&self, _: &str) -> Result<Vec<Song>> {
        self.answer("playlist", self.song_rows())
    }
    async fn set_favorite(&self, _: &[String], _: bool) -> Result<()> {
        Ok(())
    }
    async fn stream(&self, _: &Song) -> Result<StreamSource> {
        Err(SourceError::Unsupported)
    }
    fn image_url(&self, _: &ImageRef, _: u32) -> Option<String> {
        None
    }
}

/// Runs a task and returns the messages it produced.
fn run(task: Task<Message>) -> Vec<Message> {
    use iced::futures::StreamExt;
    let Some(mut stream) = iced_runtime::task::into_stream(task) else { return vec![] };
    tokio::runtime::Runtime::new().unwrap().block_on(async move {
        let mut out = Vec::new();
        while let Some(action) = stream.next().await {
            if let iced_runtime::Action::Output(m) = action {
                out.push(m);
            }
        }
        out
    })
}

fn settle(s: &mut Listen, m: Message) {
    common::settle(s, m, 3, run);
}

fn open(s: &mut Listen, route: Route) {
    settle(s, Message::Navigate(route));
}

/// The app signed in to servers of these names, the first one shown.
fn app<const N: usize>(names: [&'static str; N]) -> (Listen, [Arc<Server>; N]) {
    let (mut s, _) = Listen::boot(&Args { ephemeral: true, ..Args::default() });
    let _ = s.update(Message::WindowResized(SIZE));
    s.config.servers = names
        .iter()
        .map(|n| ServerConfig {
            id: ServerId((*n).into()),
            name: (*n).into(),
            kind: SourceKind::Subsonic,
            url: format!("https://{n}.example"),
            username: "me".into(),
        })
        .collect();
    let servers =
        names.map(|id| Arc::new(Server { id, down: AtomicBool::new(false), asked: Mutex::new(vec![]) }));
    for server in &servers {
        settle(&mut s, Message::Connected(ServerId(server.id.into()), Ok(SourceHandle(server.clone()))));
    }
    (s, servers)
}

/// What the server was asked since the last call, without the Home rows.
fn asked(server: &Server) -> Vec<String> {
    let mut all = std::mem::take(&mut *server.asked.lock().unwrap());
    all.retain(|a| !a.starts_with("home"));
    all
}

fn down(server: &Server, down: bool) {
    server.down.store(down, Ordering::SeqCst);
    asked(server);
}

fn shows(s: &Listen, text: &str) -> bool {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), SIZE, s.view());
    ui.find(text).is_ok()
}

/// The list is scrolled to its end.
fn scroll_down(s: &mut Listen, id: &ListId) {
    let end = ScrollState { offset: 1_000_000.0, height: 700.0, width: 1300.0 };
    settle(s, Message::List(ListMsg::Scrolled(id.clone(), end)));
}

#[test]
fn artist_lists_go_on_past_the_first_500() {
    let (mut s, [nd]) = app(["nd"]);
    asked(&nd);
    open(&mut s, Route::Artists);
    assert!(shows(&s, "nd Band 0000") && shows(&s, "500+ artists"));
    assert_eq!(asked(&nd), ["artists 0"], "one page is enough for the first screen");
    scroll_down(&mut s, &ListId::Artists);
    scroll_down(&mut s, &ListId::Artists);
    assert_eq!(asked(&nd), ["artists 500", "artists 1000"]);
    assert_eq!(s.list_data_len(&ListId::Artists), Some(ARTISTS));
    assert!(shows(&s, "1200 artists"));
    scroll_down(&mut s, &ListId::Artists);
    assert!(asked(&nd).is_empty(), "everyone is there");
}

#[test]
fn artists_lists_the_guests_and_album_artists_only_those_with_albums() {
    let (mut s, [nd]) = app(["nd"]);
    asked(&nd);
    open(&mut s, Route::AlbumArtists);
    assert!(shows(&s, "nd Band 0000") && !shows(&s, "nd Guest 0001"));
    open(&mut s, Route::Artists);
    assert!(shows(&s, "nd Band 0000") && shows(&s, "nd Guest 0001"));
    assert_eq!(asked(&nd), ["album artists 0", "artists 0"]);
    // Each list goes on where it was, without the rows of the other.
    scroll_down(&mut s, &ListId::Artists);
    open(&mut s, Route::AlbumArtists);
    scroll_down(&mut s, &ListId::AlbumArtists);
    assert_eq!(asked(&nd), ["artists 500", "artists 1000", "album artists 500"]);
    assert_eq!(s.list_data_len(&ListId::Artists), Some(ARTISTS));
    assert_eq!(s.list_data_len(&ListId::AlbumArtists), Some(ARTISTS / 2));
    assert!(shows(&s, "600 artists"));
}
