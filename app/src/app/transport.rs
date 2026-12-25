//! Player-bar transport extras: seek-on-release, Alt+click album jumps and
//! the shuffle-all button; and `keep_going`, the safety net that
//! starts the next queued song when mpv went idle with songs still queued,
//! and the current one when the server it waits for is back
//! (extend it rather than adding another "music stopped" special case).

use super::menu::{MenuAction, MenuMsg};
use super::{Listen, Message, PING_TIMEOUT};
use iced::Task;
use listen_core::model::{ServerId, Song, SourceKind};
use listen_source::{MusicSource, SourceError};
use std::sync::Arc;
use std::time::Duration;

/// Songs fetched for the shuffle-all button.
const SHUFFLE_ALL_COUNT: usize = 100;

/// A song that waits for its server (see [`Listen::song_given_up`]).
#[derive(Debug)]
pub(super) struct ServerWait {
    /// The queue item.
    uid: u64,
    /// The server is being asked.
    asking: bool,
}

/// How long the song before may play on while the next one's stream is looked up (YouTube Music takes
/// seconds): not heard for the usual instant lookup, but it must not go on under the new title.
const OLD_SONG_GRACE: Duration = Duration::from_millis(300);

/// Waits for `lookup`, the next song's stream, and stops `old` when that takes long and the song is still
/// `wanted`.
pub(super) async fn end_old_song_if_slow<T>(
    lookup: impl Future<Output = T>,
    old: Option<listen_player::Player>,
    wanted: impl Fn() -> bool,
) -> T {
    tokio::pin!(lookup);
    if let Ok(found) = tokio::time::timeout(OLD_SONG_GRACE, &mut lookup).await {
        return found;
    }
    if let Some(player) = old.filter(|_| wanted()) {
        let _ = player.stop().await;
    }
    lookup.await
}

/// What a server says when it is asked for a sign of life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Works,
    /// It refuses the stored sign-in.
    SignIn,
    /// It is not there, or something else answers at its address.
    Gone,
}

async fn ask(source: Arc<dyn MusicSource>) -> Answer {
    match tokio::time::timeout(PING_TIMEOUT, source.ping()).await {
        Ok(result) => answer(source.kind(), &result),
        Err(_) => {
            tracing::info!("the server does not answer in time");
            Answer::Gone
        }
    }
}

fn answer(kind: SourceKind, ping: &Result<(), SourceError>) -> Answer {
    let Err(e) = ping else { return Answer::Works };
    let answer = match (kind, e) {
        // Everything else says that YouTube Music is there: waiting would not help, asking again would hurt.
        (SourceKind::YouTubeMusic, e) if !matches!(e, SourceError::Network(_)) => Answer::Works,
        (_, SourceError::Auth(_)) => Answer::SignIn,
        _ => Answer::Gone,
    };
    tracing::info!("the server was asked: {answer:?} ({e})");
    answer
}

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
                if self.queue.current().is_some() && self.playback.position > Duration::from_secs(10) {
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
    ///
    /// A song that waits for its server is started when the server answers again.
    pub(super) fn keep_going(&mut self) -> Option<Task<Message>> {
        if let Some(wait) = &mut self.waiting {
            let current = self.queue.current().filter(|i| i.uid == wait.uid)?;
            let source = self.sources.get(&current.song.server_id).filter(|_| !wait.asking)?.clone();
            wait.asking = true;
            return Some(self.ask_server(source, None));
        }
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

    /// `song`, the current one, failed on every retry. If its server works, the song is what is broken: it
    /// is skipped. If the server is gone or refuses, the next songs would fail like it and the whole queue would run
    /// through in moments: the song stays, paused where it was, until the server is back or Play is pressed.
    pub(super) fn song_given_up(&mut self, song: Song, reason: String) -> Task<Message> {
        // A downloaded copy needs no server.
        if super::offline::local_track(&song).is_some() {
            return self.skip_failed(reason);
        }
        let Some(source) = self.sources.get(&song.server_id).cloned() else {
            // Its server is still being connected, or nothing is connected: no other song would play either.
            let known = self.config.servers.iter().any(|s| s.id == song.server_id);
            if known && (self.sources.is_empty() || self.still_connecting(&song.server_id)) {
                return self.wait_for_server(&song);
            }
            return self.skip_failed(reason);
        };
        // YouTube Music says itself whether the network failed; a broken song costs no extra request.
        if source.kind() == SourceKind::YouTubeMusic && !reason.starts_with("network error") {
            return self.skip_failed(reason);
        }
        self.load_begins();
        // mpv may already have moved on to the entry behind the failed one.
        let stop = self.player_task(|p| async move { p.stop().await });
        Task::batch([stop, self.ask_server(source, Some(reason))])
    }

    fn ask_server(&self, source: Arc<dyn MusicSource>, failed: Option<String>) -> Task<Message> {
        let token = self.play_token;
        Task::perform(ask(source), move |answer| Message::ServerAnswered { token, answer, failed })
    }

    pub(super) fn server_answered(
        &mut self,
        token: u64,
        answer: Answer,
        failed: Option<String>,
    ) -> Task<Message> {
        if token != self.play_token {
            return Task::none(); // the user already moved on
        }
        let Some(reason) = failed else {
            let Some(wait) = &mut self.waiting else { return Task::none() };
            wait.asking = false;
            return match answer {
                Answer::Gone => Task::none(),
                Answer::SignIn => self.sign_in_needed(),
                Answer::Works => {
                    tracing::info!("the server answers again; playing on");
                    let at = self.restored.unwrap_or(self.playback.position);
                    self.start_current_at(at)
                }
            };
        };
        if self.load_ended() {
            self.wait_at(self.playback.position); // paused meanwhile
            return Task::none();
        }
        match (answer, self.queue.current().map(|i| i.song.clone())) {
            (Answer::Works, _) => self.skip_failed(reason),
            (Answer::SignIn, _) => self.sign_in_needed(),
            (Answer::Gone, Some(song)) => self.wait_for_server(&song),
            (Answer::Gone, None) => Task::none(),
        }
    }

    fn still_connecting(&self, id: &ServerId) -> bool {
        self.connecting_behind.contains(id)
            || (self.connecting && self.config.active_server.as_ref() == Some(id))
    }

    /// A server could not be connected: its song that waited for that is skipped, unless nothing else is
    /// connected either.
    pub(super) fn connecting_failed(&mut self, id: &ServerId, reason: &str) -> Task<Message> {
        let uid = self.queue.current().filter(|i| i.song.server_id == *id).map(|i| i.uid);
        let waited = uid.is_some() && self.waiting.as_ref().map(|w| w.uid) == uid;
        if waited && !self.sources.is_empty() && !self.sources.contains_key(id) {
            return self.skip_failed(reason.to_string());
        }
        Task::none()
    }

    /// The server of the current song refuses the sign-in, so no other of its songs would play: the song
    /// stays, paused, and Play tries again. The server is not asked again before that.
    fn sign_in_needed(&mut self) -> Task<Message> {
        self.retried = None;
        self.stop_first = false;
        let stop = self.stop_player();
        let id = self.queue.current().map(|i| &i.song.server_id);
        let server = self.config.servers.iter().find(|s| Some(&s.id) == id);
        let name = server.map(|s| s.name.clone()).unwrap_or_default();
        self.toast_warning(crate::i18n::trf("Please sign in to {} again.", &[&name]));
        stop
    }

    fn wait_for_server(&mut self, song: &Song) -> Task<Message> {
        self.retried = None;
        self.stop_first = false;
        let stop = self.stop_player();
        self.waiting = self.queue.current().map(|i| ServerWait { uid: i.uid, asking: false });
        let server = self.config.servers.iter().find(|s| s.id == song.server_id);
        let name = server.map(|s| s.name.clone()).unwrap_or_default();
        tracing::warn!("{name} does not answer; “{}” waits for it", song.title);
        // While the app still connects to it there is nothing to report yet.
        if !self.still_connecting(&song.server_id) {
            self.toast_error(crate::i18n::trf("Could not reach {}", &[&name]));
        }
        stop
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

    /// Puts a player in place that writes down what it is told.
    fn record(s: &mut Listen) -> impl Fn() -> Vec<String> + use<> {
        let (player, recorded) = listen_player::Player::recording();
        let _ = s.update(Message::Deck(0, PlayerMsg::Ready(player)));
        // Only what starts or ends the sound.
        move || {
            let commands = recorded.lock().unwrap();
            let names = commands.iter().filter_map(|c| c[0].as_str().or_else(|| c["name"].as_str()));
            let sound = names.filter(|n| matches!(*n, "loadfile" | "stop")).map(String::from);
            sound.collect::<Vec<_>>()
        }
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
    fn a_finished_queue_does_not_start_by_itself_when_it_is_put_on_repeat() {
        let mut s = live_on_the_last_song();
        s.config.settings.auto_dj.enabled = false;
        s.config.settings.ai_dj.enabled = false;
        ended(&mut s);
        s.queue.repeat = listen_core::queue::Repeat::All;
        assert!(!s.watches_playback());
        // A queue that stopped in the middle goes on.
        let mut s = live();
        s.config.settings.auto_dj.enabled = false;
        s.config.settings.ai_dj.enabled = false;
        ended(&mut s);
        assert!(s.watches_playback());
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

    #[test]
    fn play_after_stop_unpauses_mpv() {
        let mut s = live();
        assert!(s.config.settings.playback.fade_on_pause);
        let _ = s.update(Message::Stop);
        let play = s.fade_pause(false);
        assert!(iced_runtime::task::into_stream(play).is_some(), "mpv is told");
    }

    #[test]
    fn play_after_stop_during_a_dj_break_plays_the_song_shown() {
        let mut s = live();
        s.dj.brk = super::super::dj::Break::Airing { clip: "clip.wav".into() };
        let _ = s.update(Message::Stop);
        assert!(!s.dj_airing());
        assert_eq!(press_play(&mut s), Some(Duration::ZERO), "the clip is gone: the song is loaded");
    }

    /// Paused with the fade; it is over.
    fn faded_out(s: &mut Listen) {
        let _ = s.update(Message::TogglePlay);
        for _ in 0..200 {
            let _ = s.fade_tick();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!s.playback.playing && s.effective_volume() == 0.0);
    }

    #[test]
    fn a_song_paused_with_a_fade_is_heard_after_the_fade_was_switched_off() {
        let mut s = live();
        faded_out(&mut s);
        s.config.settings.playback.fade_on_pause = false;
        let _ = s.update(Message::TogglePlay);
        assert!(s.playback.playing && s.effective_volume() > 0.0);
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

    fn stream_event(s: &mut Listen, event: PlayerEvent) {
        let _ = s.update(Message::Deck(0, PlayerMsg::Event(event)));
    }

    /// The pause before the next try is over.
    fn reopened(s: &mut Listen) -> bool {
        let token = s.play_token;
        let _ = s.update(Message::Radio(super::super::radio::RadioMsg::Reopen(token)));
        s.play_token != token
    }

    #[test]
    fn a_station_that_never_plays_stays_stopped_with_a_message() {
        let mut s = live();
        play_station(&mut s);
        stream_event(&mut s, PlayerEvent::Ended);
        assert!(s.radio.active.is_some() && !s.playback.playing);
        assert_eq!(s.overlay.toasts.len(), 1);
        assert!(s.overlay.toasts[0].message.contains("Could not reach Radio"));
        assert!(press_play(&mut s).is_some(), "Play opens it again");
        assert!(s.radio.active.is_some() && s.playback.playing);
    }

    #[test]
    fn a_station_that_is_cut_off_is_opened_again_a_few_times() {
        let mut s = live();
        play_station(&mut s);
        station_at(&mut s, Duration::from_secs(600));
        s.radio.play_since(Duration::from_secs(600));
        stream_event(&mut s, PlayerEvent::Ended);
        for _ in 0..3 {
            assert!(s.playback.playing && s.overlay.toasts.is_empty(), "still trying");
            assert!(reopened(&mut s));
            stream_event(&mut s, PlayerEvent::Error("loading failed".into()));
        }
        assert!(!s.playback.playing && s.radio.active.is_some());
        assert_eq!(s.overlay.toasts.len(), 1);
    }

    #[test]
    fn pause_or_stop_ends_opening_a_station_again() {
        for message in [Message::TogglePlay, Message::Stop] {
            let mut s = live();
            play_station(&mut s);
            station_at(&mut s, Duration::from_secs(600));
            s.radio.play_since(Duration::from_secs(600));
            stream_event(&mut s, PlayerEvent::Ended);
            let token = s.play_token;
            let _ = s.update(message);
            let _ = s.update(Message::Radio(super::super::radio::RadioMsg::Reopen(token)));
            assert!(!s.playback.playing && s.overlay.toasts.is_empty());
        }
    }

    /// The station has played for this long.
    fn station_at(s: &mut Listen, at: Duration) {
        let _ = s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Position(at))));
    }

    #[test]
    fn a_station_plays_longer_than_the_song_resting_under_it() {
        let mut s = live();
        play_station(&mut s);
        let song = s.queue.current().unwrap().song.duration;
        station_at(&mut s, song + Duration::from_secs(5));
        assert_eq!(s.effective_volume(), f32::from(s.playback.volume));
        s.fader.last_sent = Some(s.effective_volume());
        s.config.settings.playback.levelling = listen_core::settings::Levelling::Off;
        assert!(!s.fade_active(), "nothing fades");
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn the_desktop_shows_the_station_that_plays_and_a_break_as_playing() {
        use crate::media_types::Status;
        let mut s = live();
        s.playback.duration = Some(Duration::from_secs(200));
        play_station(&mut s);
        assert_eq!(s.mpris_state(None).status, Status::Paused, "not before it is heard");
        station_at(&mut s, Duration::from_secs(1));
        let _ = s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::StreamTitle(Some("A - B".into())))));
        let state = s.mpris_state(None);
        assert_eq!(state.status, Status::Playing);
        assert_eq!(state.track.map(|t| t.title).as_deref(), Some("A - B"));

        let mut s = live();
        s.dj.brk = super::super::dj::Break::Airing { clip: "clip.wav".into() };
        assert_eq!(s.mpris_state(None).status, Status::Playing);
    }

    #[test]
    fn a_station_started_while_a_song_is_paused_is_heard() {
        let mut s = live();
        faded_out(&mut s);
        play_station(&mut s);
        station_at(&mut s, Duration::from_secs(20));
        assert_eq!(s.effective_volume(), f32::from(s.playback.volume));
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
    fn the_song_before_does_not_speak_for_the_one_that_loads() {
        let mut s = live();
        let _ = s.update(Message::Next);
        let song = title(&s);
        let old = [
            PlayerEvent::Position(Duration::from_secs(51)),
            PlayerEvent::Paused(true),
            PlayerEvent::Advanced,
            PlayerEvent::Ended,
        ];
        for event in old {
            let _ = s.update(Message::Deck(0, PlayerMsg::Event(event)));
        }
        assert_eq!((title(&s), s.playback.position), (song.clone(), Duration::ZERO));
        assert!(s.playback.playing && !s.playback.idle);
        // mpv has the new address but still plays the old song, then the new one fails.
        resolved(&mut s);
        let _ = s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Position(Duration::from_secs(52)))));
        fail(&mut s);
        assert_eq!((title(&s), s.playback.position), (song, Duration::ZERO));
        assert_eq!(s.resume_at, None, "it starts at its beginning");
        // Once it is open the time is its own.
        resolved(&mut s);
        for event in [PlayerEvent::Restarted, PlayerEvent::Position(Duration::from_secs(9))] {
            let _ = s.update(Message::Deck(0, PlayerMsg::Event(event)));
        }
        assert_eq!(s.playback.position, Duration::from_secs(9));
    }

    #[tokio::test]
    async fn the_song_before_stops_when_the_next_one_takes_long() {
        for (secs, wanted, stops) in [(0.0, true, 0), (0.5, true, 1), (0.5, false, 0)] {
            let (player, told) = listen_player::Player::recording();
            let lookup = tokio::time::sleep(Duration::from_secs_f32(secs));
            end_old_song_if_slow(lookup, Some(player), || wanted).await;
            assert_eq!(told.lock().unwrap().len(), stops, "{secs} s, wanted: {wanted}");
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

    #[test]
    fn play_and_previous_in_a_finished_queue_start_the_last_song() {
        for message in [Message::TogglePlay, Message::Previous, Message::PreviousAlbum] {
            let mut s = live_on_the_last_song();
            let last = title(&s);
            let _ = s.update(Message::Next);
            assert!(s.queue.current().is_none());
            let token = s.play_token;
            let _ = s.update(message);
            assert_eq!(title(&s), last);
            assert_ne!(s.play_token, token, "it is started");
            assert!(s.overlay.toasts.is_empty(), "the queue is not empty");
        }
    }

    // ---- the server is gone -----------------------------------------------------------------

    /// [`live`] with songs of a connected server where nothing listens.
    fn live_on_a_dead_server() -> Listen {
        let mut s = live();
        let id = listen_core::model::ServerId("nd".into());
        let source =
            listen_subsonic::Subsonic::new(id.clone(), "http://127.0.0.1:1", "me", "pw").expect("client");
        s.sources.insert(id.clone(), std::sync::Arc::new(source));
        let songs = demo::album_songs(0).into_iter().map(|mut song| {
            song.server_id = id.clone();
            song
        });
        s.queue.set(songs.collect(), 1);
        s
    }

    /// Runs `task` and feeds what it answers back into the app.
    fn settle(s: &mut Listen, task: Task<Message>) {
        use iced::futures::StreamExt;
        let Some(mut stream) = iced_runtime::task::into_stream(task) else { return };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        let out = rt.block_on(async move {
            let mut out = Vec::new();
            while let Some(action) = stream.next().await {
                if let iced_runtime::Action::Output(m) = action {
                    out.push(m);
                }
            }
            out
        });
        for m in out {
            let _ = s.update(m);
        }
    }

    #[test]
    fn a_server_that_went_away_does_not_use_up_the_queue() {
        let mut s = live_on_a_dead_server();
        let song = title(&s);
        let told = record(&mut s);
        for _ in 0..3 {
            fail(&mut s);
        }
        let task = s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Error("loading failed".into()))));
        settle(&mut s, task);
        assert_eq!(told().last().map(String::as_str), Some("stop"), "mpv must not go on with the next entry");
        assert_eq!(title(&s), song, "the song stays");
        assert!(!s.playback.playing);
        assert_eq!(s.overlay.toasts.len(), 1);
        assert_eq!(press_play(&mut s), Some(Duration::from_secs(50)), "Play goes on where it stopped");
    }

    /// [`live_on_a_dead_server`] after the current song was given up on.
    fn waiting_for_the_server() -> Listen {
        let mut s = live_on_a_dead_server();
        fail_ladder(&mut s);
        assert!(s.playback.playing, "still trying while the server is asked");
        answered(&mut s, false, Some("mpv: loading failed"));
        assert!(!s.playback.playing);
        s
    }

    fn answered(s: &mut Listen, answers: bool, failed: Option<&str>) {
        let failed = failed.map(String::from);
        let answer = if answers { Answer::Works } else { Answer::Gone };
        let _ = s.update(Message::ServerAnswered { token: s.play_token, answer, failed });
    }

    #[test]
    fn a_refused_sign_in_keeps_the_queue_and_asks_once() {
        let mut s = live_on_a_dead_server();
        let song = title(&s);
        let told = record(&mut s);
        fail_ladder(&mut s);
        let refused = |s: &mut Listen, failed: Option<&str>| {
            let failed = failed.map(String::from);
            s.update(Message::ServerAnswered { token: s.play_token, answer: Answer::SignIn, failed })
        };
        let task = refused(&mut s, Some("mpv: loading failed"));
        settle(&mut s, task);
        assert_eq!(told(), ["stop"]);
        assert_eq!(title(&s), song, "the song stays");
        assert!(!s.playback.playing && s.waiting.is_none(), "paused, and the server is left alone");
        assert_eq!(s.overlay.toasts.len(), 1);
        assert!(s.overlay.toasts[0].message.starts_with("Please sign in to"));
        assert_eq!(press_play(&mut s), Some(Duration::from_secs(50)), "Play tries again");

        // The server is back, but the password no longer fits.
        let mut s = waiting_for_the_server();
        s.overlay.toasts.clear();
        let _ = refused(&mut s, None);
        assert!(!s.playback.playing && s.waiting.is_none());
        assert_eq!(s.overlay.toasts.len(), 1);
        assert_eq!(press_play(&mut s), Some(Duration::from_secs(50)));
    }

    #[test]
    fn a_song_waits_while_its_server_is_still_being_connected() {
        // Another server is there already.
        let start = || {
            let mut s = live_on_a_dead_server();
            let id = s.queue.current().unwrap().song.server_id.clone();
            let source = s.sources.remove(&id).unwrap();
            s.sources.insert(ServerId("other".into()), source.clone());
            s.config.servers.push(listen_core::config::ServerConfig {
                id: id.clone(),
                name: "NAS".into(),
                kind: SourceKind::Subsonic,
                url: "http://127.0.0.1:1".into(),
                username: "me".into(),
            });
            s.connecting_behind.insert(id.clone());
            fail_ladder(&mut s);
            assert_eq!(s.queue.current_position(), Some(1));
            assert!(s.waiting.is_some() && s.overlay.toasts.is_empty(), "nothing to report yet");
            (s, id, source)
        };
        let (mut s, id, source) = start();
        let _ = s.update(Message::Connected(id, Ok(crate::app::SourceHandle(source))));
        assert!(s.keep_going().is_some(), "the server is asked and the song starts");
        assert_eq!(s.queue.current_position(), Some(1));
        // It could not be connected: its songs are skipped, the other server's go on.
        let (mut s, id, _) = start();
        let _ = s.update(Message::Connected(id, Err("refused".into())));
        assert_eq!(s.queue.current_position(), Some(2));
        assert!(s.waiting.is_none() && s.playback.playing);
        fail_ladder(&mut s);
        assert_eq!(s.queue.current_position(), Some(3), "not waited for any more");
    }

    #[test]
    fn a_song_is_only_skipped_when_its_server_works() {
        use SourceKind::{Jellyfin, Local, Subsonic, YouTubeMusic};
        let network = || Err(SourceError::Network("connection refused".into()));
        let server = |code| Err(SourceError::Server { code, message: "no".into() });
        for (kind, ping) in [
            (Subsonic, network()),
            (YouTubeMusic, network()),
            (Jellyfin, server(502)),
            (Local, Err(SourceError::Other("/music is gone.".into()))),
            // Something else answers at the address: a proxy without its server, a login page.
            (Subsonic, server(404)),
            (Jellyfin, Err(SourceError::NotFound)),
            (Subsonic, Err(SourceError::Parse("html".into()))),
            (Subsonic, Err(SourceError::RateLimited)),
        ] {
            assert_eq!(answer(kind, &ping), Answer::Gone, "{kind:?} {ping:?}");
        }
        for kind in [Subsonic, Jellyfin] {
            assert_eq!(answer(kind, &Err(SourceError::Auth("wrong password".into()))), Answer::SignIn);
        }
        for (kind, ping) in [
            (Subsonic, Ok(())),
            (YouTubeMusic, Err(SourceError::Auth("cookies expired".into()))),
            (YouTubeMusic, Err(SourceError::RateLimited)),
            (YouTubeMusic, server(503)),
        ] {
            assert_eq!(answer(kind, &ping), Answer::Works, "{kind:?} {ping:?}");
        }
    }

    #[test]
    fn waiting_for_the_server_is_no_playing_for_the_system() {
        let mut s = live();
        s.config.settings.window.prevent_system_sleep = true;
        s.sync_inhibit();
        assert_eq!(s.inhibitor.level(), crate::inhibit::Level::System);
        let mut s = waiting_for_the_server();
        s.config.settings.window.prevent_system_sleep = true;
        s.sync_inhibit();
        assert_eq!(s.inhibitor.level(), crate::inhibit::Level::None, "the computer may sleep");
        #[cfg(any(target_os = "linux", windows))]
        assert_eq!(s.mpris_state(None).status, crate::media_types::Status::Paused);
    }

    #[test]
    fn the_song_goes_on_by_itself_once_the_server_answers() {
        let mut s = waiting_for_the_server();
        let song = title(&s);
        let token = s.play_token;
        assert!(s.keep_going().is_some(), "the server is asked again");
        assert!(s.keep_going().is_none(), "one question at a time");
        answered(&mut s, false, None);
        assert_eq!(s.play_token, token, "still gone: nothing is tried");
        assert_eq!(s.overlay.toasts.len(), 1, "and nothing is said again");
        assert!(s.keep_going().is_some());
        answered(&mut s, true, None);
        assert_eq!(title(&s), song);
        assert_eq!(s.resume_at, Some((s.play_token, Duration::from_secs(50))));
        resolved(&mut s);
        assert!(s.playback.playing && s.waiting.is_none());
    }

    #[test]
    fn pause_stop_or_another_start_ends_the_waiting() {
        type Action = fn(&mut Listen);
        let taken = |s: &mut Listen| {
            use super::super::handoff::{HandoffMsg, Listing, Remote};
            let me = listen_analysis::store::machine_id();
            let phone =
                Remote { device: "phone".into(), took_from: Some(me), took_seq: 5, ..Default::default() };
            let listing = Listing { seq: 1, now_ms: 0, devices: vec![phone] };
            let _ = s.update(Message::Handoff(HandoffMsg::Polled(Ok(listing))));
        };
        let actions: [Action; 5] = [
            taken, // the music goes on on another device
            |s| drop(s.update(Message::Stop)),
            |s| drop(s.update(Message::Hotkeys(super::super::hotkeys::HotkeysMsg::Pause))),
            |s| drop(s.update(Message::Next)),
            |s| drop(s.update(Message::TogglePlay)),
        ];
        for action in actions {
            let mut s = waiting_for_the_server();
            action(&mut s);
            assert!(s.waiting.is_none());
        }
    }

    #[test]
    fn a_broken_song_on_a_server_that_answers_is_skipped() {
        let mut s = live_on_a_dead_server();
        let next = s.queue.peek_next().map(|i| i.song.title.clone()).expect("more songs");
        fail_ladder(&mut s);
        answered(&mut s, true, Some("mpv: loading failed"));
        assert_eq!(title(&s), next);
        assert!(s.playback.playing);
        assert!(s.overlay.toasts[0].message.contains("skipped it"));
    }

    #[test]
    fn pausing_while_the_server_is_asked_holds() {
        let mut s = live_on_a_dead_server();
        let song = title(&s);
        fail_ladder(&mut s);
        let _ = s.update(Message::TogglePlay);
        answered(&mut s, true, Some("mpv: loading failed"));
        assert_eq!(title(&s), song);
        assert!(!s.playback.playing && s.waiting.is_none());
    }

    #[test]
    fn nothing_is_used_up_before_the_server_is_connected() {
        let mut s = live_on_a_dead_server();
        s.sources.clear();
        s.config.servers = vec![listen_core::config::ServerConfig {
            id: listen_core::model::ServerId("nd".into()),
            name: "Home".into(),
            kind: SourceKind::Subsonic,
            url: "http://127.0.0.1:1".into(),
            username: "me".into(),
        }];
        let song = title(&s);
        let told = record(&mut s);
        for _ in 0..3 {
            fail(&mut s);
        }
        let task = s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Error("loading failed".into()))));
        settle(&mut s, task);
        assert_eq!(told(), ["stop"]);
        assert_eq!(title(&s), song);
        assert!(!s.playback.playing && s.waiting.is_some());
        assert!(s.keep_going().is_none(), "nobody to ask yet");
        assert!(s.overlay.toasts[0].message.contains("Home"));
    }
}
