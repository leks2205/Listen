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
    /// What it says when it is down.
    reason: Mutex<&'static str>,
    /// Has a feed for the Home page and none of its other rows.
    feed_only: AtomicBool,
    /// Names a larger total than it returns rows.
    miscounts: AtomicBool,
    /// Answers every page with the first one.
    repeats: AtomicBool,
    asked: Mutex<Vec<String>>,
}

impl Server {
    fn answer<T>(&self, what: impl Into<String>, rows: T) -> Result<T> {
        self.asked.lock().unwrap().push(what.into());
        if self.feed_only.load(Ordering::SeqCst) {
            return Err(SourceError::Unsupported);
        }
        if self.down.load(Ordering::SeqCst) {
            Err(SourceError::Other(self.reason.lock().unwrap().to_string()))
        } else {
            Ok(rows)
        }
    }

    fn page<T>(&self, all: Vec<T>, start: usize, limit: usize) -> Page<T> {
        let total = Some(all.len() + if self.miscounts.load(Ordering::SeqCst) { 3 } else { 0 });
        let start = if self.repeats.load(Ordering::SeqCst) { 0 } else { start };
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
        let genres =
            if self.feed_only.load(Ordering::SeqCst) { Capabilities::empty() } else { Capabilities::GENRES };
        Capabilities::ALBUM_ARTISTS | Capabilities::FAVORITE_ITEMS | genres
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
        let mix = Playlist {
            id: "p".into(),
            server_id: ServerId(self.id.into()),
            source: SourceKind::Subsonic,
            name: format!("{} Mix", self.id),
            description: None,
            owner: None,
            image: None,
            song_count: None,
            duration: Default::default(),
            public: false,
            editable: false,
        };
        self.answer("playlists", vec![mix])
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

fn send(s: &mut Listen, m: Message) {
    common::settle(s, m, 3, run);
}

fn open(s: &mut Listen, route: Route) {
    send(s, Message::Navigate(route));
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
    let servers = names.map(|id| {
        Arc::new(Server {
            id,
            down: AtomicBool::new(false),
            reason: Mutex::new("down"),
            feed_only: AtomicBool::new(false),
            miscounts: AtomicBool::new(false),
            repeats: AtomicBool::new(false),
            asked: Mutex::new(vec![]),
        })
    });
    for server in &servers {
        send(&mut s, Message::Connected(ServerId(server.id.into()), Ok(SourceHandle(server.clone()))));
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

/// The number of rows a page without any claims to have ("0 albums", "0+ albums").
fn count(s: &Listen) -> Option<String> {
    use iced_test::selector::Candidate;
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), SIZE, s.view());
    let count = |c: Candidate<'_>| match c {
        Candidate::Text { content, .. } if content.starts_with("0 ") || content.starts_with("0+") => {
            Some(content.to_string())
        }
        _ => None,
    };
    ui.find(count).ok()
}

/// The list is scrolled to its end.
fn scroll_down(s: &mut Listen, id: &ListId) {
    let end = ScrollState { offset: 1_000_000.0, height: 700.0, width: 1300.0 };
    send(s, Message::List(ListMsg::Scrolled(id.clone(), end)));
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

#[test]
fn a_page_that_failed_says_so_and_loads_when_it_is_opened_again() {
    let (mut s, [nd]) = app(["nd"]);
    s.config.settings.lists.genre_target = GenreTarget::Albums;
    // The page, why it is empty, what it would say when there was nothing, and a row that comes later.
    let pages = [
        (Route::Albums, "Loading albums failed: down", "No albums.", "nd Album 0000"),
        (Route::Tracks, "Loading tracks failed: down", "No tracks.", "nd Song 0000"),
        (Route::AlbumArtists, "Loading artists failed: down", "No artists.", "nd Band 0000"),
        (Route::Artists, "Loading artists failed: down", "No artists.", "nd Band 0000"),
        (Route::Genres, "Loading genres failed: down", "No genres", "nd Rock"),
        (
            Route::Genre("nd Rock".into()),
            "Loading the genre failed: down",
            "No albums in this genre",
            "nd Album 0000",
        ),
        (Route::Favorites, "Loading favorites failed: down", "No favorites yet.", "nd Song 0000"),
        (Route::Folder(None), "Loading the folder failed: down", "Loading…", "nd Folder"),
        (Route::Artist("ar0".into()), "Could not load the artist page: down", "Loading…", "nd Band 0000"),
        (Route::Playlists, "Loading playlists failed: down", "No playlists yet.", "nd Mix"),
        (Route::Playlist("p".into()), "Could not load the playlist: down", "Loading…", "nd Song 0000"),
    ];
    s.library.playlists.clear(); // loaded on connecting
    for (route, failed, empty, row) in pages {
        down(&nd, true);
        open(&mut s, route.clone());
        // The toast about it has its time and goes; the page keeps saying it.
        s.overlay.toasts.clear();
        assert!(shows(&s, failed), "{route:?} says why");
        assert!(!shows(&s, empty), "{route:?} doesn't know that");
        assert_eq!(count(&s), None, "{route:?} doesn't know how many");
        down(&nd, false);
        open(&mut s, Route::Home);
        open(&mut s, route.clone());
        assert!(shows(&s, row) && !shows(&s, failed), "{route:?} loaded: {:?}", asked(&nd));
    }
}

#[test]
fn favorite_albums_and_artists_that_failed_are_not_none() {
    let (mut s, [nd]) = app(["nd"]);
    down(&nd, true);
    open(&mut s, Route::Favorites);
    s.overlay.toasts.clear();
    for (tab, failed) in [
        (FavoritesTab::Albums, "Loading favorite albums failed: down"),
        (FavoritesTab::Artists, "Loading favorite artists failed: down"),
    ] {
        send(&mut s, Message::Extra(ExtraMsg::FavTab(tab)));
        assert!(shows(&s, failed) && !shows(&s, "No favorites yet."));
    }
}

#[test]
fn a_server_that_is_down_is_not_asked_on_every_scroll() {
    let (mut s, [nd]) = app(["nd"]);
    s.config.settings.lists.genre_target = GenreTarget::Tracks;
    for (route, id, next) in [
        (Route::Albums, ListId::Albums, "albums 200"),
        (Route::Tracks, ListId::Songs, "songs 200"),
        (Route::Artists, ListId::Artists, "artists 500"),
        (Route::Genre("nd Rock".into()), ListId::GenreSongs("nd Rock".into()), "songs 200"),
    ] {
        open(&mut s, route.clone());
        down(&nd, true);
        let rows = s.list_data_len(&id);
        scroll_down(&mut s, &id);
        scroll_down(&mut s, &id);
        assert_eq!(asked(&nd), [next], "{route:?}: once");
        assert_eq!(s.list_data_len(&id), rows, "{route:?} keeps what it has");
        // Opened again, the list goes on where it stopped.
        down(&nd, false);
        open(&mut s, Route::Home);
        open(&mut s, route.clone());
        assert_eq!(asked(&nd).first().map(String::as_str), Some(next), "{route:?}");
        assert!(s.list_data_len(&id) > rows, "{route:?}");
    }
}

#[test]
fn a_page_left_for_another_server_while_it_loads_loads_again() {
    let (mut s, [a, _b]) = app(["aa", "bb"]);
    s.config.settings.lists.genre_target = GenreTarget::Albums;
    let switch = |s: &mut Listen, to: &str| send(s, Message::SwitchServer(ServerId(to.into())));
    for (route, id, row, rows) in [
        (Route::Albums, ListId::Albums, "aa Album 0000", 200),
        (Route::Tracks, ListId::Songs, "aa Song 0000", 200),
        (Route::Artists, ListId::Artists, "aa Band 0000", 500),
        (Route::Genre("aa Rock".into()), ListId::Genre("aa Rock".into()), "aa Album 0000", 200),
    ] {
        // The answer takes longer than the visit to the other server.
        let late = s.update(Message::Navigate(route.clone()));
        switch(&mut s, "bb");
        switch(&mut s, "aa");
        assert_eq!(s.route, route);
        assert!(shows(&s, row), "{route:?}: {:?}", asked(&a));
        for m in run(late) {
            send(&mut s, m);
        }
        assert_eq!(s.list_data_len(&id), Some(rows), "{route:?}: the late answer adds nothing");
    }
}

#[test]
fn each_server_has_its_own_lists() {
    let (mut s, _) = app(["aa", "bb"]);
    let switch = |s: &mut Listen, to: &str| send(s, Message::SwitchServer(ServerId(to.into())));
    open(&mut s, Route::Folder(None));
    assert!(shows(&s, "aa Folder"));
    open(&mut s, Route::Albums);
    let at = ScrollState { offset: 900.0, height: 700.0, width: 1300.0 };
    send(&mut s, Message::List(ListMsg::Scrolled(ListId::Albums, at)));

    switch(&mut s, "bb");
    open(&mut s, Route::Albums);
    assert_eq!(s.lists.scroll(&ListId::Albums).offset, 0.0, "a new list starts at its top");
    assert!(shows(&s, "bb Album 0000"));
    open(&mut s, Route::Folder(None));
    assert!(shows(&s, "bb Folder") && !shows(&s, "aa Folder"));

    switch(&mut s, "aa");
    open(&mut s, Route::Albums);
    assert_eq!(s.lists.scroll(&ListId::Albums).offset, 900.0, "back where it was left");
}

#[test]
fn home_rows_left_for_another_server_while_they_load_come_on_the_way_back() {
    use listen::app::home::Section;
    let (mut s, [a, _b]) = app(["aa", "bb"]);
    s.config.settings.home.sections = vec![Section::Genres.key().into(), Section::Random.key().into()];
    s.library = Default::default();
    // The feed is there, the rows are not when the other server is opened.
    let _late = s.update(Message::Navigate(Route::Home));
    let _ = s.update(Message::HomeLoaded(vec![]));
    send(&mut s, Message::SwitchServer(ServerId("bb".into())));
    a.asked.lock().unwrap().clear();
    send(&mut s, Message::SwitchServer(ServerId("aa".into())));
    assert!(shows(&s, "aa Album 0000") && shows(&s, "aa Rock"), "{:?}", a.asked.lock().unwrap());
}

#[test]
fn a_list_ends_when_the_server_has_nothing_new_whatever_total_it_names() {
    let lists = [
        (Route::Artists, ListId::Artists, "artists", ARTISTS, 500),
        (Route::AlbumArtists, ListId::AlbumArtists, "album artists", ARTISTS / 2, 500),
        (Route::Albums, ListId::Albums, "albums", ROWS, 200),
        (Route::Tracks, ListId::Songs, "songs", ROWS, 200),
        (Route::Genre("nd Rock".into()), ListId::GenreSongs("nd Rock".into()), "songs", ROWS, 200),
    ];
    for (route, id, what, all, page) in lists {
        let (mut s, [nd]) = app(["nd"]);
        s.config.settings.lists.genre_target = GenreTarget::Tracks;
        nd.miscounts.store(true, Ordering::SeqCst);
        asked(&nd);
        open(&mut s, route.clone());
        for _ in 0..5 {
            scroll_down(&mut s, &id);
        }
        let log = asked(&nd);
        assert_eq!(s.list_data_len(&id), Some(all), "{route:?}: {log:?}");
        let at_the_end = log.iter().filter(|a| **a == format!("{what} {all}")).count();
        assert!(at_the_end <= 1, "{route:?}: {log:?}");
        assert!(!shows(&s, &format!("{all}+ {what}")), "{route:?}: that is all");

        let (mut s, [nd]) = app(["nd"]);
        s.config.settings.lists.genre_target = GenreTarget::Tracks;
        nd.repeats.store(true, Ordering::SeqCst);
        asked(&nd);
        open(&mut s, route.clone());
        for _ in 0..5 {
            scroll_down(&mut s, &id);
        }
        assert_eq!(s.list_data_len(&id), Some(page), "{route:?}: no row twice");
        assert_eq!(asked(&nd), [format!("{what} 0"), format!("{what} {page}")], "{route:?}");
    }
}

#[test]
fn home_says_why_it_is_empty_and_loads_when_it_is_opened_again() {
    let (mut s, [nd]) = app(["nd"]);
    s.library = Default::default();
    // The rows are asked for, but not there yet.
    let _late = s.update(Message::Navigate(Route::Home));
    assert!(shows(&s, "Loading…") && !shows(&s, "Your library looks empty."));

    s.library = Default::default();
    down(&nd, true);
    open(&mut s, Route::Home);
    assert!(shows(&s, "Loading Home failed: down") && !shows(&s, "Your library looks empty."));
    let requests = |server: &Server| std::mem::take(&mut *server.asked.lock().unwrap()).len();
    let first = requests(&nd);
    // Once per visit: nothing asks by itself.
    send(&mut s, Message::Tick);
    assert_eq!(requests(&nd), 0);
    open(&mut s, Route::Albums);
    requests(&nd);
    open(&mut s, Route::Home);
    assert!((1..=first).contains(&requests(&nd)));

    down(&nd, false);
    open(&mut s, Route::Albums);
    open(&mut s, Route::Home);
    assert!(shows(&s, "nd Album 0000") && shows(&s, "nd Rock"), "{:?}", nd.asked.lock().unwrap());
    assert!(!shows(&s, "Loading Home failed: down"));
    requests(&nd);
    open(&mut s, Route::Albums);
    open(&mut s, Route::Home);
    assert_eq!(requests(&nd), 0, "everything is there");
}

#[test]
fn a_long_reason_is_read_whole_in_a_narrow_window() {
    use iced_test::selector::Candidate;
    let (mut s, [nd]) = app(["nd"]);
    *nd.reason.lock().unwrap() =
        "the server answered with an error page instead of the list it was asked for";
    let window = iced::Size::new(500.0, 900.0);
    let _ = s.update(Message::WindowResized(window));
    s.library = Default::default();
    down(&nd, true);
    for route in [Route::Home, Route::Albums, Route::Artists, Route::Playlist("p".into())] {
        open(&mut s, route.clone());
        s.overlay.toasts.clear();
        let _gpu = common::gpu();
        let mut ui = Simulator::with_size(common::iced_settings(), window, s.view());
        let reason = |c: Candidate<'_>| match c {
            Candidate::Text { content, bounds, .. } if content.ends_with("it was asked for") => Some(bounds),
            _ => None,
        };
        let b = ui.find(reason).unwrap_or_else(|_| panic!("{route:?} says why"));
        assert!(b.height > 30.0 && b.x + b.width < window.width, "{route:?}: on several lines: {b:?}");
    }
}

/// The answer of the source's own feed on Home.
fn is_feed(m: &Message) -> bool {
    use listen::app::home::HomeMsg;
    match m {
        Message::ForServer(_, m) => is_feed(m),
        m => matches!(m, Message::HomeLoaded(_) | Message::Home(HomeMsg::FeedFailed(..))),
    }
}

#[test]
fn a_home_row_the_source_does_not_have_is_no_failure() {
    use listen::app::home::Section;
    let rows = [Section::Genres, Section::Random, Section::Playlists];
    for (sections, feature) in rows.iter().map(|r| (vec![r.key().to_string()], false)).chain([(vec![], true)])
    {
        let (mut s, [nd]) = app(["nd"]);
        nd.feed_only.store(true, Ordering::SeqCst);
        s.config.settings.home.sections = sections.clone();
        s.config.settings.home.feature = feature;
        s.library = Default::default();
        asked(&nd);
        // Everything answers but the feed.
        let (feed, others): (Vec<_>, Vec<_>) =
            run(s.update(Message::Navigate(Route::Home))).into_iter().partition(is_feed);
        others.into_iter().for_each(|m| send(&mut s, m));
        let (loading, empty) = (shows(&s, "Loading…"), shows(&s, "Your library looks empty."));
        assert!(loading && !empty, "{sections:?}, feature {feature}: the feed is still under way");
        assert!(!asked(&nd).contains(&"genres".to_string()), "a source without genres is not asked for them");
        // The feed comes, and is empty.
        assert_eq!(feed.len(), 1);
        feed.into_iter().for_each(|m| send(&mut s, m));
        assert!(shows(&s, "Your library looks empty."), "{sections:?}, feature {feature}");
    }
}

#[test]
fn home_waits_for_its_feed_before_it_says_that_a_row_failed() {
    let (mut s, [nd]) = app(["nd"]);
    s.config.settings.home.sections = vec![listen::app::home::Section::Random.key().into()];
    s.library = Default::default();
    down(&nd, true);
    let (feed, others): (Vec<_>, Vec<_>) =
        run(s.update(Message::Navigate(Route::Home))).into_iter().partition(is_feed);
    others.into_iter().for_each(|m| send(&mut s, m));
    assert!(shows(&s, "Loading…") && !shows(&s, "Loading Home failed: down"));
    feed.into_iter().for_each(|m| send(&mut s, m));
    assert!(shows(&s, "Loading Home failed: down"));
}
