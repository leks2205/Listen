//! A playlist started with a DJ on (`listen_core::playlist_source`): the started song and the next three
//! are queued, the rest of the playlist stays the queue's source, and each refill follows the play mode
//! that is on when the queue runs low (Off: the playlist's order, Shuffle: random songs of it, Auto-DJ:
//! ranked together with its own candidates, AI DJ: offered to the model as candidates). With no DJ on, a
//! playlist plays as it always did (the whole list).

use super::menu::{MenuAction, PlaylistStart};
use super::{Listen, Message};
use iced::Task;
use listen_core::history::Picker;
use listen_core::model::Song;
use listen_core::playlist_source::{self, BLOCK_AFTER_START, PlaylistSource};
use listen_core::queue::{Why, WhyCode};
use listen_core::versions::song_key;
use rand::seq::SliceRandom;
use std::collections::HashSet;

impl Listen {
    /// A DJ fills the queue: the Auto-DJ or the AI DJ is on.
    pub(super) fn dj_fills(&self) -> bool {
        self.ai_dj_on() || self.config.settings.auto_dj.enabled
    }

    /// The name of the playlist page that is open (the reason its refills show).
    pub(super) fn open_playlist_name(&self) -> String {
        self.open_playlist_detail().map(|d| d.playlist.name.clone()).unwrap_or_default()
    }

    /// A playlist was started ([`MenuAction::PlayPlaylist`]). With a DJ on, the block plays and the rest
    /// becomes the queue's source; otherwise Play / Shuffle (or the row click) as before.
    pub(super) fn play_playlist(&mut self, songs: Vec<Song>, how: PlaylistStart) -> Task<Message> {
        if !playlist_source::wants_block(self.dj_fills(), songs.len()) {
            return match how.row {
                Some(start) => self.play_picked(songs, start),
                None => {
                    let action = if how.shuffle { MenuAction::Shuffle } else { MenuAction::Play };
                    self.apply_to_songs(action, songs)
                }
            };
        }
        let (mut songs, start) = match how.row {
            Some(start) => (songs, start),
            None => {
                // Like Play: the player filters, then the shuffle.
                let mut songs = self.queue_filter(songs);
                if songs.is_empty() {
                    return Task::none();
                }
                if how.shuffle {
                    songs.shuffle(&mut rand::rng());
                }
                (songs, 0)
            }
        };
        if self.queue_confirm_needed() {
            let again = PlaylistStart { name: how.name, shuffle: false, row: Some(start) };
            return self.queue_confirm_apply(MenuAction::PlayPlaylist(again), std::mem::take(&mut songs));
        }
        let (block, source) = playlist_source::split(songs, start, how.name);
        tracing::info!(
            "playlist “{}” started with a DJ on: {} songs queued, {} left for the refills",
            source.name,
            block.len(),
            source.len()
        );
        let images: Vec<Task<Message>> = block
            .iter()
            .filter_map(|s| s.image.clone().map(|i| (s.server_id.clone(), i)))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|(server, i)| self.request_image_on(&server, Some(&i)))
            .collect();
        // Album Play: the started song's album is the block (one album, like a DJ fill); the source stays.
        if let Some(task) = self.album_play_list_from(&block[..1], 0, false, Some(source.clone())) {
            return Task::batch([Task::batch(images), task]);
        }
        self.note_skip();
        self.queue.set(block, 0);
        self.queue.set_source(Some(source));
        let start = self.start_current();
        if self.ai_dj_on() {
            self.dj_reseed();
        }
        Task::batch([Task::batch(images), start])
    }

    /// On every track change: songs of the source that were queued by hand, played already or are blocked
    /// leave it; a source with nothing left is dropped and the DJ goes on with its own picks.
    pub(super) fn playlist_source_sync(&mut self) {
        if self.queue.source().is_none() {
            return;
        }
        let gone: HashSet<String> = self
            .queue
            .iter()
            .map(|i| song_key(&i.song))
            .chain(self.session_played.iter().cloned())
            .chain(self.auto_blocked())
            .collect();
        if let Some(source) = self.queue.source_mut() {
            source.forget(&gone);
        }
        self.playlist_source_done();
    }

    /// Drops a source that has nothing left (and says so in the log).
    fn playlist_source_done(&mut self) {
        let name = self.queue.source().map(|s| s.name.clone()).unwrap_or_default();
        if self.queue.drop_source_if_done() {
            tracing::info!("playlist “{name}”: every song was queued; the DJ goes on with its own picks");
        }
    }

    /// Refill without a DJ (Off or Shuffle) while a playlist is the source: once its last queued song
    /// started, the next block comes from the playlist (in its order, or at random in Shuffle). `None`
    /// when there is no source or songs are still queued.
    pub(super) fn playlist_refill(&mut self) -> Option<Task<Message>> {
        if self.dj_fills() || self.queue.upcoming() > 0 || self.queue.current().is_none() {
            return None;
        }
        let shuffled = self.queue.shuffle();
        let source = self.queue.source_mut()?;
        let name = source.name.clone();
        let songs = source.take(BLOCK_AFTER_START + 1, shuffled, &mut rand::rng());
        self.playlist_source_done();
        if songs.is_empty() {
            return None;
        }
        tracing::info!(
            "playlist “{name}”: {} more songs {}",
            songs.len(),
            if shuffled { "at random" } else { "in its order" }
        );
        let why = Why::new(Picker::User, WhyCode::FromPlaylist { name });
        self.queue.add_with_whys(songs.into_iter().map(|s| (s, Some(why.clone()))).collect());
        Some(self.refresh_next())
    }

    /// Auto-DJ fill: the playlist's songs (a sample of what is left, not in `skip`) ranked together with
    /// the Auto-DJ's own candidates.
    pub(super) fn autodj_with_playlist(
        &self,
        picked: Vec<Song>,
        skip: &HashSet<String>,
        n: usize,
    ) -> Vec<Song> {
        let Some(source) = self.queue.source() else { return picked };
        let ours: Vec<Song> = source
            .candidates(n.max(1) * 2, &mut rand::rng())
            .into_iter()
            .filter(|s| !skip.contains(&song_key(s)))
            .collect();
        if ours.is_empty() {
            return picked;
        }
        tracing::info!("Auto-DJ: {} songs of playlist “{}” among the candidates", ours.len(), source.name);
        playlist_source::interleave(ours, picked)
    }

    /// The reason of an Auto-DJ pick that is a song of the source playlist.
    pub(super) fn playlist_why(&self, song: &Song, picker: Picker) -> Option<Why> {
        let source = self.queue.source().filter(|s| s.contains(song))?;
        Some(Why::new(picker, WhyCode::FromPlaylist { name: source.name.clone() }))
    }

    /// Songs a DJ just queued leave the source.
    pub(super) fn playlist_taken<'a>(&mut self, queued: impl IntoIterator<Item = &'a Song>) {
        let Some(source) = self.queue.source_mut() else { return };
        let n = source.taken(queued);
        if n > 0 {
            tracing::info!(
                "playlist “{}”: the DJ queued {n} of its songs, {} left",
                source.name,
                source.len()
            );
        }
        self.playlist_source_done();
    }

    /// The AI DJ's share of the source: a sample of the songs left (none of `exclude`) and the name.
    pub(super) fn ai_dj_playlist(&self, exclude: &HashSet<String>) -> Option<(String, Vec<Song>)> {
        let source: &PlaylistSource = self.queue.source()?;
        let songs: Vec<Song> = source
            .candidates(playlist_source::AI_DJ_CANDIDATES, &mut rand::rng())
            .into_iter()
            .filter(|s| !exclude.contains(&song_key(s)))
            .collect();
        (!songs.is_empty()).then(|| (source.name.clone(), songs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::AutoDjFill;
    use crate::app::list::{ListId, ListMsg};

    /// Demo app, no DJ, no replace-queue question.
    fn boot() -> Listen {
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ..crate::Args::default() });
        s.config.settings.ai_dj.enabled = false;
        s.config.settings.auto_dj.enabled = false;
        s.config.settings.queue.confirm_queue_changes = false;
        s
    }

    /// A long "playlist": three demo albums one after the other.
    fn playlist() -> Vec<Song> {
        (0..3).flat_map(crate::demo::album_songs).collect()
    }

    fn ids(s: &Listen) -> Vec<String> {
        s.queue.iter().map(|i| i.song.id.clone()).collect()
    }

    fn start(s: &mut Listen, row: Option<usize>, shuffle: bool) {
        let how = PlaylistStart { name: "Mix".into(), shuffle, row };
        let _ = s.apply_to_songs(MenuAction::PlayPlaylist(how), playlist());
    }

    /// Delivers an Auto-DJ fill of `songs` by hand (no network in tests).
    fn fill(s: &mut Listen, songs: Vec<Song>) {
        s.autodj_gen += 1;
        s.autodj_busy = true;
        s.autodj_for_ai = false;
        let fill = AutoDjFill { songs, similar: Default::default(), seed: "x".into() };
        let _ = s.update(Message::AutoDjFilled(s.autodj_generation(), Ok(fill)));
    }

    #[test]
    fn with_the_dj_off_a_playlist_plays_whole_as_before() {
        let mut s = boot();
        start(&mut s, None, false);
        assert_eq!(ids(&s).len(), playlist().len());
        assert!(s.queue.source().is_none());
        // A row of it: the list from that row, as a row click always did.
        let mut s = boot();
        start(&mut s, Some(5), false);
        assert_eq!(s.queue.len(), playlist().len());
        assert_eq!(s.queue.current().map(|i| i.song.id.clone()), Some(playlist()[5].id.clone()));
        assert!(s.queue.source().is_none());
    }

    #[test]
    fn with_the_auto_dj_on_only_the_started_song_and_three_more_are_queued() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = true;
        start(&mut s, Some(5), false);
        let want: Vec<String> = playlist()[5..9].iter().map(|s| s.id.clone()).collect();
        assert_eq!(ids(&s), want);
        assert_eq!(s.queue.current().map(|i| i.song.id.clone()), Some(playlist()[5].id.clone()));
        assert_eq!(s.queue.source().map(|p| p.len()), Some(playlist().len() - 4));
        assert_eq!(s.queue.source().map(|p| p.name.as_str()), Some("Mix"));
    }

    #[test]
    fn with_the_ai_dj_on_a_row_start_queues_the_block_not_the_song_alone() {
        let mut s = boot();
        s.demo = false; // the AI DJ is never on in demo mode
        s.config.settings.ai_dj.enabled = true;
        start(&mut s, Some(0), false);
        assert_eq!(s.queue.len(), 4);
        assert!(s.queue.source().is_some());
        assert_eq!(
            s.dj.seed.as_ref().map(|x| x.id.clone()),
            Some(playlist()[0].id.clone()),
            "the DJ is reseeded"
        );
    }

    #[test]
    fn a_short_playlist_is_queued_whole_even_with_a_dj() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = true;
        let how = PlaylistStart { name: "Short".into(), shuffle: false, row: None };
        let _ = s.apply_to_songs(MenuAction::PlayPlaylist(how), playlist()[..4].to_vec());
        assert_eq!(s.queue.len(), 4);
        assert!(s.queue.source().is_none());
    }

    #[test]
    fn the_replace_queue_question_keeps_the_block_and_the_source() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = true;
        s.config.settings.queue.confirm_queue_changes = true;
        s.queue.set(crate::demo::album_songs(4), 0);
        start(&mut s, None, true);
        assert_eq!(ids(&s), crate::demo::album_songs(4).iter().map(|x| x.id.clone()).collect::<Vec<_>>());
        let _ = s.update(Message::Overlay(crate::app::overlay::OverlayMsg::Confirmed));
        assert_eq!(s.queue.len(), 4);
        assert_eq!(s.queue.source().map(|p| p.len()), Some(playlist().len() - 4));
    }

    #[test]
    fn dj_off_later_refills_in_playlist_order_then_at_random_in_shuffle() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = true;
        start(&mut s, Some(0), false);
        s.config.settings.auto_dj.enabled = false;
        // The block played to its last song: the next four of the playlist in order.
        while s.queue.upcoming() > 0 {
            s.queue.advance();
        }
        let _ = s.on_track_changed();
        let want: Vec<String> = playlist()[..8].iter().map(|x| x.id.clone()).collect();
        assert_eq!(ids(&s), want);
        let why = s.queue.iter().nth(4).and_then(|i| i.why.clone());
        assert_eq!(why.map(|w| w.code), Some(WhyCode::FromPlaylist { name: "Mix".into() }));
        // Shuffle: random songs of the playlist, none queued twice.
        s.queue.toggle_shuffle();
        while s.queue.upcoming() > 0 {
            s.queue.advance();
        }
        let _ = s.on_track_changed();
        assert_eq!(s.queue.len(), 12);
        let all: HashSet<String> = playlist().iter().map(|x| x.id.clone()).collect();
        let queued: HashSet<String> = ids(&s).into_iter().collect();
        assert_eq!(queued.len(), 12, "no song twice");
        assert!(queued.is_subset(&all), "only songs of the playlist");
    }

    #[test]
    fn the_auto_dj_ranks_the_playlist_songs_with_its_own_and_they_leave_the_source() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = true;
        s.config.settings.auto_dj.item_count = 4;
        start(&mut s, Some(0), false);
        let left = s.queue.source().map(|p| p.len()).unwrap();
        fill(&mut s, crate::demo::album_songs(5));
        let added: Vec<_> = s.queue.iter().skip(4).collect();
        assert!(!added.is_empty());
        let from_playlist: Vec<_> = added
            .iter()
            .filter(|i| matches!(i.why.as_ref().map(|w| &w.code), Some(WhyCode::FromPlaylist { .. })))
            .collect();
        let own = added.len() - from_playlist.len();
        assert!(
            !from_playlist.is_empty() && own > 0,
            "both mix: {} playlist, {own} own",
            from_playlist.len()
        );
        assert!(from_playlist.iter().all(|i| i.auto), "the DJ queued them");
        assert_eq!(s.queue.source().map(|p| p.len()), Some(left - from_playlist.len()));
    }

    #[test]
    fn an_exhausted_playlist_leaves_the_dj_on_its_own() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = true;
        s.config.settings.auto_dj.item_count = 10;
        let how = PlaylistStart { name: "Six".into(), shuffle: false, row: Some(0) };
        let _ = s.apply_to_songs(MenuAction::PlayPlaylist(how), crate::demo::album_songs(0)[..6].to_vec());
        assert_eq!(s.queue.source().map(|p| p.len()), Some(2));
        fill(&mut s, crate::demo::album_songs(5));
        assert!(s.queue.source().is_none(), "both songs left were queued, the source is gone");
        // The next fill is the Auto-DJ's own.
        let before = s.queue.len();
        fill(&mut s, crate::demo::album_songs(6));
        assert!(s.queue.len() > before);
        assert!(
            s.queue
                .iter()
                .skip(before)
                .all(|i| !matches!(i.why.as_ref().map(|w| &w.code), Some(WhyCode::FromPlaylist { .. })))
        );
    }

    #[test]
    fn songs_played_or_queued_by_hand_leave_the_source() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = true;
        start(&mut s, Some(0), false);
        let left = s.queue.source().map(|p| p.len()).unwrap();
        s.queue.enqueue(vec![playlist()[10].clone()]);
        let _ = s.on_track_changed();
        assert_eq!(s.queue.source().map(|p| p.len()), Some(left - 1));
        assert!(!s.queue.source().unwrap().contains(&playlist()[10]));
    }

    #[test]
    fn replacing_the_queue_ends_the_playlist_source() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = true;
        start(&mut s, Some(0), false);
        let _ = s.apply_to_songs(MenuAction::Play, crate::demo::album_songs(6));
        assert!(s.queue.source().is_none());
    }

    #[test]
    fn the_ai_dj_gets_the_playlist_songs_left_as_candidates() {
        let mut s = boot();
        s.demo = false; // the AI DJ is never on in demo mode
        s.config.settings.ai_dj.enabled = true;
        start(&mut s, Some(0), false);
        let exclude: HashSet<String> = s.queue.iter().map(|i| song_key(&i.song)).collect();
        let (name, songs) = s.ai_dj_playlist(&exclude).expect("candidates");
        assert_eq!(name, "Mix");
        assert_eq!(songs.len(), playlist_source::AI_DJ_CANDIDATES.min(playlist().len() - 4));
        assert!(songs.iter().all(|x| !exclude.contains(&song_key(x))));
        // Its set took two of them: they leave the source.
        let left = s.queue.source().unwrap().len();
        s.playlist_taken(songs.iter().take(2));
        assert_eq!(s.queue.source().unwrap().len(), left - 2);
    }

    #[test]
    fn a_playlist_row_double_click_with_a_dj_queues_the_block() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = true;
        let p = crate::demo::playlists().into_iter().next().expect("a demo playlist");
        s.playlist_page.id = Some(p.id.clone());
        s.library.playlist = Some(crate::app::PlaylistDetail { playlist: p.clone(), songs: playlist() });
        s.playlist_rows_sync();
        assert_eq!(s.playlist_rows(&p.id).len(), playlist().len());
        let row =
            ListMsg::PlayRow(ListId::Playlist(p.id.clone()), 2, listen_core::settings::PlayBehavior::Now);
        let _ = s.update(Message::List(row));
        assert_eq!(s.queue.len(), 4, "{:?}", ids(&s));
        assert_eq!(s.queue.source().map(|x| x.name.clone()), Some(p.name.clone()));
    }
}
