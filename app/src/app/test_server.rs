//! A music server for tests: what it holds can change behind the app's back, and it can refuse changes.

use super::*;
use iced::futures::{StreamExt, stream};
use listen_core::model::{Artist, Page, SearchResults};
use listen_source::{AlbumQuery, Capabilities, ItemKind, ListQuery, SourceError, StreamSource};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub(crate) struct Server {
    pub playlists: Mutex<Vec<(Playlist, Vec<Song>)>>,
    /// It refuses every change.
    pub refuses: AtomicBool,
    /// It refuses the changes whose text in `told` starts like this.
    pub refuses_to: Mutex<Option<&'static str>>,
    /// The changes asked for, in the order they arrived.
    pub told: Mutex<Vec<String>>,
    /// The changes made, in the order they were done.
    pub done: Mutex<Vec<String>>,
    /// How long the next changes take, in milliseconds (then 5).
    pub takes: Mutex<Vec<u64>>,
    /// The playlists with an uploaded cover.
    pub covers: Mutex<Vec<String>>,
    /// Smart playlists nobody has read yet: the server lists them without songs.
    pub unread: Mutex<Vec<String>>,
    /// How often lyrics were asked for.
    pub lyrics_asked: AtomicUsize,
}

pub(crate) const ID: &str = "nd";

/// A song of the server; its title is its id.
pub(crate) fn song(id: &str) -> Song {
    let mut song = demo::album_songs(0).remove(0);
    song.id = id.into();
    song.title = id.into();
    song.server_id = ServerId(ID.into());
    (song.favorite, song.rating) = (false, None);
    song
}

pub(crate) fn playlist(id: &str) -> Playlist {
    let mut playlist = demo::navidrome_playlist().playlist;
    playlist.id = id.into();
    playlist.name = id.into();
    playlist.server_id = ServerId(ID.into());
    playlist.editable = true;
    playlist
}

impl Server {
    /// The ids of a playlist's songs, as they are now.
    pub fn ids(&self, playlist: &str) -> Vec<String> {
        let all = self.playlists.lock().unwrap();
        let songs = all.iter().find(|(p, _)| p.id == playlist).map(|(_, songs)| songs.clone());
        songs.unwrap_or_default().into_iter().map(|s| s.id).collect()
    }

    /// Changes the songs of a playlist, as another client would.
    pub fn change(&self, playlist: &str, change: impl FnOnce(&mut Vec<Song>)) {
        let mut all = self.playlists.lock().unwrap();
        change(&mut all.iter_mut().find(|(p, _)| p.id == playlist).expect("the playlist exists").1);
    }

    /// A change arrives. Others can come in between, as over a network.
    async fn told(&self, what: String) -> listen_source::Result<()> {
        self.told.lock().unwrap().push(what.clone());
        let takes = self.takes.lock().unwrap().pop().unwrap_or(5);
        tokio::time::sleep(Duration::from_millis(takes)).await;
        let refused = self.refuses_to.lock().unwrap().is_some_and(|start| what.starts_with(start));
        if refused || self.refuses.load(Ordering::SeqCst) {
            return Err(SourceError::Network("down".into()));
        }
        self.done.lock().unwrap().push(what);
        Ok(())
    }
}

/// The app connected to a [`Server`] with the playlist "p" of these songs, which is open.
pub(crate) fn connected(songs: &[&str]) -> (Listen, Arc<Server>) {
    let (mut s, _) = Listen::boot(&crate::Args { ephemeral: true, ..crate::Args::default() });
    // Lyrics come from the test server only, nothing is asked on the internet.
    s.config.settings.lyrics.sources.clear();
    let server = Arc::new(Server {
        playlists: Mutex::new(vec![(playlist("p"), songs.iter().map(|id| song(id)).collect())]),
        refuses: false.into(),
        refuses_to: Mutex::default(),
        told: Mutex::default(),
        done: Mutex::default(),
        takes: Mutex::default(),
        covers: Mutex::default(),
        unread: Mutex::default(),
        lyrics_asked: AtomicUsize::default(),
    });
    let id = ServerId(ID.into());
    s.sources.insert(id.clone(), server.clone());
    s.source = Some(server.clone());
    s.config.servers = vec![ServerConfig {
        id: id.clone(),
        name: "Test".into(),
        kind: SourceKind::Subsonic,
        url: String::new(),
        username: "me".into(),
    }];
    s.config.active_server = Some(id);
    s.library.playlists = vec![playlist("p")];
    let open = s.open_playlist("p".into());
    run(&mut s, open);
    (s, server)
}

/// Runs `task` and what follows from its answers, until nothing is left to do.
pub(crate) fn run(s: &mut Listen, task: Task<Message>) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        let mut running = stream::SelectAll::new();
        running.extend(iced_runtime::task::into_stream(task));
        // Timers of notices go on longer than the test.
        while let Ok(Some(action)) = tokio::time::timeout(Duration::from_millis(200), running.next()).await {
            if let iced_runtime::Action::Output(message) = action {
                running.extend(iced_runtime::task::into_stream(s.update(message)));
            }
        }
    });
}

/// Whether `task` puts the cursor into the first field of the dialog on screen, which has to be there.
pub(crate) fn focuses_first_field(s: &Listen, task: Task<Message>) -> bool {
    use iced::advanced::widget::operation::Focusable;
    struct Field(bool);
    impl Focusable for Field {
        fn is_focused(&self) -> bool {
            self.0
        }
        fn focus(&mut self) {
            self.0 = true;
        }
        fn unfocus(&mut self) {
            self.0 = false;
        }
    }
    let id = crate::ui::first_field();
    let mut ui = iced_test::simulator::Simulator::with_size(
        iced::Settings::default(),
        iced::Size::new(1200.0, 800.0),
        s.view(),
    );
    if ui.find(iced_test::selector::id(id.clone())).is_err() {
        return false;
    }
    let mut field = Field(false);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
    rt.block_on(async {
        let mut actions = iced_runtime::task::into_stream(task).expect("something to do");
        while let Ok(Some(action)) = tokio::time::timeout(Duration::from_millis(200), actions.next()).await {
            if let iced_runtime::Action::Widget(mut operation) = action {
                operation.focusable(Some(&id), iced::Rectangle::default(), &mut field);
            }
        }
    });
    field.0
}

/// The texts of the notices on screen.
pub(crate) fn notices(s: &Listen) -> Vec<String> {
    s.overlay.toasts.iter().map(|t| t.message.clone()).collect()
}

#[async_trait::async_trait]
impl MusicSource for Server {
    fn kind(&self) -> SourceKind {
        SourceKind::Subsonic
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::all() - Capabilities::PLAYLIST_RECOMMENDATIONS
    }
    async fn ping(&self) -> listen_source::Result<()> {
        Ok(())
    }
    async fn albums(&self, _: &AlbumQuery) -> listen_source::Result<Page<Album>> {
        Err(SourceError::Unsupported)
    }
    /// The songs of the playlist with this id, as an album.
    async fn album(&self, id: &str) -> listen_source::Result<Album> {
        Ok(Album { songs: self.playlist_songs(id).await?, ..demo::albums().remove(0) })
    }
    async fn artists(&self, _: &ListQuery) -> listen_source::Result<Page<Artist>> {
        Err(SourceError::Unsupported)
    }
    async fn artist(&self, _: &str) -> listen_source::Result<Artist> {
        Err(SourceError::NotFound)
    }
    async fn artist_albums(&self, _: &str) -> listen_source::Result<Vec<Album>> {
        Ok(vec![])
    }
    async fn top_songs(&self, _: &Artist, _: usize) -> listen_source::Result<Vec<Song>> {
        Ok(vec![])
    }
    async fn songs(&self, _: &SongQuery) -> listen_source::Result<Page<Song>> {
        Err(SourceError::Unsupported)
    }
    async fn random_songs(&self, _: usize, _: Option<&str>) -> listen_source::Result<Vec<Song>> {
        Ok(vec![])
    }
    async fn search(&self, _: &str, _: usize) -> listen_source::Result<SearchResults> {
        Ok(SearchResults::default())
    }
    async fn playlists(&self) -> listen_source::Result<Vec<Playlist>> {
        let unread = self.unread.lock().unwrap();
        let counted = |p: &Playlist| Playlist {
            song_count: if unread.contains(&p.id) { Some(0) } else { p.song_count },
            ..p.clone()
        };
        Ok(self.playlists.lock().unwrap().iter().map(|(p, _)| counted(p)).collect())
    }
    async fn create_playlist(&self, name: &str, songs: &[String]) -> listen_source::Result<Playlist> {
        self.told(format!("create {name}")).await?;
        let songs = songs.iter().map(|id| song(id)).collect();
        self.playlists.lock().unwrap().push((playlist(name), songs));
        Ok(playlist(name))
    }
    async fn update_playlist(
        &self,
        id: &str,
        update: &listen_source::PlaylistUpdate,
    ) -> listen_source::Result<()> {
        self.told(format!("update {id}")).await?;
        for (p, _) in self.playlists.lock().unwrap().iter_mut().filter(|(p, _)| p.id == id) {
            p.name = update.name.clone().unwrap_or(p.name.clone());
            p.description = update.comment.clone().or(p.description.clone());
            p.public = update.public.unwrap_or(p.public);
        }
        Ok(())
    }
    async fn delete_playlist(&self, id: &str) -> listen_source::Result<()> {
        self.told(format!("delete {id}")).await?;
        self.playlists.lock().unwrap().retain(|(p, _)| p.id != id);
        Ok(())
    }
    async fn playlist_marks(&self) -> listen_source::Result<listen_source::PlaylistMarks> {
        let uploaded_covers = self.covers.lock().unwrap().clone();
        Ok(listen_source::PlaylistMarks { uploaded_covers, ..Default::default() })
    }
    async fn upload_playlist_image(&self, id: &str, _: &[u8], _: &str) -> listen_source::Result<()> {
        self.told(format!("cover {id}")).await?;
        self.covers.lock().unwrap().push(id.into());
        Ok(())
    }
    async fn delete_playlist_image(&self, id: &str) -> listen_source::Result<()> {
        self.told(format!("no cover {id}")).await?;
        self.covers.lock().unwrap().retain(|c| c != id);
        Ok(())
    }
    async fn playlist_songs(&self, id: &str) -> listen_source::Result<Vec<Song>> {
        tokio::time::sleep(Duration::from_millis(5)).await;
        self.unread.lock().unwrap().retain(|p| p != id);
        let all = self.playlists.lock().unwrap();
        all.iter().find(|(p, _)| p.id == id).map(|(_, songs)| songs.clone()).ok_or(SourceError::NotFound)
    }
    async fn add_to_playlist(&self, id: &str, songs: &[String]) -> listen_source::Result<()> {
        self.told(format!("add {songs:?}")).await?;
        self.change(id, |list| list.extend(songs.iter().map(|id| song(id))));
        Ok(())
    }
    async fn remove_from_playlist(&self, id: &str, indices: &[usize]) -> listen_source::Result<()> {
        self.told(format!("remove {indices:?}")).await?;
        let mut at = indices.to_vec();
        at.sort_unstable();
        self.change(id, |list| at.iter().rev().for_each(|&i| drop(list.remove(i))));
        Ok(())
    }
    async fn set_playlist_order(&self, id: &str, order: &[usize]) -> listen_source::Result<()> {
        self.told(format!("order {order:?}")).await?;
        self.change(id, |list| *list = order.iter().map(|&i| list[i].clone()).collect());
        Ok(())
    }
    async fn set_favorite(&self, ids: &[String], favorite: bool) -> listen_source::Result<()> {
        self.told(format!("song {ids:?} {favorite}")).await
    }
    async fn set_disliked(&self, ids: &[String], disliked: bool) -> listen_source::Result<()> {
        self.told(format!("dislike {ids:?} {disliked}")).await
    }
    async fn set_favorite_items(
        &self,
        kind: ItemKind,
        ids: &[String],
        favorite: bool,
    ) -> listen_source::Result<()> {
        self.told(format!("{kind:?} {ids:?} {favorite}")).await
    }
    async fn set_item_rating(&self, kind: ItemKind, id: &str, stars: u8) -> listen_source::Result<()> {
        self.told(format!("{kind:?} {id} {stars}")).await
    }
    async fn lyrics(&self, song: &Song) -> listen_source::Result<Option<listen_core::model::Lyrics>> {
        self.lyrics_asked.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(5)).await;
        Ok(Some(listen_lyrics::parse_lrc(&format!("[00:01.00]words of {}", song.id))))
    }
    async fn stream(&self, _: &Song) -> listen_source::Result<StreamSource> {
        Err(SourceError::Unsupported)
    }
    fn image_url(&self, _: &ImageRef, _: u32) -> Option<String> {
        None
    }
}
