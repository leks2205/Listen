//! Player-bar transport extras: seek-on-release, Alt+click album jumps and
//! the shuffle-all button; and `keep_going`, the safety net that
//! starts the next queued song when mpv went idle with songs still queued
//! (extend it rather than adding another "music stopped" special case).

use super::menu::{MenuAction, MenuMsg};
use super::{Listen, Message};
use iced::Task;
use std::time::Duration;

/// Songs fetched for the shuffle-all button.
const SHUFFLE_ALL_COUNT: usize = 100;

impl Listen {
    pub(super) fn handle_transport(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::SeekPreview(secs) => self.seek_preview = Some(secs),
            Message::SeekRelease => {
                if let Some(secs) = self.seek_preview.take() {
                    return self.update(Message::Seek(secs));
                }
            }
            Message::NextClick if self.modifiers.alt() => return self.handle(Message::NextAlbum),
            Message::NextClick => return self.handle(Message::Next),
            Message::PreviousClick if self.modifiers.alt() => return self.handle(Message::PreviousAlbum),
            Message::PreviousClick => return self.handle(Message::Previous),
            Message::NextAlbum => {
                self.note_skip();
                self.dj_on_next();
                if self.queue.skip_next_album().is_some() {
                    return self.start_current();
                }
                return self.stop_player();
            }
            Message::PreviousAlbum => {
                // Like Previous: more than 10 s in restarts the song.
                if self.playback.position > Duration::from_secs(10) {
                    return self.update(Message::Seek(0.0));
                }
                self.step_skipping(|q| {
                    q.skip_previous_album();
                });
                return self.start_current();
            }
            Message::ShuffleAll => return self.shuffle_all(),
            _ => {}
        }
        Task::none()
    }

    /// Keeps the music going when mpv went idle while songs are still queued: after a
    /// between-songs DJ clip that had nothing loaded behind it, or a next song whose
    /// stream could not be prepared in time (mpv's next slot stayed empty). Nothing else
    /// would start them — the AI DJ plans only when the queue is empty and the Auto-DJ
    /// fills only on a track change — so playback would stand still until someone
    /// presses play. This holds with every play mode: a finished queue stays finished
    /// because nothing is left to peek at, not because of the mode.
    pub(super) fn keep_going(&mut self) -> Option<Task<Message>> {
        if !self.playback.idle
            || self.playback.playing
            || self.dj_airing()
            || self.dlna_casting()
            || self.jukebox_active()
        {
            return None;
        }
        // Nothing queued: the queue is finished (the AI DJ plans the next set, the
        // Auto-DJ fills in, or playback simply ends).
        let next = self.queue.peek_next().map(|i| i.song.title.clone())?;
        tracing::info!("the player went idle with songs queued; playing “{next}”");
        self.playback.idle = false;
        self.queue.advance();
        Some(self.start_current())
    }

    /// Feishin's "shuffle all": random songs from the playing song's server (or
    /// any), played through the existing "Shuffle" menu action.
    fn shuffle_all(&mut self) -> Task<Message> {
        let server = self.queue.current().map(|i| i.song.server_id.clone());
        let source = server
            .and_then(|id| self.sources.get(&id).cloned())
            .or_else(|| self.sources.iter().min_by_key(|(id, _)| id.0.clone()).map(|(_, s)| s.clone()));
        let Some(source) = source else { return Task::none() };
        Task::perform(
            async move { source.random_songs(SHUFFLE_ALL_COUNT, None).await.map_err(|e| e.to_string()) },
            |r| Message::Menu(MenuMsg::Songs(MenuAction::Shuffle, r)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::PlayerMsg;
    use crate::{Args, demo};
    use listen_player::PlayerEvent;

    fn boot() -> Listen {
        let (mut s, _) = Listen::boot(&Args { demo: true, ..Args::default() });
        s.queue.set(demo::album_songs(0), 0);
        s.playback.playing = true;
        s
    }

    /// mpv reports that it finished the last entry and has nothing to play.
    fn ended(s: &mut Listen) {
        let _ = s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Ended)));
    }

    #[test]
    fn a_finished_song_leaves_the_player_idle() {
        let mut s = boot();
        ended(&mut s);
        assert!(s.playback.idle && !s.playback.playing);
    }

    #[test]
    fn queued_songs_play_on_when_the_player_went_idle() {
        let mut s = boot();
        ended(&mut s);
        let next = s.queue.peek_next().map(|i| i.uid).expect("more songs queued");
        assert!(s.keep_going().is_some(), "the next song is started");
        assert_eq!(s.queue.current().map(|i| i.uid), Some(next));
        assert!(!s.playback.idle);
    }

    #[test]
    fn a_paused_player_is_left_alone() {
        let mut s = boot();
        s.playback.playing = false; // paused: mpv keeps its entry, so it is not idle
        assert!(s.keep_going().is_none());
    }

    #[test]
    fn a_playing_song_is_not_interrupted() {
        let mut s = boot();
        s.playback.idle = true; // a stale flag must not cut a song short
        assert!(s.keep_going().is_none());
    }

    #[test]
    fn queued_songs_play_on_without_a_refill_mode() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = false;
        ended(&mut s);
        assert!(s.keep_going().is_some(), "songs are still queued");
        assert_eq!(s.queue.current_position(), Some(1));
    }

    #[test]
    fn a_finished_queue_stays_finished_without_a_refill_mode() {
        let mut s = boot();
        s.config.settings.auto_dj.enabled = false;
        let songs = demo::album_songs(0);
        s.queue.set(songs.clone(), songs.len() - 1);
        ended(&mut s);
        assert!(s.keep_going().is_none());
    }

    #[test]
    fn the_last_queued_song_is_left_to_the_dj() {
        let mut s = boot();
        let songs = demo::album_songs(0);
        s.queue.set(songs.clone(), songs.len() - 1);
        ended(&mut s);
        assert!(s.queue.peek_next().is_none());
        assert!(s.keep_going().is_none(), "the AI DJ plans the next set");
    }

    #[test]
    fn a_deliberate_stop_is_not_undone() {
        let mut s = boot();
        ended(&mut s);
        let _ = s.stop_player();
        assert!(!s.playback.idle, "stopping clears the idle flag");
    }

    fn fail(s: &mut Listen) {
        let _ = s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Error("loading failed".into()))));
    }

    /// Fails the current song through its whole retry ladder (three retries, then the skip).
    fn fail_ladder(s: &mut Listen) {
        for _ in 0..4 {
            fail(s);
        }
    }

    fn title(s: &Listen) -> String {
        s.queue.current().map(|i| i.song.title.clone()).unwrap_or_default()
    }

    #[test]
    fn a_failing_song_on_repeat_one_is_not_retried_forever() {
        let mut s = boot();
        let songs = demo::album_songs(0);
        s.queue.repeat = listen_core::queue::Repeat::One;
        s.queue.set(songs.clone(), songs.len() - 1);
        fail_ladder(&mut s);
        assert!(!s.playback.playing, "the song that can't play is not started again");
        assert!(s.keep_going().is_none(), "nor restarted by the idle watchdog");
        assert_eq!(s.overlay.toasts.len(), 1, "one error, not one per lap");
    }

    #[test]
    fn a_queue_where_nothing_plays_stops_after_one_lap_on_repeat_all() {
        let mut s = boot();
        let songs = demo::album_songs(0);
        s.queue.repeat = listen_core::queue::Repeat::All;
        for _ in 0..songs.len() {
            fail_ladder(&mut s);
        }
        assert!(!s.playback.playing, "every song failed once: no second lap");
        assert!(s.keep_going().is_none());
    }

    #[test]
    fn a_song_that_played_resets_the_lap() {
        let mut s = boot();
        let songs = demo::album_songs(0);
        s.queue.repeat = listen_core::queue::Repeat::All;
        for _ in 0..songs.len() - 1 {
            fail_ladder(&mut s);
        }
        // The last song plays fine for a while, then fails; the queue wraps to the first song.
        let _ = s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Position(Duration::from_secs(30)))));
        fail_ladder(&mut s);
        assert_eq!(title(&s), songs[0].title, "a skip after a working song is an ordinary skip");
        assert!(s.playback.playing);
    }

    #[test]
    fn a_failing_last_song_without_repeat_leaves_the_queue_open_for_new_songs() {
        let mut s = boot();
        let songs = demo::album_songs(0);
        s.queue.set(songs.clone(), songs.len() - 1);
        fail_ladder(&mut s);
        assert!(!s.playback.playing && s.playback.idle, "idle: whatever gets queued next starts");
    }

    // ---- nothing loaded in mpv ----------------------------------------------------------

    /// The app as it really runs (not demo mode): a deck that takes commands, the first song playing.
    fn live() -> Listen {
        let (mut s, _) = Listen::boot(&Args { ephemeral: true, ..Args::default() });
        let _ = s.update(Message::Deck(0, PlayerMsg::Ready(listen_player::Player::inert())));
        s.queue.set(demo::album_songs(0), 0);
        s.playback.playing = true;
        s.playback.position = Duration::from_secs(50);
        s
    }

    /// [`live`] on the last song.
    fn live_on_the_last_song() -> Listen {
        let mut s = live();
        let songs = demo::album_songs(0);
        s.queue.set(songs.clone(), songs.len() - 1);
        s
    }

    /// The stream of the song being started arrived.
    fn resolved(s: &mut Listen) {
        let current = Ok(listen_player::Track::url("/music/song.flac"));
        let _ = s.update(Message::StreamsResolved { token: s.play_token, current, next: None });
    }

    /// Presses Play and returns where the song is loaded; `None`: nothing was loaded, only unpaused.
    fn press_play(s: &mut Listen) -> Option<Duration> {
        let token = s.play_token;
        let _ = s.update(Message::TogglePlay);
        if s.play_token == token {
            return None;
        }
        Some(s.resume_at.filter(|(t, _)| *t == s.play_token).map_or(Duration::ZERO, |(_, at)| at))
    }

    #[test]
    fn play_after_the_queue_ended_starts_the_last_song_again() {
        let mut s = live_on_the_last_song();
        let last = title(&s);
        ended(&mut s);
        assert_eq!(press_play(&mut s), Some(Duration::ZERO), "mpv is empty: the song is loaded again");
        assert_eq!(title(&s), last);
        resolved(&mut s);
        assert!(s.playback.playing);
        assert_eq!(press_play(&mut s), None, "from here on Play and Pause are mpv's");
        assert!(!s.playback.playing);
    }

    #[test]
    fn play_after_the_queue_ended_goes_on_with_songs_added_since() {
        let mut s = live_on_the_last_song();
        ended(&mut s);
        s.queue.add_last(demo::album_songs(1), false);
        let _ = s.update(Message::TogglePlay);
        assert_eq!(title(&s), demo::album_songs(1)[0].title);
    }

    #[test]
    fn songs_added_after_the_queue_ended_start_at_once() {
        let mut s = live_on_the_last_song();
        ended(&mut s);
        let add = super::super::menu::MenuMsg::Songs(MenuAction::AddToQueue, Ok(demo::album_songs(1)));
        let _ = s.update(Message::Menu(add));
        assert_eq!(title(&s), demo::album_songs(1)[0].title);
    }

    #[test]
    fn play_after_reloading_mpv_resumes_the_song() {
        let mut s = live();
        let _ = s.update(Message::Audio(super::super::audio::AudioMsg::ReloadMpv));
        let _ = s.update(Message::Deck(0, PlayerMsg::Ready(listen_player::Player::inert())));
        // A fresh mpv reports "not paused" while it is empty.
        let _ = s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Paused(false))));
        assert!(!s.playback.playing, "nothing plays after the reload");
        assert_eq!(press_play(&mut s), Some(Duration::from_secs(50)));
    }

    #[test]
    fn play_after_every_song_failed_tries_again() {
        let mut s = live();
        s.queue.repeat = listen_core::queue::Repeat::All;
        for _ in 0..s.queue.len() {
            fail_ladder(&mut s);
        }
        assert!(!s.playback.playing);
        assert_eq!(press_play(&mut s), Some(Duration::ZERO));
    }

    fn station() -> listen_source::InternetRadio {
        listen_source::InternetRadio {
            id: "r".into(),
            name: "Radio".into(),
            stream_url: "http://radio.example/live".into(),
            home_page_url: None,
            image_id: None,
        }
    }

    fn play_station(s: &mut Listen) {
        s.radio.stations = vec![station()];
        let _ = s.update(Message::Radio(super::super::radio::RadioMsg::Play("r".into())));
        assert!(s.radio.active.is_some() && s.playback.playing);
    }

    #[test]
    fn play_after_a_station_goes_back_to_the_queue() {
        for failed in [false, true] {
            let mut s = live();
            play_station(&mut s);
            let _ =
                s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Position(Duration::from_secs(600)))));
            if failed {
                fail(&mut s);
            } else {
                let _ = s.update(Message::Stop);
            }
            assert!(s.radio.active.is_none() && !s.playback.playing);
            assert_eq!(s.playback.position, Duration::ZERO, "the station's time is not the song's");
            assert_eq!(press_play(&mut s), Some(Duration::ZERO));
        }
    }

    #[test]
    fn play_starts_a_station_again_whose_stream_ended() {
        let mut s = live();
        play_station(&mut s);
        ended(&mut s);
        assert!(!s.playback.playing);
        assert!(press_play(&mut s).is_some(), "the stream is opened again");
        assert!(s.radio.active.is_some() && s.playback.playing);
        assert_eq!(press_play(&mut s), None);
        assert!(!s.playback.playing, "then Pause pauses it");
    }

    #[test]
    fn a_seek_or_stop_before_the_first_play_moves_where_it_starts() {
        let mut s = live();
        s.playback.playing = false;
        s.restore_for_test(Duration::from_secs(25));
        let _ = s.update(Message::Seek(8.0));
        assert_eq!(s.playback.position, Duration::from_secs(8));
        assert_eq!(press_play(&mut s), Some(Duration::from_secs(8)));
        resolved(&mut s);

        s.restore_for_test(Duration::from_secs(25));
        let _ = s.update(Message::Stop);
        assert_eq!(press_play(&mut s), Some(Duration::ZERO));
    }

    #[test]
    fn nothing_claims_to_play_after_mpv_died() {
        let mut s = live();
        let _ = s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Crashed)));
        assert!(!s.playback.playing);
        for _ in 0..2 {
            let _ = s.update(Message::TogglePlay);
            resolved(&mut s);
            assert!(!s.playback.playing, "there is no player");
        }
        let _ = s.update(Message::Next);
        resolved(&mut s);
        assert!(!s.playback.playing);
        // "Reload mpv" brings a player back.
        let _ = s.update(Message::Deck(0, PlayerMsg::Ready(listen_player::Player::inert())));
        assert_eq!(press_play(&mut s), Some(Duration::ZERO));
        resolved(&mut s);
        assert!(s.playback.playing);
    }

    // ---- pressed while the stream is still being looked up --------------------------------

    #[test]
    fn pausing_or_stopping_while_a_song_loads_holds() {
        for message in [Message::TogglePlay, Message::Stop] {
            let mut s = live();
            let _ = s.update(Message::Next);
            let token = s.play_token;
            assert!(s.playback.playing, "the song counts as playing while it loads");
            let _ = s.update(message);
            assert!(!s.playback.playing);
            let current = Ok(listen_player::Track::url("/music/song.flac"));
            let _ = s.update(Message::StreamsResolved { token, current, next: None });
            assert!(!s.playback.playing, "its stream arriving does not start it");
            assert_eq!(press_play(&mut s), Some(Duration::ZERO));
        }
    }

    #[test]
    fn next_on_the_last_song_while_it_loads_ends_the_queue() {
        let mut s = live_on_the_last_song();
        let _ = s.start_current();
        let token = s.play_token;
        let _ = s.update(Message::Next);
        let current = Ok(listen_player::Track::url("/music/song.flac"));
        let _ = s.update(Message::StreamsResolved { token, current, next: None });
        assert!(s.queue.current().is_none() && !s.playback.playing);
    }

    #[test]
    fn a_seek_while_a_song_loads_starts_it_there() {
        let mut s = live();
        let _ = s.update(Message::Next);
        let _ = s.update(Message::Seek(40.0));
        assert_eq!(s.resume_at, Some((s.play_token, Duration::from_secs(40))));
    }

    // ---- a queue that ran past its end ----------------------------------------------------

    // ---- the server is gone -----------------------------------------------------------------
}
