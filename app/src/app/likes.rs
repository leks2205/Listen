//! Hearts, stars and follows. Every button, menu, key and remote goes through [`Listen::set_marks`]: each
//! list that shows the item changes at once, the server is told, and a refusal takes it back everywhere.
//! A list with songs, albums or artists of its own belongs in `songs_mut`, `albums_mut` or `artists_mut`.

use super::library_extra::{ExtraMsg, remember_removed};
use super::list::{FavoritesTab, ListId};
use super::menu::MenuMsg;
use super::*;
use listen_source::{Capabilities, ItemKind};
use std::collections::HashMap;
use std::time::Instant;

/// What is marked.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Item {
    pub kind: ItemKind,
    pub server: ServerId,
    pub id: String,
}

impl Item {
    pub fn song(s: &Song) -> Self {
        Self { kind: ItemKind::Song, server: s.server_id.clone(), id: s.id.clone() }
    }
    pub fn album(a: &Album) -> Self {
        Self { kind: ItemKind::Album, server: a.server_id.clone(), id: a.id.clone() }
    }
    pub fn artist(a: &Artist) -> Self {
        Self { kind: ItemKind::Artist, server: a.server_id.clone(), id: a.id.clone() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// Liked, saved to the library or followed.
    Heart(bool),
    /// 0: not rated.
    Stars(u8),
}

impl Mark {
    /// The value a copy of the item has.
    fn of(self, heart: bool, stars: Option<u8>) -> Mark {
        match self {
            Mark::Heart(_) => Mark::Heart(heart),
            Mark::Stars(_) => Mark::Stars(stars.unwrap_or(0)),
        }
    }

    fn put(self, heart: &mut bool, stars: &mut Option<u8>) {
        match self {
            Mark::Heart(on) => *heart = on,
            Mark::Stars(n) => *stars = (n > 0).then_some(n),
        }
    }
}

/// The row of an item that goes to the favorites without having been there.
const NO_ROW: usize = usize::MAX;

/// An item's heart or its stars: they change independently.
type Key = (Item, std::mem::Discriminant<Mark>);

/// A change on its way. The next one waits for the answer, so the server ends with the last click.
#[derive(Debug)]
struct Sent {
    mark: Mark,
    wanted: Mark,
}

/// The last a server said about an item, or what was clicked since.
#[derive(Debug, Clone, Copy)]
struct Known {
    mark: Mark,
    clicked: Option<Instant>,
}

/// An answer that comes this soon after a click can have been on its way before it.
const CLICK_COUNTS: Duration = Duration::from_secs(30);

/// How many favorites are read at most.
pub(super) const ALL_FAVORITES: usize = 5000;

#[derive(Debug, Default)]
pub struct Likes {
    sent: HashMap<Key, Sent>,
    /// Songs from the history and the downloads carry older hearts or none: they get these.
    known: HashMap<Key, Known>,
}

/// A song's heart and stars in the file of the last known ones.
#[derive(serde::Serialize, serde::Deserialize)]
struct Saved {
    server: ServerId,
    id: String,
    heart: Option<bool>,
    stars: Option<u8>,
}

impl Likes {
    /// The hearts and stars known when Listen ended the last time.
    pub fn load(file: &std::path::Path) -> Self {
        let saved: Vec<Saved> = listen_core::files::load_json(file);
        let mut likes = Self::default();
        for Saved { server, id, heart, stars } in saved {
            let item = Item { kind: ItemKind::Song, server, id };
            for mark in heart.map(Mark::Heart).into_iter().chain(stars.map(Mark::Stars)) {
                likes.know(item.clone(), mark, None);
            }
        }
        likes
    }

    /// Writes the known hearts and stars of the songs `keep` accepts.
    pub fn save(&self, file: &std::path::Path, keep: impl Fn(&Item) -> bool) -> std::io::Result<()> {
        let mut songs: HashMap<&Item, Saved> = HashMap::new();
        for ((item, _), known) in &self.known {
            if item.kind != ItemKind::Song || !keep(item) {
                continue;
            }
            let (server, id) = (item.server.clone(), item.id.clone());
            let saved = songs.entry(item).or_insert(Saved { server, id, heart: None, stars: None });
            match known.mark {
                Mark::Heart(on) => saved.heart = Some(on),
                Mark::Stars(n) => saved.stars = Some(n),
            }
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let songs: Vec<Saved> = songs.into_values().collect();
        listen_core::files::write_atomic(file, &serde_json::to_vec(&songs)?)
    }

    /// The server was removed.
    pub fn forget(&mut self, server: &ServerId) {
        self.known.retain(|(item, _), _| item.server != *server);
    }

    fn know(&mut self, item: Item, mark: Mark, clicked: Option<Instant>) {
        self.known.insert((item, std::mem::discriminant(&mark)), Known { mark, clicked });
    }

    /// Notes what a server says. Returns whether that is new.
    fn learn(&mut self, item: &Item, mark: Mark) -> bool {
        let key = (item.clone(), std::mem::discriminant(&mark));
        let known = self.known.get(&key);
        let clicked = known.and_then(|k| k.clicked).is_some_and(|at| at.elapsed() < CLICK_COUNTS);
        if clicked || self.sent.contains_key(&key) || known.is_some_and(|k| k.mark == mark) {
            return false;
        }
        self.known.insert(key, Known { mark, clicked: None });
        true
    }

    /// Songs read from this computer get the last known hearts and stars.
    pub fn refresh(&self, songs: &mut [Song]) {
        if self.known.is_empty() {
            return;
        }
        for s in songs {
            let item = Item::song(s);
            for kind in [Mark::Heart(false), Mark::Stars(0)] {
                if let Some(known) = self.known.get(&(item.clone(), std::mem::discriminant(&kind))) {
                    known.mark.put(&mut s.favorite, &mut s.rating);
                }
            }
        }
    }
}

impl Listen {
    /// Likes or unlikes a song.
    pub(super) fn set_song_favorite(&mut self, song: &Song, favorite: bool) -> Task<Message> {
        self.set_songs_favorite(std::iter::once(song), favorite)
    }

    /// Likes or unlikes songs.
    pub(super) fn set_songs_favorite<'a>(
        &mut self,
        songs: impl Iterator<Item = &'a Song>,
        favorite: bool,
    ) -> Task<Message> {
        let songs: Vec<&Song> = songs.filter(|s| self.sources.contains_key(&s.server_id)).collect();
        let items: Vec<Item> = songs.iter().map(|s| Item::song(s)).collect();
        if favorite {
            // A song no list holds still goes to the Favorites page.
            let mut held = vec![false; items.len()];
            self.visit(&items, &mut |i, _, _| held[i] = true);
            for (song, _) in songs.iter().zip(held).filter(|(_, held)| !held) {
                remember_removed(&mut self.extra.removed_songs, (NO_ROW, Song::clone(song)));
            }
        }
        self.set_marks(items, Mark::Heart(favorite))
    }

    /// Rates a song (0 clears); sources without ratings (YouTube Music) ignore it.
    pub(super) fn rate_song(&mut self, song: &Song, stars: u8) -> Task<Message> {
        self.rate_songs(std::iter::once(song), stars)
    }

    pub(super) fn rate_songs<'a>(
        &mut self,
        songs: impl Iterator<Item = &'a Song>,
        stars: u8,
    ) -> Task<Message> {
        let rated = songs.filter(|s| s.source != SourceKind::YouTubeMusic);
        self.set_items_rating(rated.map(Item::song).collect(), stars)
    }

    /// Favourites or un-favourites an album or artist.
    pub fn set_item_favorite(
        &mut self,
        kind: ItemKind,
        server: &ServerId,
        id: &str,
        favorite: bool,
    ) -> Task<Message> {
        self.set_items_favorite(vec![Item { kind, server: server.clone(), id: id.into() }], favorite)
    }

    /// The same for items of one kind.
    pub fn set_items_favorite(&mut self, mut items: Vec<Item>, favorite: bool) -> Task<Message> {
        items.retain(|i| i.kind != ItemKind::Song && (self.demo || self.can_favorite_items(&i.server)));
        self.set_marks(items, Mark::Heart(favorite))
    }

    /// Rates an item (0 clears); sources without ratings ignore it.
    pub fn set_item_rating(
        &mut self,
        kind: ItemKind,
        server: &ServerId,
        id: &str,
        stars: u8,
    ) -> Task<Message> {
        self.set_items_rating(vec![Item { kind, server: server.clone(), id: id.into() }], stars)
    }

    /// The same for items of one kind.
    pub fn set_items_rating(&mut self, mut items: Vec<Item>, stars: u8) -> Task<Message> {
        let rates = |s: &Arc<dyn MusicSource>| {
            s.kind() != SourceKind::YouTubeMusic && s.capabilities().contains(Capabilities::RATINGS)
        };
        items.retain(|i| self.demo || self.sources.get(&i.server).is_some_and(rates));
        self.set_marks(items, Mark::Stars(stars.min(5)))
    }

    /// Shows the change of these items (of one kind) at once and tells the server.
    fn set_marks(&mut self, items: Vec<Item>, mark: Mark) -> Task<Message> {
        // Lists can disagree about an item they loaded at different times.
        let mut before: Vec<(Option<Mark>, bool)> = vec![(None, false); items.len()];
        self.visit(&items, &mut |i, heart, stars| {
            let (before, held) = &mut before[i];
            *held = true;
            *before = before.or(Some(mark.of(*heart, *stars)).filter(|m| *m != mark));
        });
        self.show_marks(&items, mark, false);
        if self.demo {
            return Task::none();
        }
        let unknown = match mark {
            Mark::Heart(on) => Mark::Heart(!on),
            Mark::Stars(_) => Mark::Stars(0),
        };
        let mut sent = Vec::new();
        for (item, (before, held)) in items.into_iter().zip(before) {
            let key = (item.clone(), std::mem::discriminant(&mark));
            match self.likes.sent.get_mut(&key) {
                Some(sent) => sent.wanted = mark,
                None => {
                    let before = before.unwrap_or(if held { mark } else { unknown });
                    sent.push(self.send_mark(item, mark, before));
                }
            }
        }
        Task::batch(sent)
    }

    fn send_mark(&mut self, item: Item, mark: Mark, before: Mark) -> Task<Message> {
        let key = (item.clone(), std::mem::discriminant(&mark));
        self.likes.sent.insert(key, Sent { mark, wanted: mark });
        let source = self.sources.get(&item.server).cloned();
        let Item { kind, server, id } = item.clone();
        Task::perform(
            async move {
                let source = source.ok_or("not connected")?;
                let ids = std::slice::from_ref(&id);
                match (kind, mark) {
                    (ItemKind::Song, Mark::Heart(on)) => source.set_favorite(ids, on).await,
                    (_, Mark::Heart(on)) => source.set_favorite_items(kind, ids, on).await,
                    (_, Mark::Stars(n)) => source.set_item_rating(kind, &id, n).await,
                }
                .map_err(err)
            },
            move |r: Result<(), String>| {
                Message::Extra(match r {
                    Ok(()) => ExtraMsg::Marked(item.clone(), mark),
                    Err(e) => ExtraMsg::Revert {
                        kind,
                        server: server.clone(),
                        id: item.id.clone(),
                        favorite: if let Mark::Heart(on) = before { Some(on) } else { None },
                        rating: if let Mark::Stars(n) = before { Some(n) } else { None },
                        error: match (kind, mark) {
                            (ItemKind::Song, Mark::Heart(_)) => format!("Could not change the like: {e}"),
                            (_, Mark::Heart(_)) => format!("Could not change the favorite: {e}"),
                            (ItemKind::Song, _) => format!("Could not rate the song: {e}"),
                            (ItemKind::Album, _) => format!("Could not rate the album: {e}"),
                            (ItemKind::Artist, _) => format!("Could not rate the artist: {e}"),
                        },
                    },
                })
            },
        )
    }

    /// The server took a change.
    pub(super) fn mark_done(&mut self, item: Item, mark: Mark) -> Task<Message> {
        if let Some(wanted) = self.clicked_since(&item, mark) {
            return self.send_mark(item, wanted, mark);
        }
        // Again: a list can have been loaded since, from before the change.
        self.show_marks(std::slice::from_ref(&item), mark, false);
        let ytm = self.sources.get(&item.server).is_some_and(|s| s.kind() == SourceKind::YouTubeMusic);
        let text = match (mark, ytm, item.kind) {
            (Mark::Stars(0), ..) => "Rating cleared.".to_string(),
            (Mark::Stars(n), ..) => format!("Rated {n} / 5."),
            (Mark::Heart(true), true, ItemKind::Song) => "Added to Liked Music.".into(),
            (Mark::Heart(false), true, ItemKind::Song) => "Removed from Liked Music.".into(),
            (Mark::Heart(true), true, ItemKind::Album) => "Saved to your library.".into(),
            (Mark::Heart(false), true, ItemKind::Album) => "Removed from your library.".into(),
            (Mark::Heart(true), true, ItemKind::Artist) => "Subscribed.".into(),
            (Mark::Heart(false), true, ItemKind::Artist) => "Unsubscribed.".into(),
            (Mark::Heart(true), ..) => "Added to favorites.".into(),
            (Mark::Heart(false), ..) => "Removed from favorites.".into(),
        };
        Task::done(Message::Menu(MenuMsg::Done(Ok(text))))
    }

    /// The server refused a change: it still has `before`.
    pub(super) fn mark_refused(&mut self, item: &Item, before: Mark, error: &str) -> Task<Message> {
        match self.clicked_since(item, before) {
            // Clicked back to that meanwhile: nothing is lost.
            Some(wanted) if wanted == before => return Task::none(),
            Some(wanted) => return self.send_mark(item.clone(), wanted, before),
            None => {}
        }
        self.show_marks(std::slice::from_ref(item), before, true);
        self.toast_error(error.to_string());
        Task::none()
    }

    /// The server took the hearts of these songs along with another change.
    pub(super) fn songs_lost_hearts(&mut self, server: &ServerId, ids: Vec<String>) {
        let song = |id| Item { kind: ItemKind::Song, server: server.clone(), id };
        let items: Vec<Item> = ids.into_iter().map(song).collect();
        self.show_marks(&items, Mark::Heart(false), false);
    }

    /// The change of this kind has its answer. Returns what was clicked while it was on its way.
    fn clicked_since(&mut self, item: &Item, kind: Mark) -> Option<Mark> {
        let sent = self.likes.sent.remove(&(item.clone(), std::mem::discriminant(&kind)))?;
        (sent.wanted != sent.mark).then_some(sent.wanted)
    }

    /// Every loaded copy of the items (of one kind) gets the mark, and the favorites follow. `back`: a refused
    /// change is undone, the item returns to its row.
    fn show_marks(&mut self, items: &[Item], mark: Mark, back: bool) {
        for item in items {
            self.likes.know(item.clone(), mark, Some(Instant::now()));
        }
        if let Mark::Heart(on) = mark {
            self.favorites_follow(items, on, back);
        }
        let same = vec![mark; items.len()];
        self.put_marks(items, &same);
    }

    /// Gives every loaded copy of the items (of one kind) its mark.
    fn put_marks(&mut self, items: &[Item], marks: &[Mark]) {
        let mut changed = false;
        self.visit(items, &mut |i, heart, stars| {
            changed |= marks[i].of(*heart, *stars) != marks[i];
            marks[i].put(heart, stars);
        });
        if changed && items[0].kind == ItemKind::Song {
            // Their rows can be filtered and sorted by it.
            self.album_rows_sync();
            self.playlist_rows_sync();
        }
    }

    /// Notes the hearts and stars of the songs in an answer of a server. The history, the downloads, the queue
    /// and lists read earlier show them too.
    pub(super) fn marks_read(&mut self, message: &Message) {
        let mut new: Vec<(Item, Mark)> = Vec::new();
        let likes = &mut self.likes;
        each_song_read(message, &mut |s| {
            let item = Item::song(s);
            // YouTube Music leaves the heart out of many lists, and has no stars.
            let ytm = s.source == SourceKind::YouTubeMusic;
            let heart = (s.favorite || !ytm).then_some(Mark::Heart(s.favorite));
            let stars = (!ytm).then_some(Mark::Stars(s.rating.unwrap_or(0)));
            for mark in heart.into_iter().chain(stars) {
                if likes.learn(&item, mark) {
                    new.push((item.clone(), mark));
                }
            }
        });
        if let (Message::FavoritesLoaded(Ok(all)), Some(server)) = (message, &self.config.active_server)
            && all.len() < ALL_FAVORITES
        {
            // Every favorite is here: the others are none any more.
            let here: std::collections::HashSet<&str> = all.iter().map(|s| s.id.as_str()).collect();
            let hearts = likes.known.iter().filter(|(_, k)| k.mark == Mark::Heart(true));
            let gone = hearts
                .map(|((item, _), _)| item)
                .filter(|i| i.kind == ItemKind::Song && i.server == *server && !here.contains(i.id.as_str()));
            for item in gone.cloned().collect::<Vec<_>>() {
                if likes.learn(&item, Mark::Heart(false)) {
                    new.push((item, Mark::Heart(false)));
                }
            }
        }
        if !new.is_empty() {
            let (items, marks): (Vec<Item>, Vec<Mark>) = new.into_iter().unzip();
            self.put_marks(&items, &marks);
        }
    }

    /// Keeps what is known of the songs in the history and the downloads for the next start.
    pub(super) fn save_marks(&self) {
        let Some(history) = self.history.path() else { return };
        let played = self.history.entries.iter().map(|e| (&e.server_id, e.song_id.as_str()));
        let downloads = self.offline_store().map(|s| s.entries()).unwrap_or_default();
        let downloads = downloads.iter().map(|e| (&e.song.server_id, e.song.id.as_str()));
        let shown: std::collections::HashSet<(&ServerId, &str)> = played.chain(downloads).collect();
        let saved = self
            .likes
            .save(&history.with_file_name(MARKS_FILE), |i| shown.contains(&(&i.server, i.id.as_str())));
        if let Err(e) = saved {
            tracing::warn!("saving hearts and stars: {e}");
        }
    }

    /// Runs `f` on the heart and the stars of every loaded copy of the items (of one kind), with the place of
    /// the item in `items`. The lists are gone through once, however many items there are.
    fn visit(&mut self, items: &[Item], f: &mut dyn FnMut(usize, &mut bool, &mut Option<u8>)) {
        let Some(kind) = items.first().map(|i| i.kind) else { return };
        let find = Places::of(items);
        match kind {
            ItemKind::Song => self.songs_mut(&mut |s| {
                find.each(&s.server_id, &s.id, |i| f(i, &mut s.favorite, &mut s.rating));
            }),
            ItemKind::Album => self.albums_mut(&mut |a| {
                find.each(&a.server_id, &a.id, |i| f(i, &mut a.favorite, &mut a.rating));
            }),
            ItemKind::Artist => self.artists_mut(&mut |a| {
                find.each(&a.server_id, &a.id, |i| f(i, &mut a.favorite, &mut a.rating));
            }),
        }
    }

    /// Every song a list, page or panel holds.
    fn songs_mut(&mut self, f: &mut dyn FnMut(&mut Song)) {
        self.queue.for_each_song_mut(&mut *f);
        for (kept, ..) in self.library_cache.values_mut() {
            library_songs(kept, f);
        }
        library_songs(&mut self.library, f);
        let artist = &mut self.artist_page;
        let playlist = &mut self.playlist_page;
        let lists = [
            Some(&mut self.album_page.rows),
            Some(&mut playlist.rows),
            playlist.edit.as_mut().map(|e| &mut e.rows),
            Some(&mut playlist.recommended.songs),
            Some(&mut artist.videos),
            artist.favorites.as_mut(),
            artist.rated.as_mut(),
            artist.all_songs.as_mut(),
            Some(&mut artist.personal),
            Some(&mut artist.top_all),
            Some(&mut artist.top_view),
            Some(&mut artist.fav_all),
            Some(&mut artist.fav_view),
            Some(&mut self.search.results.songs),
            Some(&mut self.palette.results.songs),
            self.extra.genre.as_mut().map(|g| &mut g.songs),
            self.extra.folder.as_mut().map(|d| &mut d.songs),
            Some(&mut self.history_view.recent),
            Some(&mut self.history_view.mix),
            Some(&mut self.radio.related.songs),
            Some(&mut self.fs.related),
            Some(&mut self.learn.liked),
            Some(&mut self.learn.songs),
            Some(&mut self.offline.songs),
        ];
        lists.into_iter().flatten().chain(self.lists.detail.values_mut()).flatten().for_each(f);
    }

    /// Every album a list, page or panel holds.
    fn albums_mut(&mut self, f: &mut dyn FnMut(&mut Album)) {
        for (kept, ..) in self.library_cache.values_mut() {
            library_albums(kept, f);
        }
        library_albums(&mut self.library, f);
        let lists = [
            Some(&mut self.artist_page.appears_on),
            Some(&mut self.artist_page.discography),
            Some(&mut self.search.results.albums),
            Some(&mut self.palette.results.albums),
            Some(&mut self.extra.fav_albums),
            self.extra.genre.as_mut().map(|g| &mut g.albums),
        ];
        let more_from = self.album_page.carousels.iter_mut().flatten().map(|c| &mut c.albums);
        let lists = lists.into_iter().flatten().chain(more_from).flatten();
        lists.chain(self.lists.albums.values_mut()).for_each(f);
    }

    /// Every artist a list, page or panel holds.
    fn artists_mut(&mut self, f: &mut dyn FnMut(&mut Artist)) {
        for (kept, ..) in self.library_cache.values_mut() {
            library_artists(kept, f);
        }
        library_artists(&mut self.library, f);
        let lists = [
            &mut self.search.results.artists,
            &mut self.palette.results.artists,
            &mut self.extra.fav_artists,
        ];
        lists.into_iter().flatten().for_each(f);
    }

    /// The Favorites page follows in place: what is not a favorite any more leaves, a new one goes on top.
    fn favorites_follow(&mut self, items: &[Item], on: bool, back: bool) {
        // It shows the active server's.
        let active = self.config.active_server.as_ref();
        let items = items.iter().filter(|i| active.is_none_or(|active| *active == i.server));
        let items: Vec<Item> = items.cloned().collect();
        let Some(kind) = items.first().map(|i| i.kind) else { return };
        let find = Places::of(&items);
        let (tab, changed) = match kind {
            // A page that is not loaded yet is loaded with it on the next visit.
            ItemKind::Song if !self.library.favorites_loaded => return,
            ItemKind::Song => {
                let mut known = vec![None; items.len()];
                self.songs_mut(&mut |x| find.each(&x.server_id, &x.id, |i| keep_first(&mut known[i], x)));
                let (list, gone) = (&mut self.library.favorites, &mut self.extra.removed_songs);
                let same = |s: &Song, i: &Item| s.id == i.id && s.server_id == i.server;
                (FavoritesTab::Songs, follow(list, gone, &items, same, known, on, back))
            }
            ItemKind::Album => {
                let mut known = vec![None; items.len()];
                self.albums_mut(&mut |x| find.each(&x.server_id, &x.id, |i| keep_first(&mut known[i], x)));
                let (list, gone) = (&mut self.extra.fav_albums, &mut self.extra.removed_albums);
                let same = |a: &Album, i: &Item| a.id == i.id && a.server_id == i.server;
                (FavoritesTab::Albums, follow(list, gone, &items, same, known, on, back))
            }
            ItemKind::Artist => {
                let mut known = vec![None; items.len()];
                self.artists_mut(&mut |x| find.each(&x.server_id, &x.id, |i| keep_first(&mut known[i], x)));
                let (list, gone) = (&mut self.extra.fav_artists, &mut self.extra.removed_artists);
                let same = |a: &Artist, i: &Item| a.id == i.id && a.server_id == i.server;
                (FavoritesTab::Artists, follow(list, gone, &items, same, known, on, back))
            }
        };
        if changed {
            // The rows moved: a selection would stand for other items.
            self.lists.reset(&ListId::Favorites(tab));
        }
    }
}

/// The last known hearts and stars, next to the history.
pub(super) const MARKS_FILE: &str = "marks.json";

/// The songs a server just sent.
fn each_song_read(message: &Message, f: &mut dyn FnMut(&Song)) {
    use super::artist_page::ArtistMsg;
    use super::home::{HomeMsg, Items};
    use super::learnable::LearnMsg;
    use super::list::ListMsg;
    use super::palette::PaletteMsg;
    use super::playlists::PlaylistPageMsg;
    use super::radio::RadioMsg;
    let songs: &[Song] = match message {
        Message::AlbumLoaded(Ok(album)) | Message::AlbumForPlay(Ok(album)) => &album.songs,
        Message::List(ListMsg::GroupLoaded(_, Ok(album))) => &album.songs,
        Message::ArtistLoaded(Ok(detail)) => &detail.top_songs,
        Message::PlaylistLoaded(Ok(detail)) => &detail.songs,
        Message::PlaylistMore(_, Ok((songs, _))) => songs,
        Message::SongsLoaded(_, Ok(page)) => &page.items,
        Message::SearchLoaded(_, Ok(found)) | Message::Palette(PaletteMsg::Loaded(_, Ok(found))) => {
            &found.songs
        }
        Message::Extra(ExtraMsg::FolderLoaded(_, Ok(folder)) | ExtraMsg::TreeChildren(_, Ok(folder))) => {
            &folder.songs
        }
        Message::Home(HomeMsg::Section { result: Ok(Items::Songs(songs)), .. }) => songs,
        Message::FavoritesLoaded(Ok(songs))
        | Message::AutoDjLoaded(Ok(songs))
        | Message::Artist(
            ArtistMsg::Videos(_, Ok(songs))
            | ArtistMsg::Favorites(_, Ok(songs))
            | ArtistMsg::AllSongs(_, Ok(songs)),
        )
        | Message::Extra(ExtraMsg::GenreSongs { result: Ok(songs), .. })
        | Message::Learn(LearnMsg::Liked(Ok(songs)))
        | Message::List(ListMsg::DetailLoaded(_, Ok(songs)))
        | Message::Menu(MenuMsg::Songs(_, Ok(songs)) | MenuMsg::SongsUnconfirmed(_, Ok(songs)))
        | Message::PlaylistPage(PlaylistPageMsg::Recommended(_, Ok(songs)))
        | Message::Radio(RadioMsg::RelatedLoaded(_, Ok(songs))) => songs,
        _ => return,
    };
    songs.iter().for_each(f);
}

/// Finds the items a row stands for.
struct Places<'a> {
    items: &'a [Item],
    by_id: HashMap<&'a str, Vec<usize>>,
}

impl<'a> Places<'a> {
    fn of(items: &'a [Item]) -> Self {
        let mut by_id: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, item) in items.iter().enumerate() {
            by_id.entry(&item.id).or_default().push(i);
        }
        Self { items, by_id }
    }

    fn each(&self, server: &ServerId, id: &str, mut f: impl FnMut(usize)) {
        // Each answer of the server is about one item: cheaper to compare than to look up.
        if let [item] = self.items {
            if item.id == id && item.server == *server {
                f(0);
            }
            return;
        }
        let same_id = self.by_id.get(id).into_iter().flatten().copied();
        same_id.filter(|&i| self.items[i].server == *server).for_each(f);
    }
}

// A library is on the pages, or kept for the return to its server.

fn library_songs(lib: &mut Library, f: &mut dyn FnMut(&mut Song)) {
    let lists = [
        Some(&mut lib.songs),
        Some(&mut lib.favorites),
        lib.album.as_mut().map(|a| &mut a.songs),
        lib.playlist.as_mut().map(|p| &mut p.songs),
        lib.artist.as_mut().map(|a| &mut a.top_songs),
    ];
    let home = lib.home.iter_mut().map(|shelf| &mut shelf.songs);
    let rows = lib.home_state.rows.values_mut().map(|row| &mut row.songs);
    lists.into_iter().flatten().chain(home).chain(rows).flatten().for_each(f);
}

fn library_albums(lib: &mut Library, f: &mut dyn FnMut(&mut Album)) {
    let lists = [
        Some(&mut lib.albums),
        lib.artist.as_mut().map(|a| &mut a.albums),
        Some(&mut lib.home_state.feature.albums),
    ];
    let home = lib.home.iter_mut().map(|shelf| &mut shelf.albums);
    let rows = lib.home_state.rows.values_mut().map(|row| &mut row.albums);
    let lists = lists.into_iter().flatten().chain(home).chain(rows).flatten();
    lists.chain(&mut lib.album).for_each(f);
}

fn library_artists(lib: &mut Library, f: &mut dyn FnMut(&mut Artist)) {
    let lists = lib.artists.rows.iter_mut().chain(&mut lib.album_artists.rows);
    lists.chain(lib.artist.as_mut().map(|d| &mut d.artist)).for_each(f);
}

fn keep_first<T: Clone>(found: &mut Option<T>, x: &T) {
    found.get_or_insert_with(|| x.clone());
}

/// Puts items into a list of favorites or takes them out. Returns whether the list changed.
///
/// `gone` keeps what left, with its row as if nothing in `gone` had left: many can be on their way to the
/// server, and those it refuses come back in any order. An item without a row has [`NO_ROW`].
fn follow<T>(
    list: &mut Vec<T>,
    gone: &mut Vec<(usize, T)>,
    items: &[Item],
    same: impl Fn(&T, &Item) -> bool,
    known: Vec<Option<T>>,
    on: bool,
    back: bool,
) -> bool {
    let mut changed = false;
    let mut free: Vec<usize> = gone.iter().map(|(row, _)| *row).collect();
    free.sort_unstable();
    for (item, known) in items.iter().zip(known) {
        let at = list.iter().position(|x| same(x, item));
        if !on {
            let Some(at) = at else { continue };
            let row = free.iter().fold(at, |row, f| if *f <= row { row + 1 } else { row });
            free.insert(free.partition_point(|f| *f < row), row);
            remember_removed(gone, (row, list.remove(at)));
        } else {
            if at.is_some() {
                continue;
            }
            let kept = gone.iter().rposition(|(_, x)| same(x, item)).map(|i| gone.remove(i));
            let Some((row, x)) = kept.or_else(|| Some((NO_ROW, known?))) else { continue };
            let above = gone.iter_mut().map(|(r, _)| r).filter(|r| **r < row);
            if back && row != NO_ROW {
                list.insert((row - above.count()).min(list.len()), x);
            } else {
                // On top: its old row closes, and what was above it moves down.
                above.for_each(|r| *r += 1);
                list.insert(0, x);
            }
        }
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use crate::app::album_page::{AlbumPageMsg, Carousel};
    use crate::app::artist_page::ArtistMsg;
    use crate::app::home::{Section, SectionRow};
    use crate::app::library_extra::GenreView;
    use crate::app::list::{FavoritesTab, ListId, ListMsg, SearchTab};
    use crate::app::test_server::{Server, connected, notices, run, song};
    use crate::app::{ArtistDetail, Listen, Message};
    use listen_core::model::{Album, Artist, Folder, ServerId, Song};
    use listen_source::{HomeShelf, ItemKind};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    const SEARCH: ListId = ListId::Search(SearchTab::Songs);
    const FAVORITES: ListId = ListId::Favorites(FavoritesTab::Songs);

    fn album() -> Album {
        let mut a = crate::demo::albums().remove(0);
        (a.id, a.server_id) = ("a".into(), ServerId("nd".into()));
        (a.favorite, a.rating, a.songs) = (false, None, vec![]);
        a
    }

    fn artist() -> Artist {
        Artist {
            id: "r".into(),
            server_id: ServerId("nd".into()),
            source: listen_core::model::SourceKind::Subsonic,
            name: "R".into(),
            image: None,
            album_count: None,
            song_count: None,
            favorite: false,
            rating: None,
            biography: None,
            similar: vec![],
        }
    }

    /// Song "1", album "a" and artist "r" are in every list the app has. The favorites hold "x", "y" and "z".
    fn everywhere() -> (Listen, Arc<Server>) {
        let (mut s, server) = connected(&["1", "2"]);
        let songs = || vec![song("1"), song("2")];
        s.queue.set(songs(), 0);
        let albums = || vec![album()];
        s.library.albums = albums();
        s.library.album = Some(Album { songs: songs(), ..album() });
        s.album_rows_sync();
        s.album_page.carousels = vec![Some(Carousel { title: String::new(), albums: albums(), genre: None })];
        s.library.songs = songs();
        s.library.artists.rows = vec![artist()];
        s.library.album_artists.rows = vec![artist()];
        s.library.artist = Some(ArtistDetail { artist: artist(), albums: albums(), top_songs: songs() });
        let page = &mut s.artist_page;
        (page.appears_on, page.videos, page.personal) = (albums(), songs(), songs());
        (page.favorites, page.rated, page.all_songs) = (Some(songs()), Some(songs()), Some(songs()));
        s.refresh_views();
        s.library.home =
            vec![HomeShelf { title: String::new(), albums: albums(), playlists: vec![], songs: songs() }];
        let row = SectionRow { albums: albums(), songs: songs(), ..SectionRow::default() };
        s.library.home_state.rows.insert(Section::Random, row);
        s.library.home_state.feature.albums = albums();
        s.search.results.songs = songs();
        s.search.results.albums = albums();
        s.search.results.artists = vec![artist()];
        s.palette.results = s.search.results.clone();
        s.extra.genre = Some(GenreView { albums: albums(), songs: songs(), ..GenreView::default() });
        s.extra.folder = Some(Folder {
            id: "f".into(),
            name: "f".into(),
            parent_id: None,
            folders: vec![],
            songs: songs(),
        });
        let key = (ServerId("nd".into()), "a".to_string());
        s.lists.detail.insert(key.clone(), songs());
        s.lists.albums.insert(key, album());
        s.history_view.recent = songs();
        s.history_view.mix = songs();
        s.playlist_page.recommended.songs = songs();
        s.radio.related.songs = songs();
        s.fs.related = songs();
        s.learn.songs = songs();
        s.offline.songs = songs();
        s.library.favorites =
            ["x", "y", "z"].map(|id| Song { favorite: true, rating: Some(2), ..song(id) }).into();
        s.library.favorites_loaded = true;
        (s, server)
    }

    /// The lists where song "1" is, with its heart and stars.
    fn song_shown(s: &Listen) -> Vec<(&'static str, bool, Option<u8>)> {
        let artist = &s.artist_page;
        let playing: Vec<Song> = s.queue.iter().map(|i| i.song.clone()).collect();
        let lists: Vec<(&str, &[Song])> = vec![
            ("queue", &playing),
            ("tracks", &s.library.songs),
            ("album", &s.library.album.as_ref().unwrap().songs),
            ("album page", &s.album_page.rows),
            ("playlist", &s.library.playlist.as_ref().unwrap().songs),
            ("playlist page", s.playlist_rows("p")),
            ("recommended", &s.playlist_page.recommended.songs),
            ("artist top", &s.library.artist.as_ref().unwrap().top_songs),
            ("artist top page", &artist.top_view),
            ("artist videos", &artist.videos),
            ("artist favorites", &artist.fav_view),
            ("artist rated", artist.rated.as_ref().unwrap()),
            ("artist all", artist.all_songs.as_ref().unwrap()),
            ("artist personal", &artist.personal),
            ("home feed", &s.library.home[0].songs),
            ("home row", &s.library.home_state.rows[&Section::Random].songs),
            ("search", &s.search.results.songs),
            ("palette", &s.palette.results.songs),
            ("genre", &s.extra.genre.as_ref().unwrap().songs),
            ("folder", &s.extra.folder.as_ref().unwrap().songs),
            ("album detail", s.lists.detail.values().next().unwrap()),
            ("recently played", &s.history_view.recent),
            ("mix", &s.history_view.mix),
            ("related", &s.radio.related.songs),
            ("fullscreen related", &s.fs.related),
            ("learnable", &s.learn.songs),
            ("downloads", &s.offline.songs),
        ];
        let one = |list: &[Song]| list.iter().find(|x| x.id == "1").map(|x| (x.favorite, x.rating));
        lists
            .into_iter()
            .map(|(name, list)| {
                let (heart, stars) = one(list).unwrap_or_else(|| panic!("song 1 is not in {name}"));
                (name, heart, stars)
            })
            .collect()
    }

    fn album_shown(s: &Listen) -> Vec<(&'static str, bool, Option<u8>)> {
        let home = &s.library.home_state;
        let lists: Vec<(&str, &Album)> = vec![
            ("albums", &s.library.albums[0]),
            ("album page", s.library.album.as_ref().unwrap()),
            ("more from", &s.album_page.carousels[0].as_ref().unwrap().albums[0]),
            ("artist", &s.library.artist.as_ref().unwrap().albums[0]),
            ("appears on", &s.artist_page.appears_on[0]),
            ("discography", &s.artist_page.discography[0]),
            ("home feed", &s.library.home[0].albums[0]),
            ("home row", &home.rows[&Section::Random].albums[0]),
            ("home feature", &home.feature.albums[0]),
            ("search", &s.search.results.albums[0]),
            ("palette", &s.palette.results.albums[0]),
            ("genre", &s.extra.genre.as_ref().unwrap().albums[0]),
            ("album group", s.lists.albums.values().next().unwrap()),
        ];
        lists.into_iter().map(|(name, a)| (name, a.favorite, a.rating)).collect()
    }

    fn artist_shown(s: &Listen) -> Vec<(&'static str, bool, Option<u8>)> {
        let lists = [
            ("artists", &s.library.artists.rows[0]),
            ("album artists", &s.library.album_artists.rows[0]),
            ("artist page", &s.library.artist.as_ref().unwrap().artist),
            ("search", &s.search.results.artists[0]),
            ("palette", &s.palette.results.artists[0]),
        ];
        lists.into_iter().map(|(name, a)| (name, a.favorite, a.rating)).collect()
    }

    /// The lists that do not show this heart and these stars.
    fn wrong(
        shown: Vec<(&'static str, bool, Option<u8>)>,
        heart: bool,
        stars: Option<u8>,
    ) -> Vec<(&'static str, bool, Option<u8>)> {
        shown.into_iter().filter(|(_, h, r)| (*h, *r) != (heart, stars)).collect()
    }

    fn favorites(s: &Listen) -> Vec<&str> {
        s.library.favorites.iter().map(|x| x.id.as_str()).collect()
    }

    fn refuse(server: &Server) {
        server.refuses.store(true, Ordering::SeqCst);
    }

    #[test]
    fn a_heart_and_stars_show_in_every_list_with_the_song() {
        let (mut s, _) = everywhere();
        let heart = s.update(Message::List(ListMsg::Favorite(SEARCH, 0)));
        assert_eq!(wrong(song_shown(&s), true, None), [], "at once");
        assert_eq!(favorites(&s), ["1", "x", "y", "z"]);
        run(&mut s, heart);
        let stars = s.update(Message::List(ListMsg::Rate(SEARCH, 0, 4)));
        assert_eq!(wrong(song_shown(&s), true, Some(4)), [], "at once");
        run(&mut s, stars);
        assert_eq!(wrong(song_shown(&s), true, Some(4)), []);
        // The second click takes it back instead of sending the same again.
        let heart = s.update(Message::List(ListMsg::Favorite(SEARCH, 0)));
        run(&mut s, heart);
        assert_eq!(wrong(song_shown(&s), false, Some(4)), []);
        assert_eq!(favorites(&s), ["x", "y", "z"]);
    }

    #[test]
    fn a_refused_heart_or_rating_of_a_song_goes_back_everywhere() {
        let (mut s, server) = everywhere();
        refuse(&server);
        let heart = s.update(Message::List(ListMsg::Favorite(SEARCH, 0)));
        let stars = s.update(Message::List(ListMsg::Rate(SEARCH, 0, 4)));
        run(&mut s, iced::Task::batch([heart, stars]));
        assert_eq!(wrong(song_shown(&s), false, None), []);
        assert_eq!(favorites(&s), ["x", "y", "z"]);
        let said = notices(&s);
        assert!(said.iter().any(|n| n.starts_with("Could not change the like")), "{said:?}");
        assert!(said.iter().any(|n| n.starts_with("Could not rate the song")), "{said:?}");
    }

    #[test]
    fn a_song_the_server_keeps_as_a_favorite_comes_back_to_its_place() {
        let (mut s, server) = everywhere();
        refuse(&server);
        let task = s.update(Message::List(ListMsg::Favorite(FAVORITES, 1)));
        assert_eq!(favorites(&s), ["x", "z"], "gone at once");
        run(&mut s, task);
        assert_eq!(favorites(&s), ["x", "y", "z"]);
        assert!(s.library.favorites[1].favorite);
    }

    #[test]
    fn albums_and_artists_show_it_everywhere_and_go_back_when_refused() {
        let clicks = [
            Message::AlbumPage(AlbumPageMsg::Favorite),
            Message::AlbumPage(AlbumPageMsg::Rate(3)),
            Message::Artist(ArtistMsg::ToggleFavorite),
            Message::Artist(ArtistMsg::Rate(3)),
        ];
        let (mut s, server) = everywhere();
        for click in clicks.clone() {
            let task = s.update(click);
            run(&mut s, task);
        }
        assert_eq!(wrong(album_shown(&s), true, Some(3)), []);
        assert_eq!(wrong(artist_shown(&s), true, Some(3)), []);
        assert_eq!((s.extra.fav_albums.len(), s.extra.fav_artists.len()), (1, 1));
        // The same clicks take it all back; the server refuses.
        refuse(&server);
        for click in clicks {
            let task = s.update(click);
            run(&mut s, task);
        }
        assert_eq!(wrong(album_shown(&s), true, Some(3)), []);
        assert_eq!(wrong(artist_shown(&s), true, Some(3)), []);
        assert_eq!((s.extra.fav_albums.len(), s.extra.fav_artists.len()), (1, 1));
    }

    #[test]
    fn a_library_kept_for_the_return_to_its_server_shows_it_too() {
        let (mut s, server) = everywhere();
        let home = ServerId("nd".into());
        let mut other = s.config.servers[0].clone();
        other.id = ServerId("other".into());
        s.config.servers.push(other.clone());
        // Another server is browsed while the queue plays on.
        let _ = s.activate(other.id, server);
        let playing = s.queue.current().unwrap().song.clone();
        let heart = s.set_song_favorite(&playing, true);
        let follow = s.set_item_favorite(ItemKind::Artist, &home, "r", true);
        let stars = s.set_item_rating(ItemKind::Album, &home, "a", 3);
        run(&mut s, iced::Task::batch([heart, follow, stars]));
        let kept = &s.library_cache[&home].0;
        assert!(kept.songs[0].favorite);
        assert_eq!(kept.albums[0].rating, Some(3));
        assert!(kept.artists.rows[0].favorite && kept.album_artists.rows[0].favorite);
    }

    #[test]
    fn many_songs_liked_at_once_go_back_one_by_one_when_refused() {
        use crate::app::menu::{MenuAction, MenuMsg, MenuTarget};
        let (mut s, server) = everywhere();
        let songs = [song("1"), song("2"), Song { favorite: true, ..song("x") }];
        let open = |s: &mut Listen, songs: &[Song]| {
            let _ = s.update(Message::Menu(MenuMsg::Open(MenuTarget::songs(songs))));
        };
        open(&mut s, &songs);
        let task = s.update(Message::Menu(MenuMsg::Do(MenuAction::Favorite(true))));
        assert_eq!(wrong(song_shown(&s), true, None), [], "at once");
        assert_eq!(favorites(&s), ["2", "1", "x", "y", "z"]);
        run(&mut s, task);
        let mut told = server.told.lock().unwrap().clone();
        told.sort();
        assert_eq!(told, [r#"song ["1"] true"#, r#"song ["2"] true"#], "one was liked already");
        assert_eq!(wrong(song_shown(&s), true, None), []);
        // Now the server refuses.
        refuse(&server);
        let liked = s.library.songs.clone();
        open(&mut s, &liked);
        let task = s.update(Message::Menu(MenuMsg::Do(MenuAction::Favorite(false))));
        assert_eq!(favorites(&s), ["x", "y", "z"]);
        run(&mut s, task);
        assert_eq!(wrong(song_shown(&s), true, None), []);
        let mut back = favorites(&s);
        back.sort();
        assert_eq!(back, ["1", "2", "x", "y", "z"]);
    }

    #[test]
    fn the_last_click_counts_whichever_answer_comes_first() {
        let (mut s, server) = everywhere();
        // The first change takes long, the second is quick.
        *server.takes.lock().unwrap() = vec![1, 40];
        let on = s.update(Message::List(ListMsg::Favorite(SEARCH, 0)));
        let off = s.update(Message::List(ListMsg::Favorite(SEARCH, 0)));
        run(&mut s, iced::Task::batch([on, off]));
        assert_eq!(server.done.lock().unwrap().last().unwrap(), r#"song ["1"] false"#);
        assert_eq!(wrong(song_shown(&s), false, None), []);
        assert_eq!(favorites(&s), ["x", "y", "z"]);
        assert_eq!(notices(&s), ["Removed from favorites."]);
    }

    #[test]
    fn a_refused_click_does_not_undo_the_one_after_it() {
        let (mut s, server) = everywhere();
        let on = s.update(Message::List(ListMsg::Favorite(SEARCH, 0)));
        let off = s.update(Message::List(ListMsg::Favorite(SEARCH, 0)));
        refuse(&server);
        run(&mut s, iced::Task::batch([on, off]));
        assert_eq!(wrong(song_shown(&s), false, None), []);
        assert_eq!(favorites(&s), ["x", "y", "z"]);
    }

    #[test]
    fn songs_of_the_history_keep_the_heart_when_another_one_was_played() {
        let (mut s, _) = everywhere();
        let entry = |id: &str, at| listen_core::history::Entry::new(&song(id), at);
        let now = listen_core::history::now_secs();
        s.history.entries = vec![entry("1", now - 60)];
        s.refresh_history_views();
        let task = s.update(Message::List(ListMsg::Favorite(SEARCH, 0)));
        run(&mut s, task);
        s.history.entries.push(entry("2", now));
        s.refresh_history_views();
        let hearts: Vec<_> = s.history_view.recent.iter().map(|x| (x.id.as_str(), x.favorite)).collect();
        assert_eq!(hearts, [("2", false), ("1", true)]);
    }

    #[test]
    fn a_list_loaded_while_the_change_is_on_its_way_shows_it_too() {
        let (mut s, _) = everywhere();
        let task = s.update(Message::List(ListMsg::Favorite(SEARCH, 0)));
        // Read from the server before the heart arrived there.
        s.extra.genre.as_mut().unwrap().songs = vec![song("1")];
        s.library.favorites.retain(|x| x.id != "1");
        run(&mut s, task);
        assert_eq!(wrong(song_shown(&s), true, None), []);
        assert_eq!(favorites(&s), ["1", "x", "y", "z"]);
    }

    #[test]
    fn many_favorites_the_server_keeps_come_back_to_their_rows() {
        let ids: Vec<String> = (0..60).map(|i| i.to_string()).collect();
        let page: Vec<Song> = ids.iter().map(|id| Song { favorite: true, ..song(id) }).collect();
        let (mut s, server) = connected(&[]);
        refuse(&server);
        // The answers come in any order.
        *server.takes.lock().unwrap() = (0..50).map(|i| 5 + i * 7 % 40).collect();
        s.library.favorites = page.clone();
        s.library.favorites_loaded = true;
        let some: Vec<Song> = page.iter().skip(5).step_by(2).cloned().collect();
        let first = s.set_songs_favorite(some.iter(), false);
        assert_eq!(favorites(&s).len(), 60 - some.len());
        // Two more, one at a time, while those are on their way.
        let second = s.set_song_favorite(&page[4], false);
        let third = s.set_song_favorite(&page[2], false);
        run(&mut s, iced::Task::batch([first, second, third]));
        assert_eq!(favorites(&s), ids);
    }

    #[test]
    fn many_songs_no_list_holds_all_go_to_the_favorites() {
        let (mut s, _) = everywhere();
        let new: Vec<Song> = (100..125).map(|i| song(&i.to_string())).collect();
        let task = s.set_songs_favorite(new.iter(), true);
        run(&mut s, task);
        assert_eq!(favorites(&s).len(), 3 + new.len());
    }

    /// What the history and the downloads show: songs as an older run left them.
    fn old_copies(s: &mut Listen) {
        s.history_view.recent = vec![song("1")];
        s.offline.songs = vec![Song { favorite: true, rating: Some(1), ..song("2") }];
        s.queue.set(vec![song("1")], 0);
    }

    fn heart_of(songs: &[Song]) -> (bool, Option<u8>) {
        (songs[0].favorite, songs[0].rating)
    }

    #[test]
    fn songs_of_the_history_get_the_hearts_the_server_sends() {
        let (mut s, server) = connected(&[]);
        old_copies(&mut s);
        let read = vec![Song { favorite: true, rating: Some(4), ..song("1") }, song("2")];
        let album = Album { songs: read.clone(), ..album() };
        let _ = s.update(Message::AlbumLoaded(Ok(album)));
        assert_eq!(heart_of(&s.history_view.recent), (true, Some(4)));
        assert_eq!(heart_of(&s.offline.songs), (false, None), "taken back elsewhere");
        assert!(s.queue.current().unwrap().song.favorite);
        // Rows built later have it too.
        let mut again = vec![song("1"), Song { favorite: true, ..song("2") }];
        s.likes.refresh(&mut again);
        assert_eq!((heart_of(&again), again[1].favorite), ((true, Some(4)), false));
        assert!(server.told.lock().unwrap().is_empty());
        // What was clicked just now counts more than an answer that can be older.
        let task = s.set_song_favorite(&read[0], false);
        let _ = s.update(Message::FavoritesLoaded(Ok(vec![read[0].clone()])));
        assert!(!s.history_view.recent[0].favorite);
        run(&mut s, task);
        let _ = s.update(Message::FavoritesLoaded(Ok(vec![read[0].clone()])));
        assert!(!s.history_view.recent[0].favorite);
    }

    #[test]
    fn a_song_that_is_no_favorite_any_more_loses_its_heart_when_the_favorites_are_read() {
        let (mut s, _) = connected(&[]);
        old_copies(&mut s);
        let liked = Song { favorite: true, ..song("1") };
        let _ = s.update(Message::PlaylistMore(s.library.playlist_gen, Ok((vec![liked], None))));
        assert!(s.history_view.recent[0].favorite);
        let _ = s.update(Message::FavoritesLoaded(Ok(vec![])));
        assert!(!s.history_view.recent[0].favorite);
    }

    #[test]
    fn a_song_of_the_history_can_be_taken_from_the_favorites() {
        use crate::app::menu::{MenuAction, MenuTarget};
        let (mut s, server) = connected(&[]);
        old_copies(&mut s);
        let task = s.menu_extra(MenuAction::Favorite(false), MenuTarget::songs(&[song("1")]));
        run(&mut s, task);
        assert_eq!(*server.done.lock().unwrap(), [r#"song ["1"] false"#]);
    }

    #[test]
    fn hearts_of_the_history_are_known_at_the_next_start_without_the_server() {
        let dir = std::env::temp_dir().join(format!("listen-marks-{}", std::process::id()));
        let file = dir.join("marks.json");
        let (mut s, _) = connected(&[]);
        let read = ["1", "2", "3"].map(|id| Song { favorite: true, rating: Some(3), ..song(id) });
        let _ = s.update(Message::FavoritesLoaded(Ok(read.to_vec())));
        let of_the_history = |i: &super::Item| i.id != "3";
        s.likes.save(&file, of_the_history).unwrap();
        let next = super::Likes::load(&file);
        let mut songs = ["1", "2", "3"].map(song);
        next.refresh(&mut songs);
        assert_eq!(songs.map(|s| (s.favorite, s.rating)), [(true, Some(3)), (true, Some(3)), (false, None)]);
        let mut next = next;
        next.forget(&ServerId("nd".into()));
        next.save(&file, of_the_history).unwrap();
        let mut songs = [song("1")];
        super::Likes::load(&file).refresh(&mut songs);
        assert!(!songs[0].favorite);
        std::fs::write(&file, b"{").unwrap();
        super::Likes::load(&file).refresh(&mut songs);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
