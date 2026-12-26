//! Edit mode of the playlist page (Feishin: Edit, a drag column, "Save and
//! replace" after a confirmation, Cancel) and removing songs.

use super::*;
use crate::app::overlay::Confirm;
use listen_source::{PLAYLIST_CHANGED, PlaylistView, locate_entries};

/// Entries of a playlist and the playlist as it was when the user chose them. It can change before the
/// change reaches the server, also under an open question.
#[derive(Debug, Clone, PartialEq)]
pub struct Chosen {
    songs: Vec<String>,
    more: Option<String>,
    at: Vec<usize>,
}

impl Chosen {
    fn view(&self) -> PlaylistView<'_> {
        PlaylistView { songs: &self.songs, more: self.more.as_deref() }
    }

    /// Where the entries are in `now` (song ids), when that can be told.
    pub(super) fn find_in(&self, now: &[String]) -> Option<Vec<usize>> {
        if now.starts_with(&self.songs) {
            return Some(self.at.clone());
        }
        let now: Vec<&str> = now.iter().map(String::as_str).collect();
        locate_entries(&now, self.view(), &self.at)
    }
}

/// Songs that left the page when their removal was sent.
#[derive(Debug, Clone)]
pub struct Removal {
    /// The rows they had, in the order they were chosen.
    rows: Vec<usize>,
    songs: Vec<Song>,
    /// The load of the page they left ([`PlaylistPage::shown`]).
    load: u64,
}

fn ids(songs: &[Song]) -> Vec<String> {
    songs.iter().map(|s| s.id.clone()).collect()
}

/// The playlist's order being edited.
#[derive(Debug, Clone, PartialEq)]
pub struct Edit {
    /// `order[i]` is the playlist position of the song now at row `i`.
    pub order: Vec<usize>,
    pub rows: Vec<Song>,
    /// The ids of the playlist's songs `order` counts in.
    was: Vec<String>,
    /// A save is under way.
    pub saving: bool,
}

impl Edit {
    pub fn new(songs: &[Song]) -> Self {
        Edit { order: (0..songs.len()).collect(), rows: songs.to_vec(), was: ids(songs), saving: false }
    }

    /// Moves row `from` to row `to`.
    pub fn move_row(&mut self, from: usize, to: usize) {
        if from == to || from >= self.rows.len() || to >= self.rows.len() {
            return;
        }
        let song = self.rows.remove(from);
        self.rows.insert(to, song);
        let at = self.order.remove(from);
        self.order.insert(to, at);
    }

    /// Puts the rows into `order` (a permutation of the row indices).
    pub fn apply(&mut self, order: &[usize]) {
        if order.len() != self.rows.len() {
            return;
        }
        self.rows = order.iter().map(|&i| self.rows[i].clone()).collect();
        self.order = order.iter().map(|&i| self.order[i]).collect();
    }

    /// The order differs from the playlist's.
    pub fn dirty(&self) -> bool {
        self.order.iter().enumerate().any(|(i, p)| i != *p)
    }
}

impl Listen {
    /// Edit mode is on for this list.
    pub fn playlist_editing(&self, list: &ListId) -> bool {
        matches!(list, ListId::Playlist(id)
            if self.playlist_page.edit.is_some() && self.playlist_page.id.as_deref() == Some(id.as_str()))
    }

    /// The row a dragged row would land on (the list marks it).
    pub fn playlist_landing(&self, list: &ListId, index: usize) -> bool {
        self.playlist_editing(list)
            && self.playlist_drag.is_some_and(|(from, over)| over == index && from != index)
    }

    /// Why the open playlist cannot be edited now (`None`: it can).
    pub fn playlist_edit_blocked(&self) -> Option<&'static str> {
        let d = self.open_playlist_detail()?;
        if !d.playlist.editable {
            return Some("This playlist is not yours to change.");
        }
        if !self.playlist_caps(&d.playlist).contains(Capabilities::PLAYLIST_REORDER) {
            return Some("This server cannot reorder playlists.");
        }
        if self.library.playlist_more.is_some() {
            return Some("The playlist is still loading.");
        }
        None
    }

    /// Whether the page offers Edit.
    pub fn playlist_can_edit(&self) -> bool {
        self.open_playlist_detail().is_some_and(|d| {
            d.playlist.editable && self.playlist_caps(&d.playlist).contains(Capabilities::PLAYLIST_REORDER)
        })
    }

    /// The entries at these positions of the open playlist, for a change of it.
    pub(in crate::app) fn playlist_entries(&self, at: Vec<usize>) -> Option<Chosen> {
        let detail = self.open_playlist_detail()?;
        Some(Chosen { songs: ids(&detail.songs), more: self.library.playlist_more.clone(), at })
    }

    /// The changes of a playlist go to the server one after the other: each holds this meanwhile.
    pub(in crate::app) fn playlist_turn(&mut self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.playlist_page.turns.entry(id.to_string()).or_default().clone()
    }

    /// Loads the page of playlist `p` again if it is the open one (for a change made elsewhere in Listen).
    pub(in crate::app) fn show_playlist_again(&mut self, p: &Playlist) -> Task<Message> {
        let open = |d: &PlaylistDetail| d.playlist.id == p.id && d.playlist.server_id == p.server_id;
        match self.open_playlist_detail().is_some_and(open) {
            true => self.open_playlist(p.id.clone()),
            false => Task::none(),
        }
    }

    pub(in crate::app) fn playlist_drag_start(&mut self, row: usize) {
        if self.playlist_page.edit.is_some() {
            self.playlist_drag = Some((row, row));
        }
    }

    pub(in crate::app) fn playlist_drag_over(&mut self, row: usize) {
        if let Some((_, over)) = &mut self.playlist_drag {
            *over = row;
        }
    }

    pub(in crate::app) fn playlist_drag_end(&mut self) {
        let Some((from, to)) = self.playlist_drag.take() else { return };
        if let Some(edit) = &mut self.playlist_page.edit {
            edit.move_row(from, to);
            if let Some(id) = self.playlist_page.id.clone() {
                let list = ListId::Playlist(id);
                // The moved row stays selected where it landed.
                self.lists.entry(&list).selection.set_only(to);
            }
        }
    }

    /// Positions in the playlist of the rows selected in the open playlist's list.
    pub fn playlist_selected_positions(&self, list: &ListId) -> Vec<usize> {
        let selected = self.lists.get(list).selection.indices();
        let pos = &self.playlist_page.pos;
        let mut out: Vec<usize> = selected.into_iter().filter_map(|i| pos.get(i).copied()).collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    pub(super) fn on_playlist_edit(&mut self, msg: PlaylistPageMsg) -> Task<Message> {
        use PlaylistPageMsg as P;
        match msg {
            P::EditStart => {
                if let Some(why) = self.playlist_edit_blocked() {
                    self.toast_info(why.into());
                    return Task::none();
                }
                let Some(detail) = self.open_playlist_detail() else { return Task::none() };
                let edit = Edit::new(&detail.songs);
                // The edited order is the playlist's own.
                self.playlist_page.search.clear();
                self.playlist_page.filters = SongFilters::default();
                self.playlist_page.sort = TrackSort::Id;
                self.playlist_page.desc = false;
                self.playlist_page.edit = Some(edit);
                self.playlist_drag = None;
                self.playlist_rows_sync();
                if let Some(id) = self.playlist_page.id.clone() {
                    // Edit mode shows tracks (`playlist_target_shown`).
                    self.lists.reset(&ListId::Playlist(id));
                }
                return self.playlist_list_visible();
            }
            P::EditSmooth => {
                let Some(rows) = self.playlist_page.edit.as_ref().map(|e| e.rows.clone()) else {
                    return Task::none();
                };
                let o = self.smooth_order(&rows, true);
                if o.analysed < 2 {
                    self.toast_info("Too few analysed songs in this playlist to order them.".into());
                    return Task::none();
                }
                if let Some(edit) = self.playlist_page.edit.as_mut() {
                    edit.apply(&o.order);
                }
                self.playlist_rows_sync();
                return self.playlist_list_visible();
            }
            P::EditCancel => {
                self.playlist_page.edit = None;
                self.playlist_edit_ended();
                return self.playlist_list_visible();
            }
            P::EditSave => {
                let Some(edit) = self.playlist_page.edit.as_ref() else { return Task::none() };
                if !edit.dirty() {
                    self.toast_info("The order did not change.".into());
                    return Task::none();
                }
                self.confirm(
                    Confirm::new(
                        "Save and replace",
                        "Replace the playlist with the new order? Are you sure?",
                        Message::PlaylistPage(P::EditSaveConfirmed),
                    )
                    .labels("Save and replace", "Cancel"),
                );
            }
            P::EditSaveConfirmed => return self.playlist_save_order(),
            P::EditSaved(id, result) => {
                let page = &mut self.playlist_page;
                let current = page.id.as_deref() == Some(id.as_str());
                let edit = page.edit.take_if(|e| current && e.saving);
                let mut reload = Task::none();
                match (result, edit) {
                    (Ok(()), edit) => {
                        self.toast_success("Playlist updated.".into());
                        match (edit, self.library.playlist.as_mut()) {
                            (Some(edit), Some(d)) => d.songs = edit.rows,
                            _ if current => reload = self.open_playlist(id),
                            _ => {}
                        }
                    }
                    (Err(e), edit) => {
                        self.toast_error(format!("Could not save the order: {}", crate::i18n::tr(&e)));
                        if e == PLAYLIST_CHANGED {
                            // This order fits no longer.
                            if current {
                                reload = Task::batch([self.open_playlist(id), self.load_playlists()]);
                            }
                        } else if let Some(edit) = edit {
                            self.playlist_page.edit = Some(Edit { saving: false, ..edit });
                            return Task::none();
                        }
                    }
                }
                if current {
                    self.playlist_edit_ended();
                }
                return Task::batch([self.playlist_list_visible(), reload]);
            }
            P::Remove(id, positions) => {
                let Some(chosen) = self.playlist_entries(positions).filter(|c| !c.at.is_empty()) else {
                    return Task::none();
                };
                let name = self
                    .open_playlist_detail()
                    .map(|d| d.playlist.name.clone())
                    .unwrap_or_else(|| "the playlist".into());
                let what = if chosen.at.len() == 1 {
                    "this song".to_string()
                } else {
                    format!("these {} songs", chosen.at.len())
                };
                self.confirm(
                    Confirm::new(
                        "Remove from playlist",
                        format!("Are you sure you want to remove {what} from “{name}”?"),
                        Message::PlaylistPage(P::RemoveConfirmed(id, chosen)),
                    )
                    .labels("Remove", "Cancel")
                    .danger(),
                );
            }
            P::RemoveConfirmed(id, chosen) => return self.playlist_remove(id, chosen),
            P::Removed(id, removal, result) => return self.playlist_removed(id, removal, result),
            other => return self.on_playlist_form(other),
        }
        Task::none()
    }

    /// The page shows the playlist's own order again: a selected row would stand for another song.
    fn playlist_edit_ended(&mut self) {
        self.playlist_drag = None;
        if let Some(id) = self.playlist_page.id.clone() {
            self.lists.entry(&ListId::Playlist(id)).selection.clear();
        }
        self.playlist_rows_sync();
    }

    fn playlist_save_order(&mut self) -> Task<Message> {
        let Some(detail) = self.open_playlist_detail() else { return Task::none() };
        let (id, server) = (detail.playlist.id.clone(), detail.playlist.server_id.clone());
        let Some(edit) = self.playlist_page.edit.as_mut() else { return Task::none() };
        edit.saving = true;
        let (was, order) = (edit.was.clone(), edit.order.clone());
        let turn = self.playlist_turn(&id);
        match self.playlist_source(&server) {
            Some(source) if !self.demo => Task::perform(
                {
                    let id = id.clone();
                    async move {
                        let _turn = turn.lock().await;
                        let was = PlaylistView::whole(&was);
                        source.set_playlist_entries_order(&id, was, &order).await.map_err(err)
                    }
                },
                move |r| Message::PlaylistPage(PlaylistPageMsg::EditSaved(id.clone(), r)),
            ),
            _ if self.demo => Task::done(Message::PlaylistPage(PlaylistPageMsg::EditSaved(id, Ok(())))),
            _ => {
                Task::done(Message::PlaylistPage(PlaylistPageMsg::EditSaved(id, Err("not connected".into()))))
            }
        }
    }

    /// The songs leave the page at once. They come back when the server does not remove them.
    fn playlist_remove(&mut self, id: String, chosen: Chosen) -> Task<Message> {
        let Some(detail) = self.open_playlist_detail().filter(|d| d.playlist.id == id) else {
            return Task::none();
        };
        let server = detail.playlist.server_id.clone();
        let Some(rows) = chosen.find_in(&ids(&detail.songs)) else {
            // The page was loaded again under the question, without them.
            let none = Removal { rows: vec![], songs: vec![], load: 0 };
            return self.playlist_removed(id, none, Err(PLAYLIST_CHANGED.into()));
        };
        let removal = self.playlist_drop_rows(rows);
        let turn = self.playlist_turn(&id);
        let done = {
            let (id, removal) = (id.clone(), removal.clone());
            move |r| Message::PlaylistPage(PlaylistPageMsg::Removed(id.clone(), removal.clone(), r))
        };
        let sent = match self.playlist_source(&server) {
            Some(source) if !self.demo => Task::perform(
                async move {
                    let _turn = turn.lock().await;
                    source.remove_playlist_entries(&id, chosen.view(), &chosen.at).await.map_err(err)
                },
                done,
            ),
            _ if self.demo => Task::done(done(Ok(removal.rows))),
            _ => Task::done(done(Err("not connected".into()))),
        };
        Task::batch([sent, self.playlist_list_visible()])
    }

    /// Takes the songs at these positions off the open playlist's page.
    fn playlist_drop_rows(&mut self, rows: Vec<usize>) -> Removal {
        let mut removal = Removal { rows, songs: vec![], load: self.playlist_page.shown };
        if let Some(d) = self.library.playlist.as_mut() {
            removal.songs = removal.rows.iter().map(|&i| d.songs[i].clone()).collect();
            let mut row = 0..;
            d.songs.retain(|_| row.next().is_some_and(|i| !removal.rows.contains(&i)));
        }
        self.playlist_songs_changed(-(removal.rows.len() as i32));
        removal
    }

    /// Songs of the open playlist came or went: its numbers and rows.
    fn playlist_songs_changed(&mut self, by: i32) {
        let Some(d) = self.library.playlist.as_mut() else { return };
        d.playlist.song_count = Some(d.songs.len() as u32);
        d.playlist.duration = rows::total_duration(&d.songs);
        let id = d.playlist.id.clone();
        if let Some(p) = self.library.playlists.iter_mut().find(|p| p.id == id) {
            p.song_count = p.song_count.map(|n| n.saturating_add_signed(by));
        }
        for list in [ListId::Playlist(id.clone()), ListId::PlaylistAlbums(id)] {
            self.lists.entry(&list).selection.clear();
        }
        self.playlist_rows_sync();
    }

    /// The answer to a removal: the positions the server removed.
    fn playlist_removed(
        &mut self,
        id: String,
        removal: Removal,
        result: Result<Vec<usize>, String>,
    ) -> Task<Message> {
        let open = self.open_playlist_detail().is_some_and(|d| d.playlist.id == id);
        // The page was loaded again since (or is still loading), or another client changed the playlist.
        let mut old = removal.load != self.library.playlist_gen;
        match result {
            Ok(at) => {
                old |= at != removal.rows;
                self.toast_success(match removal.songs.len() {
                    1 => "Removed 1 song from the playlist.".into(),
                    n => format!("Removed {n} songs from the playlist."),
                });
            }
            Err(e) => {
                if open && !old {
                    let mut back: Vec<_> = removal.rows.into_iter().zip(removal.songs).collect();
                    back.sort_by_key(|(row, _)| *row);
                    let n = back.len() as i32;
                    if let Some(d) = self.library.playlist.as_mut() {
                        for (row, song) in back {
                            d.songs.insert(row.min(d.songs.len()), song);
                        }
                    }
                    self.playlist_songs_changed(n);
                }
                // Other changes can be under way: only the server knows where the songs are now.
                old = true;
                self.toast_error(format!("Could not remove from the playlist: {}", crate::i18n::tr(&e)));
            }
        }
        // Counts and covers of the playlist lists change.
        let mut tasks = vec![self.load_playlists(), self.playlist_list_visible()];
        if open && old {
            tasks.push(self.open_playlist(id));
        }
        Task::batch(tasks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn songs(n: usize) -> Vec<Song> {
        (0..n)
            .map(|i| {
                let mut s = crate::demo::album_songs(0).remove(0);
                s.id = format!("s{i}");
                s
            })
            .collect()
    }

    #[test]
    fn moving_rows_keeps_the_order_of_positions() {
        let mut e = Edit::new(&songs(5));
        assert!(!e.dirty());
        e.move_row(4, 0);
        assert_eq!(e.order, [4, 0, 1, 2, 3]);
        assert_eq!(e.rows[0].id, "s4");
        e.move_row(0, 2);
        assert_eq!(e.order, [0, 1, 4, 2, 3]);
        assert!(e.dirty());
        // Out of range and no-op moves change nothing.
        e.move_row(9, 0);
        e.move_row(2, 2);
        assert_eq!(e.order, [0, 1, 4, 2, 3]);
        // Moving back restores the playlist's order.
        e.move_row(2, 4);
        assert_eq!(e.order, [0, 1, 2, 3, 4]);
        assert!(!e.dirty());
    }

    use crate::app::list;
    use crate::app::overlay::OverlayMsg;
    use crate::app::test_server::{connected, notices, run};

    /// Chooses "Remove from playlist" for the rows and leaves the question open.
    fn ask_to_remove(s: &mut Listen, rows: &[&str]) {
        let list = ListId::Playlist("p".into());
        let chosen: Vec<usize> =
            (0..).zip(shown(s)).filter(|(_, id)| rows.contains(id)).map(|(i, _)| i).collect();
        s.lists.entry(&list).selection.set_many(chosen);
        let positions = s.playlist_selected_positions(&list);
        let _ = s.update(Message::PlaylistPage(PlaylistPageMsg::Remove("p".into(), positions)));
    }

    fn yes(s: &mut Listen) -> Task<Message> {
        s.update(Message::Overlay(OverlayMsg::Confirmed))
    }

    fn shown(s: &Listen) -> Vec<&str> {
        s.playlist_rows("p").iter().map(|song| song.id.as_str()).collect()
    }

    #[test]
    fn an_answer_that_comes_while_the_question_is_open_does_not_change_what_is_removed() {
        let (mut s, server) = connected(&["2", "3", "4", "5"]);
        ask_to_remove(&mut s, &["2"]);
        let first = yes(&mut s);
        ask_to_remove(&mut s, &["4"]);
        // The answer: the rows below move up, under the open question.
        run(&mut s, first);
        let second = yes(&mut s);
        run(&mut s, second);
        assert_eq!(server.ids("p"), ["3", "5"]);
        assert_eq!(shown(&s), ["3", "5"]);
    }

    #[test]
    fn songs_removed_quickly_one_after_the_other_are_the_chosen_ones() {
        let (mut s, server) = connected(&["1", "2", "3", "4", "5"]);
        ask_to_remove(&mut s, &["1"]);
        let first = yes(&mut s);
        ask_to_remove(&mut s, &["3"]);
        let second = yes(&mut s);
        // Both are on their way at the same time.
        run(&mut s, Task::batch([first, second]));
        assert_eq!(server.ids("p"), ["2", "4", "5"]);
        assert_eq!(shown(&s), ["2", "4", "5"]);
    }

    #[test]
    fn a_song_is_removed_from_a_playlist_that_another_client_changed() {
        let (mut s, server) = connected(&["1", "2", "3", "4", "5"]);
        server.change("p", |songs| drop(songs.remove(0)));
        ask_to_remove(&mut s, &["3"]);
        let task = yes(&mut s);
        run(&mut s, task);
        assert_eq!(server.ids("p"), ["2", "4", "5"]);
        assert_eq!(shown(&s), ["2", "4", "5"], "what the other client did shows as well");
    }

    #[test]
    fn a_song_of_a_later_part_of_a_long_playlist_is_removed() {
        use crate::app::test_server::song;
        let (mut s, server) = connected(&["1", "2"]);
        server.change("p", |songs| songs.extend(["3", "4"].map(song)));
        let part = (vec![song("3"), song("4")], None);
        let task = s.update(Message::PlaylistMore(s.library.playlist_gen, Ok(part)));
        run(&mut s, task);
        ask_to_remove(&mut s, &["3"]);
        let task = yes(&mut s);
        run(&mut s, task);
        assert_eq!(server.ids("p"), ["1", "2", "4"]);
        assert_eq!(shown(&s), ["1", "2", "4"]);
    }

    #[test]
    fn a_song_that_is_gone_already_is_not_replaced_by_another() {
        let (mut s, server) = connected(&["1", "2", "3"]);
        ask_to_remove(&mut s, &["2"]);
        server.change("p", |songs| drop(songs.remove(1)));
        let task = yes(&mut s);
        run(&mut s, task);
        assert_eq!(server.ids("p"), ["1", "3"]);
        assert_eq!(shown(&s), ["1", "3"]);
        assert_eq!(notices(&s).len(), 1, "{:?}", notices(&s));
        assert!(notices(&s)[0].starts_with("Could not remove"), "{:?}", notices(&s));
    }

    #[test]
    fn a_song_removed_while_the_page_loads_again_does_not_come_back() {
        let (mut s, server) = connected(&["1", "2", "3"]);
        // The page loads again after the added song arrived, before the server removes "2".
        let add = s.add_songs_to_playlist("p".into(), "p".into(), vec![crate::app::test_server::song("4")]);
        ask_to_remove(&mut s, &["2"]);
        let later = Task::future(async { tokio::time::sleep(std::time::Duration::from_millis(2)).await });
        let later = later.discard();
        let remove = later.chain(yes(&mut s));
        run(&mut s, Task::batch([add, remove]));
        assert_eq!(*server.told.lock().unwrap(), [r#"add ["4"]"#, "remove [1]"]);
        assert_eq!(server.ids("p"), ["1", "3", "4"]);
        assert_eq!(shown(&s), ["1", "3", "4"]);
    }

    #[test]
    fn songs_the_server_does_not_remove_stay_on_the_page() {
        let (mut s, server) = connected(&["1", "2", "3"]);
        server.refuses.store(true, std::sync::atomic::Ordering::SeqCst);
        ask_to_remove(&mut s, &["1", "3"]);
        let task = yes(&mut s);
        run(&mut s, task);
        assert_eq!(shown(&s), ["1", "2", "3"]);
        assert!(notices(&s)[0].starts_with("Could not remove"), "{:?}", notices(&s));
    }

    #[test]
    fn a_refused_song_is_back_at_its_place_while_another_one_is_removed() {
        use std::{sync::atomic::Ordering, time::Duration};
        let (mut s, server) = connected(&["1", "2", "3", "4", "5", "6"]);
        ask_to_remove(&mut s, &["4"]);
        let first = yes(&mut s);
        ask_to_remove(&mut s, &["1"]);
        let second = yes(&mut s);
        // The server refuses only the first.
        server.refuses.store(true, Ordering::SeqCst);
        *server.takes.lock().unwrap() = vec![60, 10];
        let takes_again = {
            let server = server.clone();
            Task::future(async move {
                tokio::time::sleep(Duration::from_millis(40)).await;
                server.refuses.store(false, Ordering::SeqCst);
            })
        };
        run(&mut s, Task::batch([first, second, takes_again.discard()]));
        assert_eq!(server.ids("p"), ["2", "3", "4", "5", "6"]);
        assert_eq!(shown(&s), ["2", "3", "4", "5", "6"]);
    }

    #[test]
    fn a_selected_song_is_not_another_one_after_the_editing() {
        for saves in [false, true] {
            let (mut s, server) = connected(&["1", "2", "3"]);
            let _ = s.update(Message::PlaylistPage(PlaylistPageMsg::EditStart));
            s.playlist_page.edit.as_mut().unwrap().move_row(2, 0);
            let list = ListId::Playlist("p".into());
            s.lists.entry(&list).selection.set_only(0);
            // Saved over a change made elsewhere, or cancelled: "1" is on top again, not "3".
            server.change("p", |songs| drop(songs.pop()));
            server.playlists.lock().unwrap()[0].0.song_count = Some(2);
            let task = s.update(Message::PlaylistPage(match saves {
                true => PlaylistPageMsg::EditSaveConfirmed,
                false => PlaylistPageMsg::EditCancel,
            }));
            run(&mut s, task);
            assert_eq!(shown(&s)[..2], ["1", "2"]);
            assert!(s.lists.get(&list).selection.indices().is_empty(), "saves: {saves}");
            if saves {
                assert_eq!(s.library.playlists[0].song_count, Some(2), "the sidebar follows");
            }
        }
    }

    #[test]
    fn a_new_order_is_not_written_over_a_playlist_that_another_client_changed() {
        let (mut s, server) = connected(&["1", "2", "3"]);
        let _ = s.update(Message::PlaylistPage(PlaylistPageMsg::EditStart));
        s.playlist_page.edit.as_mut().unwrap().move_row(2, 0);
        // One song went and another came: the length alone does not show it.
        server.change("p", |songs| songs[1] = crate::app::test_server::song("new"));
        let task = s.update(Message::PlaylistPage(PlaylistPageMsg::EditSaveConfirmed));
        run(&mut s, task);
        assert_eq!(server.ids("p"), ["1", "new", "3"]);
        assert_eq!(shown(&s), ["1", "new", "3"]);
        assert!(notices(&s)[0].starts_with("Could not save the order"), "{:?}", notices(&s));
    }

    #[test]
    fn a_new_order_is_saved() {
        let (mut s, server) = connected(&["1", "2", "1"]);
        let _ = s.update(Message::PlaylistPage(PlaylistPageMsg::EditStart));
        s.playlist_page.edit.as_mut().unwrap().move_row(0, 1);
        let task = s.update(Message::PlaylistPage(PlaylistPageMsg::EditSaveConfirmed));
        run(&mut s, task);
        assert_eq!(server.ids("p"), ["2", "1", "1"]);
        assert_eq!(shown(&s), ["2", "1", "1"]);
    }

    #[test]
    fn songs_dropped_on_the_page_land_where_they_were_dropped() {
        let (mut s, server) = connected(&["1", "2", "3"]);
        server.change("p", |songs| drop(songs.remove(0)));
        let payload = list::DragPayload {
            from: ListId::Queue,
            items: vec![list::Picked::Song(crate::app::test_server::song("new"))],
        };
        // On the row of "3".
        let task = s.drop_on(list::DropTarget::PlaylistAt(2), payload);
        run(&mut s, task);
        assert_eq!(server.ids("p"), ["2", "new", "3"]);
        assert_eq!(shown(&s), ["2", "new", "3"]);
    }

    #[test]
    fn a_selected_row_is_not_another_song_after_the_page_loaded_again() {
        let (mut s, server) = connected(&["1", "2", "3"]);
        let list = ListId::Playlist("p".into());
        s.lists.entry(&list).selection.set_only(1);
        server.change("p", |songs| drop(songs.remove(0)));
        let task = s.open_playlist("p".into());
        run(&mut s, task);
        assert!(s.playlist_selected_positions(&list).is_empty(), "\"3\" was not selected");
        // Nothing changed: the selection stays.
        s.lists.entry(&list).selection.set_only(1);
        let task = s.open_playlist("p".into());
        run(&mut s, task);
        assert_eq!(s.playlist_selected_positions(&list), [1]);
    }
}
