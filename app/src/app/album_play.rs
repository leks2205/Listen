//! Album Play in the desktop app: a toggle next to every play mode. While it is on, each song a picker
//! chooses is only the seed and its whole album is queued, track 1 to the last
//! (`listen_core::album_play`, the albums fetched by `listen_source::album_play`):
//! - the Auto-DJ and autoplay queue one album per fill, from their top pick ([`AlbumPlayFor::AutoDj`]);
//! - the AI DJ expands its set inside its plan (`dj.rs`), so its break airs before track 1;
//! - a list started with Play (playlist, search results, a song, a radio) plays each song's album in
//!   list order; an album page plays as it is;
//! - turning it on swaps the picks still to come for their albums, turning it off takes the albums
//!   still to come out again (the one that plays finishes);
//! - shuffle moves whole albums (`Queue::set_album_blocks`).

use super::{Listen, Message};
use iced::Task;
use listen_core::album_play::albums_of;
use listen_core::history::Picker;
use listen_core::model::Song;
use listen_core::queue::{Why, WhyCode};
use std::collections::HashSet;

/// Albums a list started with Play becomes at most (a long playlist would otherwise fetch hundreds).
pub const LIST_ALBUMS: usize = 40;
/// Songs of a list started with Play that are looked at for its albums (videos are searched for their
/// song first); later songs are left out (40 albums are a day of music).
pub const LIST_SONGS: usize = 120;
/// Songs looked at for the first album (the next one counts when the first song's album is skipped).
const FIRST_SONGS: usize = 5;

/// What an Album Play expansion was asked for.
#[derive(Debug, Clone)]
pub enum AlbumPlayFor {
    /// An Auto-DJ or autoplay fill; the number is the Auto-DJ generation it belongs to (`autodj_gen`).
    AutoDj(u64),
    /// Album Play turned on: these upcoming picks (`uids`) are swapped for their albums, unless the queue
    /// was cleared or replaced meanwhile (`generation`: `album_list_gen`).
    Swap { generation: u64, uids: Vec<u64> },
    /// A list started with Play (`list`: from the song started on): its first album, which starts
    /// playing; the albums of the rest of the list follow it.
    ListFirst {
        generation: u64,
        list: Vec<Song>,
        reseed: bool,
        /// A playlist started with a DJ on: the queue's source once the first album is the queue.
        source: Option<listen_core::playlist_source::PlaylistSource>,
    },
    /// The rest of a list started with Play, appended after its first album.
    ListRest(u64),
}

impl Listen {
    /// Album Play is on.
    pub fn album_play_on(&self) -> bool {
        self.config.settings.playback.album_play
    }

    /// Albums played or queued this session (the queue's albums but those of `except`, and every album
    /// Album Play queued); bridges and DJ clips don't count.
    pub(super) fn albums_played(&self, except: &[u64]) -> HashSet<String> {
        let mut played = albums_of(
            self.queue.iter().filter(|i| i.bridge.is_none() && !except.contains(&i.uid)).map(|i| &i.song),
        );
        played.extend(self.album_play_seen.iter().cloned());
        played
    }

    /// Fetches the albums of `picks` and expands them (at most `limit` albums or lone songs) in a task
    /// that answers with [`Message::AlbumPlayExpanded`].
    pub(super) fn album_play_task(
        &self,
        picks: Vec<(Song, Why)>,
        played: HashSet<String>,
        limit: usize,
        purpose: AlbumPlayFor,
    ) -> Task<Message> {
        let sources = self.sources.clone();
        let skip_singles = self.config.settings.playback.skip_singles;
        Task::perform(
            async move {
                listen_source::album_play::expand(
                    |s: &Song| sources.get(&s.server_id).cloned(),
                    picks,
                    &played,
                    skip_singles,
                    limit,
                )
                .await
            },
            move |picks| Message::AlbumPlayExpanded(purpose.clone(), picks),
        )
    }

    /// An expansion came back.
    pub(super) fn album_play_expanded(
        &mut self,
        purpose: AlbumPlayFor,
        picks: Vec<(Song, Why)>,
    ) -> Task<Message> {
        match purpose {
            AlbumPlayFor::AutoDj(generation) => {
                if generation != self.autodj_gen {
                    tracing::info!(
                        "Album Play: dropped an album that came back after a newer fill was asked for"
                    );
                    return Task::none();
                }
                self.autodj_busy = false;
                self.autodj_since = None;
                self.album_play_seen.extend(albums_of(picks.iter().map(|(s, _)| s)));
                if picks.is_empty() {
                    tracing::info!("Album Play: every album of this fill was played already");
                    return Task::none();
                }
                tracing::info!(
                    "Album Play: the Auto-DJ queued {} tracks of “{}”",
                    picks.len(),
                    album_name(&picks)
                );
                let focus = self.config.settings.auto_dj.focus;
                self.autodj_queue(picks, focus)
            }
            AlbumPlayFor::Swap { generation, uids } => {
                if generation != self.album_list_gen || !self.album_play_on() {
                    return Task::none();
                }
                self.album_play_seen.extend(albums_of(picks.iter().map(|(s, _)| s)));
                let new = self.queue.swap_upcoming(&uids, picks);
                if let Some(&first) = new.first() {
                    self.dj_break_moved(&uids, first);
                }
                tracing::info!(
                    "Album Play on: {} upcoming picks became {} album tracks",
                    uids.len(),
                    new.len()
                );
                self.after_queue_change()
            }
            AlbumPlayFor::ListFirst { generation, list, reseed, source } => {
                if generation != self.album_list_gen {
                    return Task::none();
                }
                // The old queue played on until now and may have asked for more songs.
                self.autodj_outdated();
                if picks.is_empty() {
                    // Nothing to expand (the first song's album is a single that is skipped): the list
                    // plays as it is.
                    self.note_skip();
                    self.queue.set(list, 0);
                    self.queue.set_source(source);
                    return self.list_started(reseed);
                }
                let rest: Vec<Song> = list.into_iter().skip(1).collect();
                self.album_play_seen.extend(albums_of(picks.iter().map(|(s, _)| s)));
                let played = albums_of(picks.iter().map(|(s, _)| s));
                self.note_skip();
                self.queue.set_with_whys(user_whys(picks));
                self.queue.set_source(source);
                let start = self.list_started(reseed);
                if rest.is_empty() {
                    return start;
                }
                let more = self.album_play_task(
                    user_picks(rest),
                    played,
                    LIST_ALBUMS,
                    AlbumPlayFor::ListRest(generation),
                );
                Task::batch([start, more])
            }
            AlbumPlayFor::ListRest(generation) => {
                if generation != self.album_list_gen || picks.is_empty() {
                    return Task::none();
                }
                self.album_play_seen.extend(albums_of(picks.iter().map(|(s, _)| s)));
                self.queue.add_with_whys(user_whys(picks));
                self.after_queue_change()
            }
        }
    }

    /// The first album of a list started with Play is the queue now: play it, and with the AI DJ on seed
    /// the DJ with it (a reseed when the list was started came too early: the queue was still the old
    /// one). `reseed`: the list is one song the AI DJ plays alone.
    fn list_started(&mut self, reseed: bool) -> Task<Message> {
        let start = self.start_current();
        if reseed || self.ai_dj_on() {
            self.dj_reseed();
        }
        if self.similar_after.take() == Some(self.album_list_gen) {
            return Task::batch([start, self.fetch_autodj()]);
        }
        start
    }

    /// The queue is replaced or cleared: whatever was still being fetched to go behind the old one (the
    /// other albums of a list, an Auto-DJ fill, an AI DJ set) is dropped when it arrives.
    pub(super) fn queue_replaced(&mut self) {
        self.album_list_gen += 1;
        self.asks.queue_replaced();
        self.failures = 0;
        self.autodj_outdated();
        self.dj_plan_outdated();
    }

    /// Plays a list the user started (from `start`) as albums: the first album starts as soon as it is
    /// fetched, the others follow. `None` when Album Play leaves the list as it is: Album Play is off,
    /// or the list is one album already (an album page, a disc of it).
    pub(super) fn album_play_list(
        &mut self,
        songs: &[Song],
        start: usize,
        reseed: bool,
    ) -> Option<Task<Message>> {
        self.album_play_list_from(songs, start, reseed, None)
    }

    /// [`Self::album_play_list`] for a playlist started with a DJ on: `source` becomes the queue's source
    /// once the first album is the queue.
    pub(super) fn album_play_list_from(
        &mut self,
        songs: &[Song],
        start: usize,
        reseed: bool,
        source: Option<listen_core::playlist_source::PlaylistSource>,
    ) -> Option<Task<Message>> {
        self.queue_replaced();
        if !self.album_play_on() || songs.is_empty() {
            return None;
        }
        let keys: HashSet<Option<String>> = songs.iter().map(listen_core::album_play::album_key).collect();
        if songs.len() > 1 && keys.len() == 1 && keys.iter().all(Option::is_some) {
            return None;
        }
        let list: Vec<Song> = songs[start.min(songs.len() - 1)..].iter().take(LIST_SONGS).cloned().collect();
        let generation = self.album_list_gen;
        let first = user_picks(list.iter().take(FIRST_SONGS).cloned().collect());
        // A list the user starts plays even an album heard earlier: only its own repeats collapse.
        let purpose = AlbumPlayFor::ListFirst { generation, list, reseed, source };
        let fetch = self.album_play_task(first, HashSet::new(), 1, purpose);
        Some(self.asked(super::asks::Ask::Play, fetch))
    }

    /// The Album Play toggle (player bar, queue header, tray, hotkey): saved like every setting.
    pub(super) fn set_album_play(&mut self, on: bool) -> Task<Message> {
        self.config.settings.playback.album_play = on;
        self.queue.set_album_blocks(on);
        if on {
            // The picks still to come become their albums; the song that plays now plays to its end.
            let picks = self.queue.upcoming_auto_picks();
            if picks.is_empty() {
                return Task::none();
            }
            let uids: Vec<u64> = picks.iter().map(|p| p.0).collect();
            let played = self.albums_played(&uids);
            let picks = picks.into_iter().map(|(_, song, why)| (song, why)).collect();
            let purpose = AlbumPlayFor::Swap { generation: self.album_list_gen, uids };
            return self.album_play_task(picks, played, usize::MAX, purpose);
        }
        // Off: the album that plays finishes, the albums still to come go (the pickers go on after it).
        self.album_list_gen += 1;
        let gone = self.queue.drop_upcoming_albums();
        if gone.is_empty() {
            return Task::none();
        }
        tracing::info!("Album Play off: {} upcoming album tracks taken out", gone.len());
        self.after_queue_change()
    }

    /// The next song changed under the player: it prefetches the new one.
    fn after_queue_change(&mut self) -> Task<Message> {
        if self.queue.current().is_none() && self.queue.upcoming() > 0 && self.playback.idle {
            return self.start_added();
        }
        self.refresh_next()
    }
}

/// The songs of a list as picks for the expansion: the user's own (they keep no reason).
fn user_picks(songs: Vec<Song>) -> Vec<(Song, Why)> {
    songs.into_iter().map(|s| (s, Why::new(Picker::User, WhyCode::NewToYou))).collect()
}

/// Expanded user picks for the queue: the user's songs without a reason, the album tracks around them
/// with theirs ("From the album of …").
fn user_whys(picks: Vec<(Song, Why)>) -> Vec<(Song, Option<Why>)> {
    picks.into_iter().map(|(s, w)| (s, (w.picker != Picker::User).then_some(w))).collect()
}

/// The album of the first expanded track, for the log.
fn album_name(picks: &[(Song, Why)]) -> String {
    picks.first().and_then(|(s, _)| s.album.clone()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::AutoDjFill;
    use listen_core::model::Album;
    use std::collections::HashMap;

    /// Demo app in Auto-DJ mode with Album Play on, the first demo album playing on its first song.
    fn boot() -> Listen {
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ..crate::Args::default() });
        s.config.settings.ai_dj.enabled = false;
        s.config.settings.auto_dj.enabled = true;
        s.config.settings.queue.confirm_queue_changes = false;
        let _ = s.set_album_play(true);
        s
    }

    fn library() -> HashMap<String, Album> {
        crate::demo::albums().into_iter().map(|a| (listen_core::album_play::album_key_of(&a), a)).collect()
    }

    /// The expansion the source step would return, from the demo albums (no network in tests).
    fn expanded(picks: Vec<(Song, Why)>, played: &HashSet<String>, limit: usize) -> Vec<(Song, Why)> {
        let albums = library();
        iced::futures::executor::block_on(listen_source::album_play::expand_with(
            picks.into_iter().map(|p| (p, ())).collect(),
            |_: &(Song, Why), ()| async { None },
            |id: String, ()| {
                let a = albums.values().find(|a| a.id == id).cloned().ok_or_else(|| "no album".to_string());
                async move { a }
            },
            played,
            false,
            limit,
        ))
    }

    fn ids(s: &Listen) -> Vec<String> {
        s.queue.iter().map(|i| i.song.id.clone()).collect()
    }

    fn album_ids(index: usize) -> Vec<String> {
        listen_core::album_play::order_album(crate::demo::albums()[index].songs.clone())
            .into_iter()
            .map(|s| s.id)
            .collect()
    }

    /// Delivers an Auto-DJ fill of `songs` and then the album step the fill asked for.
    fn fill(s: &mut Listen, songs: Vec<Song>) {
        s.autodj_gen += 1;
        s.autodj_busy = true;
        s.autodj_for_ai = false;
        let generation = s.autodj_generation();
        let fill = AutoDjFill { songs, similar: Default::default(), seed: "x".into() };
        let _ = s.update(Message::AutoDjFilled(generation, Ok(fill)));
        assert!(s.autodj_busy, "the fill waits for its album");
        let picks = s.album_play_pending.take().expect("the fill asked for an album");
        let played = s.albums_played(&[]);
        let out = expanded(picks, &played, 1);
        let _ = s.update(Message::AlbumPlayExpanded(AlbumPlayFor::AutoDj(generation), out));
    }

    #[test]
    fn autoplay_with_album_play_queues_the_picks_album_in_track_order() {
        let mut s = boot();
        s.queue.set(crate::demo::album_songs(0), 0);
        // The top pick is track 3 of the second album: the whole album comes, from track 1.
        let mut picks = crate::demo::album_songs(1);
        picks.rotate_left(2);
        fill(&mut s, picks);
        let n = crate::demo::album_songs(0).len();
        assert_eq!(ids(&s)[n..], album_ids(1)[..]);
        assert!(!s.autodj_busy);
        // One track is the seed (the Auto-DJ's top pick, with its reason); the others name it.
        let items: Vec<_> = s.queue.iter().skip(n).collect();
        let seeds: Vec<_> =
            items.iter().filter(|i| i.why.as_ref().is_some_and(|w| w.picker == Picker::AutoDj)).collect();
        assert_eq!(seeds.len(), 1, "only the top pick is a seed");
        let from = WhyCode::FromAlbumOf { seed: seeds[0].song.title.clone() };
        assert_eq!(
            items.iter().filter(|i| i.why.as_ref().map(|w| &w.code) == Some(&from)).count(),
            items.len() - 1
        );
    }

    #[test]
    fn an_album_already_played_is_skipped_by_the_next_fill() {
        let mut s = boot();
        s.queue.set(crate::demo::album_songs(0), 0);
        fill(&mut s, crate::demo::album_songs(1));
        let len = s.queue.len();
        // The same album again, then the third: only the third comes.
        let mut again = crate::demo::album_songs(1);
        again.extend(crate::demo::album_songs(2));
        s.session_played.clear();
        fill(&mut s, again);
        assert_eq!(ids(&s)[len..], album_ids(2)[..]);
    }

    #[test]
    fn two_seeds_from_one_album_give_one_album() {
        let s = boot();
        let songs = crate::demo::album_songs(1);
        let picks = vec![
            (songs[2].clone(), Why::new(Picker::AiDj, WhyCode::AiDj { note: "a".into() })),
            (songs[0].clone(), Why::new(Picker::AiDj, WhyCode::AiDj { note: "b".into() })),
        ];
        let out = expanded(picks, &s.albums_played(&[]), usize::MAX);
        assert_eq!(out.iter().map(|(s, _)| s.id.clone()).collect::<Vec<_>>(), album_ids(1));
        // Each picked track keeps its own note.
        assert_eq!(out[0].1.code, WhyCode::AiDj { note: "b".into() });
        assert_eq!(out[2].1.code, WhyCode::AiDj { note: "a".into() });
        assert_eq!(out[1].1.picker, Picker::Album);
    }

    #[test]
    fn turning_it_on_swaps_the_upcoming_auto_picks() {
        let mut s = boot();
        let _ = s.set_album_play(false);
        s.queue.set(crate::demo::album_songs(0)[..1].to_vec(), 0);
        let pick = crate::demo::album_songs(2)[1].clone();
        s.queue.add_picked(vec![(pick.clone(), Why::new(Picker::AutoDj, WhyCode::NewToYou))]);
        s.queue.enqueue(vec![crate::demo::album_songs(3)[0].clone()]);
        let _ = s.update(Message::ToggleAlbumPlay);
        assert!(s.album_play_on() && s.config.settings.playback.album_play);
        let picks = s.queue.upcoming_auto_picks();
        let uids: Vec<u64> = picks.iter().map(|p| p.0).collect();
        let out = expanded(
            picks.into_iter().map(|(_, s, w)| (s, w)).collect(),
            &s.albums_played(&uids),
            usize::MAX,
        );
        let swap = AlbumPlayFor::Swap { generation: s.album_list_gen, uids };
        let _ = s.update(Message::AlbumPlayExpanded(swap, out));
        let mut want =
            vec![crate::demo::album_songs(0)[0].id.clone(), crate::demo::album_songs(3)[0].id.clone()];
        want.extend(album_ids(2));
        assert_eq!(ids(&s), want, "the manual song stays next, the pick became its album");
    }

    #[test]
    fn albums_for_the_old_queue_stay_out_of_a_new_or_cleared_one() {
        let clear = |s: &mut Listen| s.update(Message::Queue(crate::app::queue_ui::QueueMsg::ClearConfirmed));
        let play = |s: &mut Listen| s.play_songs(crate::demo::album_songs(3), 0);
        type Change = fn(&mut Listen) -> Task<Message>;
        for (change, want) in [(clear as Change, vec![]), (play as Change, album_ids(3))] {
            let mut s = boot();
            let _ = s.set_album_play(false);
            s.queue.set(crate::demo::album_songs(0)[..1].to_vec(), 0);
            let pick = (crate::demo::album_songs(2)[1].clone(), Why::new(Picker::AutoDj, WhyCode::NewToYou));
            let uids = s.queue.add_picked(vec![pick.clone()]);
            let _ = s.update(Message::ToggleAlbumPlay);
            let swap = AlbumPlayFor::Swap { generation: s.album_list_gen, uids };
            let out = expanded(vec![pick], &HashSet::new(), usize::MAX);
            let _ = change(&mut s);
            let _ = s.update(Message::AlbumPlayExpanded(swap, out));
            assert_eq!(ids(&s), want);
        }
    }

    #[test]
    fn turning_it_off_keeps_the_current_album() {
        let mut s = boot();
        s.queue.set(crate::demo::album_songs(0)[..1].to_vec(), 0);
        fill(&mut s, crate::demo::album_songs(1));
        fill(&mut s, crate::demo::album_songs(2));
        // Into the second album (its track 2).
        let _ = s.queue.skip_next();
        let _ = s.queue.skip_next();
        let playing = s.queue.current().unwrap().song.clone();
        let _ = s.update(Message::ToggleAlbumPlay);
        assert!(!s.album_play_on());
        let rest: Vec<String> = s.queue.iter().skip(1).map(|i| i.song.id.clone()).collect();
        assert_eq!(rest, album_ids(1), "the album that plays finishes, the next one is gone");
        assert_eq!(s.queue.current().unwrap().song.id, playing.id);
    }

    #[test]
    fn a_playlist_started_with_play_becomes_its_albums_but_an_album_page_does_not() {
        let mut s = boot();
        // An album plays as it is, from the clicked track.
        let album = crate::demo::album_songs(1);
        assert!(s.album_play_list(&album, 2, false).is_none());
        // A playlist of songs from two albums: both albums, in list order, from track 1.
        let list = vec![crate::demo::album_songs(2)[1].clone(), crate::demo::album_songs(1)[0].clone()];
        assert!(s.album_play_list(&list, 0, false).is_some());
        let generation = s.album_list_gen;
        let first = expanded(user_picks(list[..1].to_vec()), &HashSet::new(), 1);
        let rest = list[1..].to_vec();
        let _ = s.update(Message::AlbumPlayExpanded(
            AlbumPlayFor::ListFirst { generation, list: list.clone(), reseed: false, source: None },
            first.clone(),
        ));
        assert_eq!(ids(&s), album_ids(2));
        assert_eq!(
            s.queue.current().map(|i| i.song.id.clone()),
            Some(album_ids(2)[0].clone()),
            "track 1 plays first"
        );
        let more = expanded(user_picks(rest), &albums_of(first.iter().map(|(s, _)| s)), LIST_ALBUMS);
        let _ = s.update(Message::AlbumPlayExpanded(AlbumPlayFor::ListRest(generation), more));
        let mut want = album_ids(2);
        want.extend(album_ids(1));
        assert_eq!(ids(&s), want);
        // The user's own song carries no reason; the album tracks around it say whose album they are.
        assert!(s.queue.iter().all(|i| !i.auto));
        assert!(s.queue.iter().any(|i| i.why.as_ref().is_some_and(|w| w.picker == Picker::Album)));
    }

    #[test]
    fn a_radio_with_album_play_is_seeded_by_its_own_song() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = false;
        s.demo = false;
        s.queue.set(crate::demo::album_songs(0), 0);
        let song = crate::demo::album_songs(2)[1].clone();
        let fake = Counting { playlist: vec![], reads: Default::default(), writes: Default::default() };
        s.sources.insert(song.server_id.clone(), std::sync::Arc::new(fake));
        use crate::app::menu::{MenuAction, MenuMsg};
        let _ = s.update(Message::Menu(MenuMsg::Songs(MenuAction::StartRadio, Ok(vec![song.clone()]))));
        assert!(!s.autodj_busy, "not yet: the old song still plays");
        let generation = s.album_list_gen;
        let first = expanded(user_picks(vec![song.clone()]), &HashSet::new(), 1);
        let for_first = AlbumPlayFor::ListFirst { generation, list: vec![song], reseed: false, source: None };
        let _ = s.update(Message::AlbumPlayExpanded(for_first, first));
        assert_eq!(ids(&s), album_ids(2));
        assert!(s.autodj_busy, "similar songs are on their way");
    }

    /// A list of two albums was started with Play; its first album is there, the second still on its way.
    fn list_with_its_rest_on_the_way(s: &mut Listen) -> (AlbumPlayFor, Vec<(Song, Why)>) {
        let list = vec![crate::demo::album_songs(2)[1].clone(), crate::demo::album_songs(1)[0].clone()];
        let _ = s.play_songs(list.clone(), 0);
        let generation = s.album_list_gen;
        let first = expanded(user_picks(list[..1].to_vec()), &HashSet::new(), 1);
        let rest = expanded(user_picks(list[1..].to_vec()), &HashSet::new(), LIST_ALBUMS);
        let for_first = AlbumPlayFor::ListFirst { generation, list, reseed: false, source: None };
        let _ = s.update(Message::AlbumPlayExpanded(for_first, first));
        assert_eq!(ids(s), album_ids(2));
        (AlbumPlayFor::ListRest(generation), rest)
    }

    #[test]
    fn the_rest_of_an_old_list_stays_out_of_a_new_or_cleared_queue() {
        let clear = || Message::Queue(crate::app::queue_ui::QueueMsg::ClearConfirmed);
        let mut s = boot();
        let (rest, songs) = list_with_its_rest_on_the_way(&mut s);
        let _ = s.update(clear());
        let _ = s.update(Message::AlbumPlayExpanded(rest, songs));
        assert!(s.queue.is_empty(), "a cleared queue stays empty");

        let (rest, songs) = list_with_its_rest_on_the_way(&mut s);
        let _ = s.play_songs(crate::demo::album_songs(3), 0);
        let _ = s.update(Message::AlbumPlayExpanded(rest, songs));
        assert_eq!(ids(&s), album_ids(3), "the album that was started, and nothing else");

        // Cleared before even the first album was there.
        let list = vec![crate::demo::album_songs(2)[1].clone(), crate::demo::album_songs(1)[0].clone()];
        let _ = s.play_songs(list.clone(), 0);
        let generation = s.album_list_gen;
        let _ = s.update(clear());
        let first = expanded(user_picks(list[..1].to_vec()), &HashSet::new(), 1);
        let for_first = AlbumPlayFor::ListFirst { generation, list, reseed: false, source: None };
        let _ = s.update(Message::AlbumPlayExpanded(for_first, first));
        assert!(s.queue.is_empty() && !s.playback.playing);
    }

    #[test]
    fn shuffle_with_album_play_moves_whole_albums() {
        let mut s = boot();
        let mut songs = Vec::new();
        for i in 0..4 {
            songs.extend(listen_core::album_play::order_album(crate::demo::album_songs(i)));
        }
        s.queue.set(songs, 0);
        let _ = s.update(Message::SetPlayMode(crate::app::play_mode::PlayMode::Shuffle));
        // Each album's tracks stay together and in order.
        let order: Vec<Song> = s.queue.iter().map(|i| i.song.clone()).collect();
        let mut seen: Vec<Option<String>> = Vec::new();
        for w in order.windows(2) {
            if w[0].album_id != w[1].album_id {
                assert!(!seen.contains(&w[1].album_id), "an album was split");
                seen.push(w[0].album_id.clone());
            } else {
                assert!(w[0].track_number < w[1].track_number);
            }
        }
    }

    /// A source that serves the demo albums and an open playlist, and records every call that would
    /// change a playlist, a favourite, a rating or the server's play queue.
    struct Counting {
        playlist: Vec<Song>,
        reads: std::sync::Mutex<Vec<String>>,
        writes: std::sync::Mutex<Vec<String>>,
    }

    impl Counting {
        fn read(&self, what: String) {
            self.reads.lock().unwrap().push(what);
        }
        fn wrote(&self, what: &str) -> listen_source::Result<()> {
            self.writes.lock().unwrap().push(what.to_string());
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl listen_source::MusicSource for Counting {
        fn kind(&self) -> listen_core::model::SourceKind {
            listen_core::model::SourceKind::Subsonic
        }
        fn capabilities(&self) -> listen_source::Capabilities {
            listen_source::Capabilities::all()
        }
        async fn ping(&self) -> listen_source::Result<()> {
            Ok(())
        }
        async fn albums(
            &self,
            _: &listen_source::AlbumQuery,
        ) -> listen_source::Result<listen_core::model::Page<Album>> {
            Err(listen_source::SourceError::Unsupported)
        }
        async fn album(&self, id: &str) -> listen_source::Result<Album> {
            self.read(format!("album {id}"));
            crate::demo::albums()
                .into_iter()
                .find(|a| a.id == id)
                .ok_or(listen_source::SourceError::Unsupported)
        }
        async fn artists(
            &self,
            _: &listen_source::ListQuery,
        ) -> listen_source::Result<listen_core::model::Page<listen_core::model::Artist>> {
            Err(listen_source::SourceError::Unsupported)
        }
        async fn artist(&self, _: &str) -> listen_source::Result<listen_core::model::Artist> {
            Err(listen_source::SourceError::Unsupported)
        }
        async fn artist_albums(&self, _: &str) -> listen_source::Result<Vec<Album>> {
            Err(listen_source::SourceError::Unsupported)
        }
        async fn top_songs(
            &self,
            _: &listen_core::model::Artist,
            _: usize,
        ) -> listen_source::Result<Vec<Song>> {
            Err(listen_source::SourceError::Unsupported)
        }
        async fn songs(
            &self,
            _: &listen_source::SongQuery,
        ) -> listen_source::Result<listen_core::model::Page<Song>> {
            Err(listen_source::SourceError::Unsupported)
        }
        async fn random_songs(&self, _: usize, _: Option<&str>) -> listen_source::Result<Vec<Song>> {
            Err(listen_source::SourceError::Unsupported)
        }
        async fn search(
            &self,
            text: &str,
            _: usize,
        ) -> listen_source::Result<listen_core::model::SearchResults> {
            self.read(format!("search {text}"));
            Ok(listen_core::model::SearchResults::default())
        }
        async fn playlists(&self) -> listen_source::Result<Vec<listen_core::model::Playlist>> {
            Ok(vec![])
        }
        async fn playlist_songs(&self, _: &str) -> listen_source::Result<Vec<Song>> {
            Ok(self.playlist.clone())
        }
        async fn stream(&self, song: &Song) -> listen_source::Result<listen_source::StreamSource> {
            Ok(listen_source::StreamSource::direct(format!("https://music.example/{}", song.id)))
        }
        fn image_url(&self, _: &listen_core::model::ImageRef, _: u32) -> Option<String> {
            None
        }
        // Everything that writes.
        async fn create_playlist(
            &self,
            _: &str,
            _: &[String],
        ) -> listen_source::Result<listen_core::model::Playlist> {
            self.wrote("create_playlist")?;
            Err(listen_source::SourceError::Unsupported)
        }
        async fn add_to_playlist(&self, _: &str, _: &[String]) -> listen_source::Result<()> {
            self.wrote("add_to_playlist")
        }
        async fn remove_from_playlist(&self, _: &str, _: &[usize]) -> listen_source::Result<()> {
            self.wrote("remove_from_playlist")
        }
        async fn create_smart_playlist(
            &self,
            _: &listen_source::SmartPlaylistDef,
        ) -> listen_source::Result<listen_core::model::Playlist> {
            self.wrote("create_smart_playlist")?;
            Err(listen_source::SourceError::Unsupported)
        }
        async fn update_smart_playlist(
            &self,
            _: &str,
            _: &listen_source::SmartPlaylistDef,
        ) -> listen_source::Result<()> {
            self.wrote("update_smart_playlist")
        }
        async fn delete_playlist(&self, _: &str) -> listen_source::Result<()> {
            self.wrote("delete_playlist")
        }
        async fn rename_playlist(&self, _: &str, _: &str) -> listen_source::Result<()> {
            self.wrote("rename_playlist")
        }
        async fn create_playlist_full(
            &self,
            _: &listen_source::NewPlaylist,
            _: &[String],
        ) -> listen_source::Result<listen_core::model::Playlist> {
            self.wrote("create_playlist_full")?;
            Err(listen_source::SourceError::Unsupported)
        }
        async fn set_playlist_order(&self, _: &str, _: &[usize]) -> listen_source::Result<()> {
            self.wrote("set_playlist_order")
        }
        async fn delete_playlist_image(&self, _: &str) -> listen_source::Result<()> {
            self.wrote("delete_playlist_image")
        }
        async fn move_in_playlist(&self, _: &str, _: usize, _: usize) -> listen_source::Result<()> {
            self.wrote("move_in_playlist")
        }
        async fn update_playlist(
            &self,
            _: &str,
            _: &listen_source::PlaylistUpdate,
        ) -> listen_source::Result<()> {
            self.wrote("update_playlist")
        }
        async fn upload_playlist_image(&self, _: &str, _: &[u8], _: &str) -> listen_source::Result<()> {
            self.wrote("upload_playlist_image")
        }
        async fn set_favorite(&self, _: &[String], _: bool) -> listen_source::Result<()> {
            self.wrote("set_favorite")
        }
        async fn set_disliked(&self, _: &[String], _: bool) -> listen_source::Result<()> {
            self.wrote("set_disliked")
        }
        async fn set_favorite_items(
            &self,
            _: listen_source::ItemKind,
            _: &[String],
            _: bool,
        ) -> listen_source::Result<()> {
            self.wrote("set_favorite_items")
        }
        async fn set_rating(&self, _: &str, _: u8) -> listen_source::Result<()> {
            self.wrote("set_rating")
        }
        async fn set_item_rating(
            &self,
            _: listen_source::ItemKind,
            _: &str,
            _: u8,
        ) -> listen_source::Result<()> {
            self.wrote("set_item_rating")
        }
        async fn save_play_queue(&self, _: &listen_source::PlayQueue) -> listen_source::Result<()> {
            self.wrote("save_play_queue")
        }
    }

    /// Album Play's network step as the app runs it (`album_play_task`, the AI DJ's plan), through the
    /// app's own sources.
    fn expand_via(
        s: &Listen,
        picks: Vec<(Song, Why)>,
        played: &HashSet<String>,
        limit: usize,
    ) -> Vec<(Song, Why)> {
        let sources = s.sources.clone();
        iced::futures::executor::block_on(listen_source::album_play::expand(
            |song: &Song| sources.get(&song.server_id).cloned(),
            picks,
            played,
            s.config.settings.playback.skip_singles,
            limit,
        ))
    }

    /// Album Play may read albums and write the play queue, nothing else: a playlist started with Play,
    /// an Auto-DJ fill, an AI DJ set and the on/off swap never write a playlist (or a favourite, a
    /// rating, the server's play queue), and the open playlist page keeps its own songs.
    #[test]
    fn album_play_never_writes_a_playlist_and_the_playlist_keeps_its_songs() {
        let mut s = boot();
        let (a, b, c) =
            (crate::demo::album_songs(1), crate::demo::album_songs(2), crate::demo::album_songs(3));
        let list = vec![b[1].clone(), a[0].clone(), c[1].clone()];
        let fake = std::sync::Arc::new(Counting {
            playlist: list.clone(),
            reads: Default::default(),
            writes: Default::default(),
        });
        s.sources.insert(list[0].server_id.clone(), fake.clone());
        // The playlist page is open on it.
        let mut detail = crate::demo::navidrome_playlist();
        detail.songs = list.clone();
        let playlist_id = detail.playlist.id.clone();
        s.library.playlist = Some(detail);
        let _ = s.playlist_page_loaded();
        let rows_before = s.playlist_page.rows.clone();
        assert_eq!(rows_before.len(), list.len());

        // D4: Play on the playlist with Album Play on.
        let _ = s.play_songs(list.clone(), 0);
        let generation = s.album_list_gen;
        let first = expand_via(&s, user_picks(list[..1].to_vec()), &HashSet::new(), 1);
        assert!(!first.is_empty());
        let played = albums_of(first.iter().map(|(x, _)| x));
        let _ = s.update(Message::AlbumPlayExpanded(
            AlbumPlayFor::ListFirst { generation, list: list.clone(), reseed: false, source: None },
            first,
        ));
        let rest = expand_via(&s, user_picks(list[1..].to_vec()), &played, LIST_ALBUMS);
        let _ = s.update(Message::AlbumPlayExpanded(AlbumPlayFor::ListRest(generation), rest));
        let mut want = album_ids(2);
        want.extend(album_ids(1));
        want.extend(album_ids(3));
        assert_eq!(ids(&s), want, "the queue holds the albums");

        // An Auto-DJ fill.
        s.autodj_gen += 1;
        s.autodj_busy = true;
        s.autodj_for_ai = false;
        let generation = s.autodj_generation();
        let fill =
            AutoDjFill { songs: crate::demo::album_songs(4), similar: Default::default(), seed: "x".into() };
        let _ = s.update(Message::AutoDjFilled(generation, Ok(fill)));
        let picks = s.album_play_pending.take().expect("the fill asked for an album");
        let out = expand_via(&s, picks, &s.albums_played(&[]), 1);
        let _ = s.update(Message::AlbumPlayExpanded(AlbumPlayFor::AutoDj(generation), out));

        // An AI DJ set.
        s.dj.key = Some("k".into());
        let _ = s.update(Message::SetPlayMode(crate::app::play_mode::PlayMode::AiDj));
        let note = Why::new(Picker::AiDj, WhyCode::AiDj { note: "for you".into() });
        let set = expand_via(
            &s,
            vec![(crate::demo::album_songs(5)[1].clone(), note)],
            &s.albums_played(&[]),
            usize::MAX,
        );
        assert!(!set.is_empty());
        let (songs, whys): (Vec<Song>, Vec<Why>) = set.into_iter().unzip();
        let _ = s.dj_plan_arrives(crate::app::dj::Planned::of(songs, whys));

        // Off and on again: the albums to come go, the picks to come become albums.
        let _ = s.update(Message::ToggleAlbumPlay);
        s.queue.add_picked(vec![(
            crate::demo::album_songs(6)[0].clone(),
            Why::new(Picker::AutoDj, WhyCode::NewToYou),
        )]);
        let _ = s.update(Message::ToggleAlbumPlay);
        let picks = s.queue.upcoming_auto_picks();
        let uids: Vec<u64> = picks.iter().map(|p| p.0).collect();
        let out = expand_via(
            &s,
            picks.into_iter().map(|(_, x, w)| (x, w)).collect(),
            &s.albums_played(&uids),
            usize::MAX,
        );
        let swap = AlbumPlayFor::Swap { generation: s.album_list_gen, uids };
        let _ = s.update(Message::AlbumPlayExpanded(swap, out));
        let _ = s.update(Message::ToggleAlbumPlay);

        assert!(
            fake.reads.lock().unwrap().iter().any(|r| r.starts_with("album ")),
            "the albums came from the source"
        );
        assert_eq!(*fake.writes.lock().unwrap(), Vec::<String>::new(), "Album Play wrote to the server");
        let open = s.library.playlist.as_ref().expect("the playlist is still open");
        assert_eq!(open.playlist.id, playlist_id);
        assert_eq!(
            open.songs.iter().map(|x| &x.id).collect::<Vec<_>>(),
            list.iter().map(|x| &x.id).collect::<Vec<_>>(),
            "the playlist shows its own songs, not the albums"
        );
        s.playlist_rows_sync();
        assert_eq!(s.playlist_page.rows, rows_before);
    }
}
