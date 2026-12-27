//! Player-bar transport extras: seek-on-release, Alt+click album jumps and
//! the shuffle-all button; and `keep_going`, the safety net that
//! starts the next queued song when mpv went idle with songs still queued,
//! and the current one when the server it waits for is back;
//! and what happens to a song whose server is gone
//! (extend it rather than adding another "music stopped" special case).

use super::asks::Ask;
use super::menu::{MenuAction, MenuMsg};
use super::{Listen, Message, PING_TIMEOUT};
use iced::Task;
use listen_core::model::{ServerId, Song, SourceKind};
use listen_core::queue::{Queue, Repeat};
use listen_source::{MusicSource, SourceError};
use std::sync::Arc;
use std::time::Duration;

/// Songs fetched for the shuffle-all button.
const SHUFFLE_ALL_COUNT: usize = 100;

/// A song that waits for its server (see [`Listen::song_given_up`]).
pub(super) struct ServerWait {
    /// The queue item.
    uid: u64,
    /// The server is being asked.
    asking: bool,
    /// It refuses the sign-in, so it is not asked again: only another server can help.
    refused: bool,
    /// The server's stored password once it was looked up (`Some(None)`: there is none).
    secret: Option<Option<String>>,
    since: Since,
}

/// A song waits this long for its server, and an empty queue for the songs of a DJ; after that nothing starts by
/// itself any more.
const SERVER_WAIT: Duration = Duration::from_secs(2 * 60 * 60);

/// When a wait began, by [`awake_and_asleep`].
pub(super) struct Since(Duration);

impl Since {
    pub(super) fn now() -> Self {
        Self(awake_and_asleep())
    }

    /// Longer ago than [`SERVER_WAIT`].
    fn too_long(&self) -> bool {
        awake_and_asleep().saturating_sub(self.0) >= SERVER_WAIT
    }

    #[cfg(test)]
    pub(super) fn ago(hours: f32) -> Self {
        Self(awake_and_asleep() - Duration::from_secs_f32(hours * 3600.0))
    }
}

/// A clock that runs on while the computer sleeps and that nobody can set. It starts at a day, not at 0.
fn awake_and_asleep() -> Duration {
    // `Instant` stands still during sleep on Linux.
    #[cfg(target_os = "linux")]
    let time = {
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `time` is a valid timespec to write to. Every Linux has this clock.
        unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) };
        Duration::from_secs(time.tv_sec.unsigned_abs())
    };
    // On Windows it doesn't.
    #[cfg(not(target_os = "linux"))]
    let time = {
        static START: std::sync::LazyLock<std::time::Instant> =
            std::sync::LazyLock::new(std::time::Instant::now);
        START.elapsed()
    };
    Duration::from_secs(24 * 60 * 60) + time
}

impl ServerWait {
    fn new(uid: u64, refused: bool) -> Self {
        Self { uid, asking: false, refused, secret: None, since: Since::now() }
    }
}

/// The song that plays next in `queue` when only songs that `plays` picks can play: in play order after the
/// current one, with repeat all also from the start again. Repeat one keeps the current song. A DJ bridge
/// belongs to its neighbours and is passed over.
fn next_that(queue: &Queue, plays: impl Fn(&Song) -> bool) -> Option<u64> {
    let at = queue.current_position().filter(|_| queue.repeat != Repeat::One)?;
    let again = if queue.repeat == Repeat::All { at } else { 0 };
    let mut order = queue.iter().skip(at + 1).chain(queue.iter().take(again));
    order.find(|i| i.bridge.is_none() && plays(&i.song)).map(|i| i.uid)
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

/// How much of a song may be missing at its end: lengths are rounded, and conversion changes them a little.
pub(super) const END_TOLERANCE: Duration = Duration::from_secs(5);

/// What a server says when it is asked for a sign of life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Works,
    /// It refuses the stored sign-in.
    SignIn,
    /// It is not there, or something else answers at its address.
    Gone,
}

/// How long a server that did not answer the last time may take now, while the music waits.
const AWAY_PING_TIMEOUT: Duration = Duration::from_secs(5);

/// A song that fails after this long without a sound ran into mpv's time limit for the network (10 s).
const SLOW_FAILURE: Duration = Duration::from_secs(8);

async fn ask(source: Arc<dyn MusicSource>, patience: Duration) -> Answer {
    match tokio::time::timeout(patience, source.ping()).await {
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

    /// Keeps the music going when mpv (or the device cast to) went idle while songs are still queued:
    /// after a between-songs DJ clip that had nothing loaded behind it, or a next song whose
    /// stream could not be prepared in time (mpv's next slot stayed empty). Nothing else
    /// would start them — the AI DJ plans only when the queue is empty and the Auto-DJ
    /// fills only on a track change — so playback would stand still until someone
    /// presses play. This holds with every play mode: a finished queue stays finished
    /// because nothing is left to peek at, not because of the mode.
    ///
    /// A song that waits for its server is started when the server answers again.
    pub(super) fn keep_going(&mut self) -> Option<Task<Message>> {
        if self.waited_enough() {
            return None;
        }
        if let Some(wait) = &mut self.waiting {
            if wait.refused {
                return None;
            }
            let id = self.queue.current().filter(|i| i.uid == wait.uid)?.song.server_id.clone();
            let Some(source) = self.sources.get(&id).cloned() else { return self.connect_again(id) };
            if std::mem::replace(&mut wait.asking, true) {
                return None;
            }
            return Some(self.ask_server(source, None));
        }
        if !self.playback.idle || self.playback.playing || self.dj_airing() || self.jukebox_active() {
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

    /// The current song's stream is over clearly before the song is: the connection broke. When it ends a
    /// second time at the same place, that is where the song ends, whatever its tags say, unless next to
    /// nothing of it came.
    pub(super) fn broke_off(&self) -> bool {
        let Some(item) = self.queue.current().filter(|i| i.bridge.is_none()) else { return false };
        let Some((at, real)) = self.playback.finished else { return false };
        let length = real.map_or(item.song.duration, |l| l.min(item.song.duration));
        if at + END_TOLERANCE >= length || self.dlna_casting() || self.dj_airing() {
            return false;
        }
        let again = self
            .retried
            .is_some_and(|(uid, _, from)| uid == item.uid && at.abs_diff(from) <= Duration::from_secs(2));
        !again || at < Duration::from_secs(10)
    }

    /// The current song's stream ended early: goes on where it was.
    pub(super) fn go_on_after_break(&mut self) -> Task<Message> {
        // Not the last report: that may be the next song's.
        self.playback.position = self.playback.finished.take().unwrap_or_default().0;
        // An earlier lap can have failed further on.
        if let Some((_, _, from)) = &mut self.retried {
            *from = self.playback.position;
        }
        let uid = self.queue.current().map(|i| i.uid);
        let task = self.playback_failed("the stream ended early".into());
        self.broken_off = (self.queue.current().map(|i| i.uid) == uid).then_some(self.play_token);
        task
    }

    /// The song that ended early was started again, and there is nothing left of it to play: it is over
    /// (a file shorter than its tags say, left behind by a seek).
    pub(super) fn over_after_break(&self, error: &str) -> bool {
        self.broken_off == Some(self.play_token)
            && self.fader.pos_at.is_none()
            && error == listen_player::NOTHING_TO_PLAY
    }

    /// The current song is over, and mpv does not move on by itself: starts the next one.
    pub(super) fn start_following(&mut self) -> Task<Message> {
        let finished = self.queue.current().map(|i| i.song.title.clone());
        self.queue.advance();
        let sleep = self.sleep_due();
        let start = self.start_current();
        // The next song waits, paused.
        let pause = if sleep { self.sleep_fire(finished) } else { Task::none() };
        Task::batch([start, pause])
    }

    /// `song`, the current one, failed on every retry. If its server works, the song is what is broken: it
    /// is skipped. If the server is gone or refuses, its other songs would fail like it and the whole queue would run
    /// through in moments ([`Self::server_away`]).
    pub(super) fn song_given_up(&mut self, song: Song, reason: String) -> Task<Message> {
        // A downloaded copy needs no server.
        if super::offline::local_track(&song).is_some() {
            return self.skip_failed(reason);
        }
        let Some(source) = self.sources.get(&song.server_id).cloned() else {
            // Not connected, or not yet. The songs of a server that was removed never play again.
            if self.config.servers.iter().any(|s| s.id == song.server_id) {
                return self.server_away(&song, false);
            }
            return self.skip_failed(reason);
        };
        // YouTube Music says itself whether the network failed; a broken song costs no extra request.
        if source.kind() == SourceKind::YouTubeMusic && !reason.starts_with("network error") {
            return self.skip_failed(reason);
        }
        self.ask_after_failure(source, reason)
    }

    /// The current song failed because nothing came for so long that each retry would take as long again: its
    /// server is asked first ([`Self::server_answered`]).
    pub(super) fn ask_if_it_hangs(
        &mut self,
        song: &Song,
        resume: Duration,
        reason: &str,
    ) -> Option<Task<Message>> {
        let uid = self.queue.current()?.uid;
        let slow = self.load_began.is_some_and(|began| began.elapsed() >= SLOW_FAILURE);
        let first = self.retried.is_none_or(|(of, ..)| of != uid);
        if !slow || !first || self.fader.pos_at.is_some() || super::offline::local_track(song).is_some() {
            return None;
        }
        let source = self.sources.get(&song.server_id).filter(|s| s.kind() != SourceKind::YouTubeMusic)?;
        self.retried = Some((uid, 0, resume));
        Some(self.ask_after_failure(source.clone(), reason.into()))
    }

    fn ask_after_failure(&mut self, source: Arc<dyn MusicSource>, reason: String) -> Task<Message> {
        self.load_begins();
        // mpv may already have moved on to the entry behind the failed one.
        let stop = self.player_task(|p| async move { p.stop().await });
        Task::batch([stop, self.ask_server(source, Some(reason))])
    }

    /// The song has retries left: the server was asked before them.
    fn retries_left(&self) -> bool {
        self.retried.zip(self.queue.current()).is_some_and(|((uid, n, _), i)| uid == i.uid && n < 3)
    }

    fn ask_server(&self, source: Arc<dyn MusicSource>, failed: Option<String>) -> Task<Message> {
        let token = self.play_token;
        let away = self.queue.current().is_some_and(|i| self.known_away(&i.song)) || self.retries_left();
        let patience = if failed.is_some() && away { AWAY_PING_TIMEOUT } else { PING_TIMEOUT };
        Task::perform(ask(source, patience), move |answer| Message::ServerAnswered { token, answer, failed })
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
            self.waited_enough(); // the computer slept while the server was asked
            let Some(wait) = &mut self.waiting else { return Task::none() };
            wait.asking = false;
            let Some(song) = self.queue.current().map(|i| i.song.clone()) else { return Task::none() };
            return match answer {
                Answer::Gone => Task::none(),
                Answer::SignIn => {
                    self.away.remove(&song.server_id); // there again: something new to say
                    self.server_away(&song, true)
                }
                Answer::Works => {
                    tracing::info!("the server answers again; playing on");
                    self.away.remove(&song.server_id);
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
            // There again: the song gets its retries.
            (Answer::Works, Some(song)) if self.away.remove(&song.server_id) => {
                self.stop_first = true;
                self.start_current_at(self.playback.position)
            }
            (Answer::Works, Some(_)) if self.retries_left() => self.playback_failed(reason),
            (Answer::Works, _) => self.skip_failed(reason),
            (_, Some(song)) => self.server_away(&song, answer == Answer::SignIn),
            (_, None) => Task::none(),
        }
    }

    /// `id` is being connected, or connected again.
    pub fn still_connecting(&self, id: &ServerId) -> bool {
        self.connecting_behind.contains(id)
            || (self.connecting
                && self.connecting_to.as_ref().or(self.config.active_server.as_ref()) == Some(id))
    }

    /// Some server is still being connected.
    fn any_connecting(&self) -> bool {
        self.connecting || !self.connecting_behind.is_empty()
    }

    /// `song` needs a server that did not answer when it was last asked.
    pub(super) fn known_away(&self, song: &Song) -> bool {
        self.away.contains(&song.server_id) && super::offline::local_track(song).is_none()
    }

    /// Ends the wait for a server after [`SERVER_WAIT`]: music that starts by itself in the middle of the night
    /// is worse than none. The song stays where it was, for Play.
    fn waited_enough(&mut self) -> bool {
        let Some(wait) = self.waiting.take_if(|w| w.since.too_long()) else { return false };
        // A refused sign-in was told already.
        self.gave_up_waiting(!wait.refused);
        true
    }

    /// [`Self::waited_enough`] for a queue that ended, whose next songs a DJ asks a server for in vain.
    pub(super) fn waited_enough_for_dj(&mut self) -> bool {
        if !self.playback.idle || self.autodj_fails == 0 || !self.autodj_failing.too_long() {
            return false;
        }
        self.stay_quiet();
        self.autodj_again = None;
        self.gave_up_waiting(true);
        true
    }

    fn gave_up_waiting(&mut self, tell: bool) {
        tracing::info!("the server was away for too long; nothing starts by itself any more");
        if let Some(item) = self.queue.current().filter(|_| tell) {
            let name = self.server_name(&item.song.server_id);
            self.toast_error(crate::i18n::trf(
                "Could not reach {} for two hours. Press Play to try again.",
                &[&name],
            ));
        }
    }

    /// The current song waits for its server, which is neither connected nor being connected.
    fn waits_in_vain(&self) -> bool {
        self.waiting.as_ref().zip(self.queue.current()).is_some_and(|(wait, item)| {
            let id = &item.song.server_id;
            wait.uid == item.uid
                && !self.still_connecting(id)
                && (self.away.contains(id) || !self.sources.contains_key(id))
        })
    }

    /// A server was connected: a song that waits for another one, in vain, gives way to its songs.
    pub(super) fn server_connected(&mut self, id: &ServerId) -> Task<Message> {
        self.away.remove(id);
        self.waited_enough();
        if self.waits_in_vain() { self.go_on_without().unwrap_or_else(Task::none) } else { Task::none() }
    }

    /// A server could not be connected (`told`: the user sees that already): the music goes on without it
    /// if the current song waited for that.
    pub(super) fn connecting_failed(&mut self, id: &ServerId, reason: &str, told: bool) -> Task<Message> {
        self.waited_enough();
        if !self.waits_in_vain() || self.queue.current().is_none_or(|i| i.song.server_id != *id) {
            return Task::none();
        }
        let refused =
            reason.starts_with("Wrong username or password") || reason.starts_with("authentication failed");
        if self.away.insert(id.clone()) && !told {
            self.tell_away(id, refused);
        }
        if refused {
            self.leave_alone();
        }
        self.go_on_without().unwrap_or_else(Task::none)
    }

    /// The current song's server refuses the sign-in: asking again would not help. The song still gives way when
    /// a server that is being connected has something to play.
    fn leave_alone(&mut self) {
        let uid = self.queue.current().map(|i| i.uid).filter(|_| self.any_connecting());
        self.waiting = uid.map(|uid| ServerWait::new(uid, true));
    }

    /// `id` is not connected, and a song waits for it: tries again. YouTube Music is left alone.
    fn connect_again(&mut self, id: ServerId) -> Option<Task<Message>> {
        let server = self.config.servers.iter().find(|s| s.id == id)?.clone();
        // While another server is browsed, a failure of the one chosen is reported each time.
        let reported = self.config.active_server.as_ref() == Some(&id) && self.source.is_some();
        if server.kind == SourceKind::YouTubeMusic || reported || self.still_connecting(&id) {
            return None;
        }
        let known = self.waiting.as_mut().and_then(|w| w.secret.take());
        let secret = known.unwrap_or_else(|| self.secret_of(&server));
        self.waiting.as_mut()?.secret = Some(secret.clone());
        Some(self.connect_behind(server, secret?, false))
    }

    /// The server of `song`, the current one, is gone (or `refused` the sign-in). The music goes on with the
    /// next song that plays without it; the ones passed over stay in the queue. When there is none, the song
    /// stays, paused where it was, until the server is back or Play is pressed. A server that refuses is
    /// not asked again before that.
    fn server_away(&mut self, song: &Song, refused: bool) -> Task<Message> {
        let id = &song.server_id;
        self.retried = None;
        // While the app still connects to it there is nothing to report yet.
        let connecting = !refused && self.still_connecting(id);
        if !connecting {
            let news = self.away.insert(id.clone());
            let go_on = self.go_on_without();
            if news || go_on.is_none() {
                self.tell_away(id, refused);
            }
            if let Some(task) = go_on {
                return task;
            }
        }
        tracing::warn!("“{}” waits for its server", song.title);
        self.stop_first = false;
        let stop = self.stop_player();
        if refused {
            self.leave_alone();
        } else {
            self.waiting = self.queue.current().map(|i| ServerWait::new(i.uid, false));
        }
        stop
    }

    fn tell_away(&mut self, id: &ServerId, refused: bool) {
        let name =
            self.config.servers.iter().find(|s| s.id == *id).map(|s| s.name.clone()).unwrap_or_default();
        if refused {
            self.toast_warning(crate::i18n::trf("Please sign in to {} again.", &[&name]));
        } else {
            self.toast_error(crate::i18n::trf("Could not reach {}", &[&name]));
        }
    }

    /// Goes on with the next song that has its server or a downloaded copy.
    fn go_on_without(&mut self) -> Option<Task<Message>> {
        let uid = next_that(&self.queue, |song| {
            let id = &song.server_id;
            super::offline::local_track(song).is_some()
                || (self.sources.contains_key(id) && !self.away.contains(id))
        })?;
        self.queue.jump_to(uid);
        self.stop_first = true;
        Some(self.start_current())
    }

    /// The current song plays: its server is there, unless it is a downloaded copy.
    pub(super) fn server_heard(&mut self) {
        if !self.away.is_empty()
            && let Some(song) = self.queue.current().map(|i| &i.song)
            && super::offline::local_track(song).is_none()
        {
            self.away.remove(&song.server_id);
        }
    }

    /// Feishin's "shuffle all": random songs from the playing song's server (or
    /// any), played through the existing "Shuffle" menu action.
    fn shuffle_all(&mut self) -> Task<Message> {
        let server = self.queue.current().map(|i| i.song.server_id.clone());
        let source = server
            .and_then(|id| self.sources.get(&id).cloned())
            .or_else(|| self.sources.iter().min_by_key(|(id, _)| id.0.clone()).map(|(_, s)| s.clone()));
        let Some(source) = source else { return Task::none() };
        let fetch = Task::perform(
            async move { source.random_songs(SHUFFLE_ALL_COUNT, None).await.map_err(|e| e.to_string()) },
            |r| Message::Menu(MenuMsg::Songs(MenuAction::Shuffle, r)),
        );
        self.asked(Ask::Play, fetch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback::PlayerMsg;
    use crate::{Args, demo};
    use listen_player::PlayerEvent;
    use std::time::Instant;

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
        let songs = demo::album_songs(0)[..3].to_vec();
        s.queue.set(songs.clone(), 0);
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
    fn after_a_few_failures_in_a_row_the_queue_stops_on_the_song() {
        let mut s = live();
        let songs = [demo::album_songs(0), demo::album_songs(1)].concat();
        s.queue.set(songs.clone(), 0);
        fail_ladder(&mut s);
        fail_ladder(&mut s);
        assert_eq!(title(&s), songs[2].title, "broken songs are skipped");
        // The third one plays: the count starts again.
        heard(&mut s);
        for _ in 0..3 {
            assert!(s.playback.playing);
            fail_ladder(&mut s);
        }
        assert_eq!(title(&s), songs[4].title, "the third in a row stays");
        assert!(!s.playback.playing && s.keep_going().is_none());
        assert_eq!(messages(&s).len(), 1, "one message, not one per song");
        assert!(messages(&s)[0].contains(&songs[4].title), "about the song shown: {:?}", messages(&s));
        // Play tries again; Next asks the next one only.
        assert_eq!(press_play(&mut s), Some(Duration::ZERO));
        fail_ladder(&mut s);
        assert_eq!((title(&s), s.playback.playing), (songs[4].title.clone(), false));
        let _ = s.update(Message::Next);
        assert!(s.playback.playing);
        fail_ladder(&mut s);
        assert_eq!((title(&s), s.playback.playing), (songs[5].title.clone(), false));
        let _ = s.update(Message::Next);
        heard(&mut s);
        fail_ladder(&mut s);
        assert_eq!((title(&s), s.playback.playing), (songs[7].title.clone(), true), "a good song resets it");
    }

    #[test]
    fn a_failing_last_song_without_repeat_leaves_the_queue_open_for_new_songs() {
        let mut s = boot();
        let songs = demo::album_songs(0);
        s.queue.set(songs.clone(), songs.len() - 1);
        fail_ladder(&mut s);
        assert!(!s.playback.playing && s.playback.idle, "idle: whatever gets queued next starts");
    }

    #[test]
    fn the_wait_for_a_djs_songs_begins_when_the_queue_ends() {
        let mut s = boot();
        let songs = demo::album_songs(0);
        s.queue.set(songs.clone(), songs.len() - 1);
        // They failed to come yesterday, and the music was paused since.
        (s.autodj_fails, s.autodj_failing) = (1, Since::ago(20.0));
        fail_ladder(&mut s);
        assert!(s.playback.idle && !s.waited_enough_for_dj(), "{:?}", messages(&s));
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
    fn the_media_key_play_does_not_pause_a_station() {
        use crate::mpris::{MprisCmd, MprisMsg};
        let mut s = live();
        play_station(&mut s);
        let mut press = |cmd| {
            let _ = s.update(Message::Mpris(MprisMsg::Command(cmd)));
            s.playback.playing
        };
        assert!(press(MprisCmd::Play), "it plays already");
        assert!(!press(MprisCmd::Pause));
        assert!(press(MprisCmd::Play));
    }

    #[test]
    fn a_station_has_no_length_and_no_levelling_from_the_song_under_it() {
        let mut s = live();
        s.config.settings.playback.levelling = listen_core::settings::Levelling::Normal;
        s.queue.for_each_song_mut(|song| song.gain.track_gain = Some(-9.0));
        let level = |s: &mut Listen| {
            let begun = std::time::Instant::now();
            while s.levelling_active() && begun.elapsed() < Duration::from_secs(5) {
                let _ = s.levelling_tick();
                std::thread::sleep(Duration::from_millis(10));
            }
            s.level.decks[0].applied_db
        };
        assert!(level(&mut s) < -1.0 && !s.duration().is_zero(), "the song has both");
        play_station(&mut s);
        assert_eq!((level(&mut s), s.duration()), (0.0, Duration::ZERO));
        let _ = s.update(Message::Stop);
        assert!(level(&mut s) < -1.0 && !s.duration().is_zero(), "and has them back after it");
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

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn the_desktop_hears_of_every_jump_of_the_position() {
        let now = std::time::Instant::now();
        let after = |s: f32| now + Duration::from_secs_f32(s);
        let to = |s: &mut Listen, secs: f32| s.playback.position = Duration::from_secs_f32(secs);
        let mut s = live();
        s.playback.duration = Some(Duration::from_secs(200));
        assert!(s.mpris_jumped(now), "the first one");
        to(&mut s, 60.4);
        assert!(!s.mpris_jumped(after(10.0)), "it plays on");
        to(&mut s, 100.0);
        assert!(s.mpris_jumped(after(11.0)), "a seek");
        to(&mut s, 100.2);
        assert!(!s.mpris_jumped(after(12.0)));
        assert!(s.mpris_jumped(after(13.0)), "the stream stalls");
        s.playback.playing = false;
        assert!(!s.mpris_jumped(after(13.0)) && !s.mpris_jumped(after(60.0)), "paused, it stands still");
        s.playback.playing = true;
        assert!(!s.mpris_jumped(after(60.0)));
        s.queue.advance();
        to(&mut s, 0.3);
        assert!(!s.mpris_jumped(after(61.0)), "a song begins at its start");
        s.queue.advance();
        to(&mut s, 23.0);
        assert!(s.mpris_jumped(after(62.0)), "or later, after a transition");
        to(&mut s, 0.0);
        assert!(s.mpris_jumped(after(63.0)), "the same song from its start");
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn stopped_is_not_paused_and_a_position_outside_the_song_is_ignored() {
        use crate::media_types::{MprisCmd, Status};
        let mut s = live();
        s.playback.duration = Some(Duration::from_secs(200));
        let set = |s: &mut Listen, pos: f64| {
            let _ = s.on_mpris(crate::mpris::MprisMsg::Command(MprisCmd::SetPosition(pos)));
            s.playback.position.as_secs()
        };
        assert_eq!([set(&mut s, 201.0), set(&mut s, -5.0), set(&mut s, 90.0)], [50, 50, 90]);
        let _ = s.update(Message::TogglePlay);
        assert_eq!(s.mpris_state(None).status, Status::Paused);
        let _ = s.update(Message::Stop);
        assert_eq!(s.mpris_state(None).status, Status::Stopped);
    }

    /// mpv reports a length only when it differs from the last file's.
    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn the_desktop_shows_the_next_song_of_the_same_length_as_playing() {
        use crate::media_types::Status;
        let mut s = live();
        let event = |s: &mut Listen, e| drop(s.update(Message::Deck(0, PlayerMsg::Event(e))));
        event(&mut s, PlayerEvent::Duration(Duration::from_secs(40)));
        assert_eq!(s.mpris_state(None).status, Status::Playing);
        let _ = s.update(Message::Next);
        event(&mut s, PlayerEvent::Position(Duration::from_secs(9)));
        assert_eq!(s.mpris_state(None).status, Status::Paused, "not before it is heard");
        resolved(&mut s);
        event(&mut s, PlayerEvent::Restarted);
        event(&mut s, PlayerEvent::Position(Duration::from_millis(100)));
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
            let song = Duration::from_secs(50);
            assert_eq!(s.playback.position, song, "where it was, not the station's time");
            assert_eq!(press_play(&mut s), Some(song));
        }
    }

    #[test]
    fn a_station_leaves_the_place_of_the_waiting_song_alone() {
        let mut s = live();
        let song = Duration::from_secs(50);
        s.playback.scrobbled = true;
        s.playback.heard = s.queue.current().map(|i| i.uid);
        play_station(&mut s);
        station_at(&mut s, Duration::from_secs(600));
        let server = s.queue.current().unwrap().song.server_id.clone();
        assert_eq!((s.song_position(), s.queue_for_server(&server).position), (song, song));
        // Cut off, opened again, and another station.
        stream_event(&mut s, PlayerEvent::Ended);
        assert_eq!(s.song_position(), song);
        let _ = press_play(&mut s);
        station_at(&mut s, Duration::from_secs(20));
        s.radio.stations.push(listen_source::InternetRadio { id: "r2".into(), ..station() });
        let _ = s.update(Message::Radio(super::super::radio::RadioMsg::Play("r2".into())));
        station_at(&mut s, Duration::from_secs(30));
        assert_eq!(s.song_position(), song);
        let _ = s.update(Message::Stop);
        assert_eq!(press_play(&mut s), Some(song));
        assert!(s.playback.scrobbled, "the same play goes on: it is not counted twice");
        // Another song waits now: that one starts at its beginning.
        play_station(&mut s);
        let waiting = s.queue.current().unwrap().uid;
        s.queue.remove(waiting);
        station_at(&mut s, Duration::from_secs(600));
        assert_eq!(s.song_position(), Duration::ZERO);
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
    fn after_two_hours_without_the_server_only_play_starts_the_music() {
        let other = || ServerId("other".into());
        type Act = fn(&mut Listen) -> Option<Task<Message>>;
        let acts: [(&str, Act); 4] = [
            ("the check", |s| s.keep_going()),
            ("the server answers", |s| {
                answered(s, true, None);
                None
            }),
            ("another server is there", |s| Some(s.server_connected(&ServerId("other".into())))),
            ("connecting fails", |s| {
                let id = s.queue.current()?.song.server_id.clone();
                Some(s.connecting_failed(&id, "refused", false))
            }),
        ];
        for ((what, act), auto_dj) in acts.into_iter().flat_map(|a| [(a, false), (a, true)]) {
            for waited in [1.9, 2.1] {
                let mut s = waiting_for_the_server();
                s.config.settings.auto_dj.enabled = auto_dj;
                s.overlay.toasts.clear();
                // A server that came back since has something to play.
                let source = s.sources.values().next().unwrap().clone();
                s.sources.insert(other(), source);
                of_server(&mut s, "other", &[4]);
                let (song, length) = (title(&s), s.queue.len());
                s.waiting.as_mut().unwrap().since = Since::ago(waited);
                let went_on = act(&mut s).is_some() || s.playback.playing;
                if waited < 2.0 {
                    assert!(went_on && !messages(&s).iter().any(|m| m.contains("two hours")), "{what}");
                    continue;
                }
                assert!(!s.playback.playing && s.waiting.is_none(), "{what}");
                assert_eq!((title(&s), s.queue.len()), (song.clone(), length), "{what}");
                assert_eq!(
                    messages(&s),
                    ["Could not reach nd for two hours. Press Play to try again."],
                    "{what}"
                );
                // And it stays quiet, whatever comes.
                assert!(s.keep_going().is_none(), "{what}");
                answered(&mut s, true, None);
                let _ = s.server_connected(&other());
                assert!(!s.playback.playing && title(&s) == song && messages(&s).len() == 1, "{what}");
                assert_eq!(press_play(&mut s), Some(Duration::from_secs(50)), "{what}: Play tries again");
                assert_eq!(title(&s), song);
            }
        }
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
        // It could not be connected, and the queue has only its songs: the song goes on waiting.
        let (mut s, id, _) = start();
        let failed = |id: &ServerId| Message::Connected(id.clone(), Err("refused".into()));
        s.source = s.sources.values().next().cloned();
        let _ = s.update(failed(&id));
        assert_eq!(s.queue.current_position(), Some(1));
        assert!(s.waiting.is_some() && !s.playback.playing);
        assert_eq!(messages(&s), ["Could not reach NAS"]);
        s.connecting_behind.insert(id.clone());
        let _ = s.update(failed(&id));
        assert_eq!(messages(&s).len(), 1, "said once, however often it is tried");
        // With songs of the other server in it, those go on.
        let (mut s, id, _) = start();
        s.source = s.sources.values().next().cloned();
        let theirs = of_server(&mut s, "other", &[4]);
        let _ = s.update(failed(&id));
        assert_eq!(s.queue.current().map(|i| i.uid), Some(theirs[0]));
        assert!(s.waiting.is_none() && s.playback.playing);
        assert_eq!(messages(&s), ["Could not reach NAS"]);
    }

    fn messages(s: &Listen) -> Vec<String> {
        s.overlay.toasts.iter().map(|t| t.message.clone()).collect()
    }

    /// Gives the songs at these places in the play order to another server; their ids in the queue.
    fn of_server(s: &mut Listen, server: &str, places: &[usize]) -> Vec<u64> {
        let theirs: Vec<_> = places.iter().map(|&p| s.queue.iter().nth(p).expect("a song").clone()).collect();
        s.queue.for_each_song_mut(|song| {
            if theirs.iter().any(|t| t.song.id == song.id) {
                song.server_id = ServerId(server.into());
            }
        });
        theirs.iter().map(|t| t.uid).collect()
    }

    /// The queue of [`live_on_a_dead_server`] (song 2 plays) with songs 4 and 6 of a server that works.
    fn live_on_two_servers() -> (Listen, Vec<u64>) {
        let mut s = live_on_a_dead_server();
        let source = s.sources.values().next().unwrap().clone();
        s.sources.insert(ServerId("other".into()), source);
        let theirs = of_server(&mut s, "other", &[3, 5]);
        (s, theirs)
    }

    /// The current song was started and has played for a while.
    fn heard(s: &mut Listen) {
        resolved(s);
        stream_event(s, PlayerEvent::Restarted);
        stream_event(s, PlayerEvent::Position(Duration::from_secs(30)));
    }

    /// The current song cannot be played, and its server does not answer.
    fn server_gone(s: &mut Listen) {
        fail_ladder(s);
        answered(s, false, Some("mpv: loading failed"));
    }

    #[test]
    fn without_its_server_the_music_goes_on_with_the_songs_of_another() {
        let (mut s, theirs) = live_on_two_servers();
        let length = s.queue.len();
        let current = |s: &Listen| s.queue.current().map(|i| i.uid);
        server_gone(&mut s);
        assert_eq!(current(&s), Some(theirs[0]), "the next song that plays");
        assert!(s.playback.playing && s.waiting.is_none());
        assert_eq!((messages(&s).len(), s.queue.len()), (1, length), "one message, nothing left the queue");
        // It ends; the next song is one of the server that is away: on to the other's again, silently.
        heard(&mut s);
        s.queue.advance();
        fail(&mut s); // no retries: each may take many seconds
        answered(&mut s, false, Some("mpv: loading failed"));
        assert_eq!(current(&s), Some(theirs[1]));
        assert_eq!(messages(&s).len(), 1);
        // When it turns out to be back, a song that failed gets its retries.
        let first = s.queue.iter().next().unwrap().uid;
        s.queue.jump_to(first);
        fail(&mut s);
        answered(&mut s, true, Some("mpv: loading failed"));
        assert_eq!(current(&s), Some(first));
        fail(&mut s);
        assert!(s.playback.playing && current(&s) == Some(first) && messages(&s).len() == 1);
        // The server is back, one of its songs plays; the next outage is reported again.
        let first = s.queue.iter().next().unwrap().uid;
        s.queue.jump_to(first);
        let _ = s.start_current();
        heard(&mut s);
        s.overlay.toasts.clear();
        server_gone(&mut s);
        assert_eq!((current(&s), messages(&s).len()), (Some(theirs[0]), 1));
    }

    #[test]
    fn going_on_without_the_server_keeps_to_repeat_and_shuffle() {
        use listen_core::queue::Repeat;
        let songs = demo::album_songs(0);
        let last = songs.len() - 1;
        let mut q = listen_core::queue::Queue::new();
        q.set(songs.clone(), 3);
        let uid = |q: &listen_core::queue::Queue, p: usize| q.iter().nth(p).map(|i| i.uid);
        let first = |s: &Song| s.id == songs[0].id;
        assert_eq!(next_that(&q, |_| true), uid(&q, 4));
        assert_eq!(next_that(&q, first), None, "the queue does not start over");
        q.repeat = Repeat::All;
        assert_eq!(next_that(&q, first), uid(&q, 0), "it does with repeat all");
        assert_eq!(next_that(&q, |s| s.id == songs[3].id), None, "but not to the same song");
        q.repeat = Repeat::One;
        assert_eq!(next_that(&q, |_| true), None, "repeat one keeps its song");
        q.repeat = Repeat::Off;
        q.toggle_shuffle();
        let order: Vec<String> = q.iter().map(|i| i.song.id.clone()).collect();
        assert_eq!(
            next_that(&q, |s| order[2..].contains(&s.id)),
            uid(&q, 2),
            "the order heard, not the list's"
        );
        assert_eq!(next_that(&q, |s| s.id == order[last]), uid(&q, last));
    }

    #[test]
    fn a_song_that_waits_gives_way_when_another_server_connects() {
        let (mut s, theirs) = live_on_two_servers();
        let id = s.queue.current().unwrap().song.server_id.clone();
        s.config.servers.push(listen_core::config::ServerConfig {
            id: id.clone(),
            name: "NAS".into(),
            kind: SourceKind::Subsonic,
            url: "http://127.0.0.1:1".into(),
            username: "me".into(),
        });
        // Play before anything is connected; this server refuses at once, the other one takes longer.
        let other = s.sources.remove(&ServerId("other".into())).unwrap();
        s.sources.clear();
        s.config.active_server = Some(ServerId("other".into()));
        s.connecting = true;
        s.connecting_behind.insert(id.clone());
        fail_ladder(&mut s);
        let _ = s.update(Message::Connected(id, Err("refused".into())));
        assert!(s.waiting.is_some() && s.connecting && s.servers.failure.is_none(), "the other one may work");
        assert_eq!(messages(&s), ["Could not reach NAS"]);
        let connected = Message::Connected(ServerId("other".into()), Ok(crate::app::SourceHandle(other)));
        let _ = s.update(connected);
        assert_eq!(s.queue.current().map(|i| i.uid), Some(theirs[0]));
        assert!(s.waiting.is_none() && s.playback.playing);
    }

    #[test]
    fn a_song_whose_server_refuses_gives_way_when_another_server_connects() {
        for told_by_the_song in [false, true] {
            let (mut s, theirs) = live_on_two_servers();
            let id = s.queue.current().unwrap().song.server_id.clone();
            let other = s.sources.remove(&ServerId("other".into())).unwrap();
            s.config.active_server = Some(ServerId("other".into()));
            s.connecting = true;
            if told_by_the_song {
                fail_ladder(&mut s);
                let (failed, answer) = (Some("mpv: loading failed".into()), Answer::SignIn);
                let _ = s.update(Message::ServerAnswered { token: s.play_token, answer, failed });
            } else {
                s.sources.clear();
                s.config.servers.push(server_config(&id));
                s.connecting_behind.insert(id.clone());
                fail_ladder(&mut s);
                let _ = s.update(Message::Connected(id, Err("Wrong username or password".into())));
            }
            assert!(!s.playback.playing);
            assert!(s.keep_going().is_none(), "a server that refuses is not asked again");
            let connected = Message::Connected(ServerId("other".into()), Ok(crate::app::SourceHandle(other)));
            let _ = s.update(connected);
            assert_eq!(s.queue.current().map(|i| i.uid), Some(theirs[0]));
            assert!(s.waiting.is_none() && s.playback.playing);
        }
    }

    fn server_config(id: &ServerId) -> listen_core::config::ServerConfig {
        listen_core::config::ServerConfig {
            id: id.clone(),
            name: "NAS".into(),
            kind: SourceKind::Subsonic,
            url: "http://127.0.0.1:1".into(),
            username: "me".into(),
        }
    }

    /// The current song waits for a server that is not connected; no other is there either.
    fn waiting_for_an_unknown_server() -> (Listen, ServerId) {
        let mut s = live_on_a_dead_server();
        let id = s.queue.current().unwrap().song.server_id.clone();
        s.sources.clear();
        s.config.servers.push(server_config(&id));
        s.config.active_server = Some(ServerId("other".into()));
        fail_ladder(&mut s);
        assert!(s.waiting.is_some());
        (s, id)
    }

    #[test]
    fn the_server_page_names_the_chosen_server_not_the_one_a_song_waits_for() {
        let (mut s, id) = waiting_for_an_unknown_server();
        let failed = |id: &ServerId| Message::Connected(id.clone(), Err("no answer".into()));
        s.config.servers.push(server_config(&ServerId("other".into())));
        s.connecting = true;
        let _ = s.update(failed(&ServerId("other".into())));
        let named = |s: &Listen| s.servers.failure.as_ref().map(|f| f.id().0.clone());
        assert_eq!(named(&s).as_deref(), Some("other"));
        s.connecting_behind.insert(id.clone());
        let _ = s.update(failed(&id));
        assert_eq!(named(&s).as_deref(), Some("other"), "a song waits for that one, nobody chose it");
        // Chosen by hand: now it is that one.
        s.connecting = true;
        let _ = s.update(failed(&id));
        assert_eq!((named(&s).as_deref(), s.connecting), (Some("nd"), false));
    }

    #[test]
    fn the_password_is_read_once_while_a_song_waits() {
        let dir = std::env::temp_dir().join(format!("listen-wait-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for stored in [true, false] {
            let (mut s, id) = waiting_for_an_unknown_server();
            let secrets = crate::secrets::Secrets::with_store(&dir, listen_core::config::SecretStore::File);
            if stored {
                assert!(secrets.set(&id, "pw"));
            }
            s.secrets = Some(secrets);
            assert_eq!(s.keep_going().is_some(), stored);
            assert_eq!(s.connecting_behind.remove(&id), stored);
            let secrets = s.secrets.as_ref().unwrap();
            if stored {
                secrets.delete(&id);
            } else {
                assert!(secrets.set(&id, "pw"));
            }
            assert_eq!(s.keep_going().is_some(), stored, "not asked for again");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_server_that_hangs_is_asked_after_the_first_wait() {
        let hangs = || {
            let mut s = live_on_a_dead_server();
            let _ = s.start_current();
            resolved(&mut s);
            let told = record(&mut s);
            s.load_began = Instant::now().checked_sub(Duration::from_secs(10));
            let task = s.update(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Error("timeout".into()))));
            settle(&mut s, task);
            assert_eq!(told(), ["stop"], "no second wait before the server was asked");
            s
        };
        let s = hangs();
        assert_eq!(messages(&s), ["Could not reach "], "it does not answer: {:?}", s.away);
        assert!(s.waiting.is_some() && !s.playback.playing);
        // It answers: the song gets its retries.
        let mut s = live_on_a_dead_server();
        let _ = s.start_current();
        resolved(&mut s);
        s.load_began = Instant::now().checked_sub(Duration::from_secs(10));
        fail(&mut s);
        assert!(s.playback.playing);
        for _ in 0..4 {
            assert_eq!((s.queue.current_position(), messages(&s).len()), (Some(1), 0));
            if s.retried.is_some_and(|(_, n, _)| n == 0) {
                answered(&mut s, true, Some("mpv: timeout"));
            } else {
                fail(&mut s);
            }
        }
        answered(&mut s, true, Some("mpv: timeout"));
        assert_eq!((s.queue.current_position(), messages(&s).len()), (Some(2), 1), "then it is skipped");
    }

    #[test]
    fn a_refused_sign_in_goes_on_with_the_songs_of_another_server() {
        let (mut s, theirs) = live_on_two_servers();
        fail_ladder(&mut s);
        let failed = Some("mpv: loading failed".into());
        let _ = s.update(Message::ServerAnswered { token: s.play_token, answer: Answer::SignIn, failed });
        assert_eq!(s.queue.current().map(|i| i.uid), Some(theirs[0]));
        assert!(messages(&s)[0].starts_with("Please sign in to") && s.overlay.toasts.len() == 1);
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

    /// The current song starts, plays up to `secs`, and its stream is over; mpv goes on if it can.
    fn heard_until(s: &mut Listen, secs: u64) {
        resolved(s);
        stream_event(s, PlayerEvent::Restarted);
        stream_event(s, PlayerEvent::Position(Duration::from_secs(secs)));
        stream_event(s, PlayerEvent::Finished { at: Duration::from_secs(secs), length: None });
        let more = s.queue.peek_next().is_some();
        stream_event(s, if more { PlayerEvent::Advanced } else { PlayerEvent::Ended });
    }

    /// [`live`] with a queue of `count` songs of five minutes, the first one started.
    fn live_on_long_songs(count: usize) -> Listen {
        let mut s = live();
        let mut songs = demo::album_songs(0);
        songs.truncate(count);
        songs.iter_mut().for_each(|song| song.duration = Duration::from_secs(300));
        s.queue.set(songs, 0);
        let _ = s.start_current();
        s
    }

    #[test]
    fn a_song_whose_stream_breaks_off_goes_on_where_it_was() {
        for count in [3, 1] {
            let mut s = live_on_long_songs(count);
            let commands = record(&mut s);
            let first = title(&s);
            heard_until(&mut s, 100);
            assert_eq!((title(&s), s.playback.playing), (first.clone(), true), "{count} songs");
            assert_eq!(s.resume_at, Some((s.play_token, Duration::from_secs(100))));
            assert!(commands().iter().all(|c| c != "loadfile"));
            // And again further on.
            heard_until(&mut s, 200);
            assert_eq!((title(&s), s.resume_at), (first, Some((s.play_token, Duration::from_secs(200)))));
            assert!(messages(&s).is_empty());
        }
    }

    #[test]
    fn a_song_shorter_than_its_tags_say_is_over_when_it_ends_twice_at_the_same_place() {
        let mut s = live_on_long_songs(2);
        s.queue.repeat = Repeat::All;
        let titles: Vec<_> = s.queue.iter().map(|i| i.song.title.clone()).collect();
        heard_until(&mut s, 100);
        assert_eq!(title(&s), titles[0], "tried again there once");
        heard_until(&mut s, 100);
        assert_eq!((title(&s), s.playback.position), (titles[1].clone(), Duration::ZERO));
        assert!(s.playback.playing && messages(&s).is_empty());
    }

    #[test]
    fn a_whole_file_ends_where_it_ends_whatever_its_tags_say() {
        let mut s = live_on_long_songs(2);
        let next = s.queue.peek_next().map(|i| i.song.title.clone()).unwrap();
        resolved(&mut s);
        stream_event(&mut s, PlayerEvent::Restarted);
        let (at, length) = (Duration::from_secs(100), Some(Duration::from_millis(100_400)));
        stream_event(&mut s, PlayerEvent::Finished { at, length });
        // The next song's first report can come before the move to it.
        stream_event(&mut s, PlayerEvent::Position(Duration::ZERO));
        stream_event(&mut s, PlayerEvent::Advanced);
        assert_eq!(title(&s), next);
        // The connection breaks: the file is longer than what came.
        let (at, length) = (Duration::from_secs(50), Some(Duration::from_secs(310)));
        stream_event(&mut s, PlayerEvent::Finished { at, length });
        stream_event(&mut s, PlayerEvent::Ended);
        assert_eq!((title(&s), s.playback.playing), (next, true));
        assert_eq!(s.resume_at, Some((s.play_token, Duration::from_secs(50))));
    }

    #[test]
    fn songs_that_break_off_at_once_do_not_use_up_the_queue() {
        let mut s = live_on_long_songs(3);
        let titles: Vec<_> = s.queue.iter().map(|i| i.song.title.clone()).collect();
        for title_now in &titles {
            assert_eq!(&title(&s), title_now);
            for _ in 0..4 {
                heard_until(&mut s, 0);
            }
        }
        assert_eq!((title(&s), s.playback.playing), (titles[2].clone(), false), "stops on the third");
        assert_eq!(messages(&s).len(), 1);
    }

    /// A server that writes down which plays it is told of: `true` for a scrobble, `false` for "now playing".
    fn listening_server(s: &mut Listen) -> std::sync::Arc<std::sync::Mutex<Vec<bool>>> {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let told = std::sync::Arc::<std::sync::Mutex<Vec<bool>>>::default();
        let log = told.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut line = String::new();
                let _ = std::io::BufReader::new(&stream).read_line(&mut line);
                if line.contains("/scrobble") {
                    log.lock().unwrap().push(line.contains("submission=true"));
                }
                let _ =
                    stream.write_all(b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}");
            }
        });
        let id = listen_core::model::ServerId("nd".into());
        let source = listen_subsonic::Subsonic::new(id.clone(), &url, "me", "pw").expect("client");
        s.sources.insert(id.clone(), std::sync::Arc::new(source));
        s.queue.for_each_song_mut(|song| song.server_id = id.clone());
        told
    }

    /// Events of the song that plays; what the app does about them is done, too.
    fn heard_through(s: &mut Listen, seconds: std::ops::RangeInclusive<u64>, events: Vec<PlayerEvent>) {
        let positions = seconds.map(|at| PlayerEvent::Position(Duration::from_secs(at)));
        for event in [PlayerEvent::Restarted].into_iter().chain(positions).chain(events) {
            let task = s.update(Message::Deck(0, PlayerMsg::Event(event)));
            settle(s, task);
        }
    }

    #[test]
    fn a_play_that_goes_on_after_a_failure_counts_once() {
        let cut = |at| {
            vec![PlayerEvent::Finished { at: Duration::from_secs(at), length: None }, PlayerEvent::Ended]
        };
        let failed = |_| vec![PlayerEvent::Error("loading failed".into())];
        for (way, events) in [("cut", &cut as &dyn Fn(u64) -> Vec<PlayerEvent>), ("failed", &failed)] {
            // Scrobbled after 30 s of 40: the break comes before or after that.
            for at in [20, 34] {
                let mut s = live();
                s.config.settings.integrations.scrobble_mode =
                    listen_core::settings::ScrobbleMode::Percentage;
                let mut song = demo::album_songs(0).remove(0);
                song.duration = Duration::from_secs(40);
                s.queue.set(vec![song], 0);
                s.config.settings.lyrics.sources.clear(); // nothing is asked for on the internet
                let told = listening_server(&mut s);
                let start = s.start_current();
                settle(&mut s, start);
                heard_through(&mut s, 0..=at, events(at));
                assert_eq!(s.playback.position, Duration::from_secs(at), "{way} at {at}: goes on there");
                heard_through(&mut s, at..=40, vec![]);
                assert_eq!(*told.lock().unwrap(), [false, true], "{way} at {at}");
                assert_eq!(s.history.entries.len(), 1, "{way} at {at}");
            }
        }
    }

    #[test]
    fn a_song_that_goes_on_after_a_wait_or_from_its_other_copy_counts_once() {
        let mut s = live_on_long_songs(1);
        s.config.settings.playback.scrobble_at_secs = 10;
        stream_event(&mut s, PlayerEvent::Position(Duration::ZERO));
        let counted = |s: &mut Listen, from: u64| {
            resolved(s);
            stream_event(s, PlayerEvent::Restarted);
            for at in from..=from + 20 {
                stream_event(s, PlayerEvent::Position(Duration::from_secs(at)));
            }
            s.history.entries.len()
        };
        assert_eq!(counted(&mut s, 0), 1);
        // mpv was loaded anew: Play goes on at the place.
        s.wait_at(Duration::from_secs(20));
        assert_eq!(press_play(&mut s), Some(Duration::from_secs(20)));
        assert_eq!(counted(&mut s, 20), 1);
        // Started again by hand: another play.
        let _ = s.start_current();
        assert_eq!(counted(&mut s, 0), 2);
        // A finished song played again as well.
        stream_event(&mut s, PlayerEvent::Position(Duration::from_secs(300)));
        ended(&mut s);
        assert_eq!(press_play(&mut s), Some(Duration::ZERO));
        assert_eq!(counted(&mut s, 0), 3);
    }

    #[test]
    fn a_finished_or_stopped_song_played_from_the_middle_is_a_new_play() {
        let heard = |s: &mut Listen, from: u64| {
            for at in from..=from + 20 {
                stream_event(s, PlayerEvent::Position(Duration::from_secs(at)));
            }
        };
        for end in
            ["alone", "with the sleep timer", "with a late report", "past the end by Next", "on a device"]
        {
            let mut s = live_on_long_songs(1);
            s.config.settings.playback.scrobble_at_secs = 10;
            if end == "with the sleep timer" {
                s.sleep_timer = Some(crate::app::sleep_timer::SleepTimer::end_of_song());
            }
            resolved(&mut s);
            stream_event(&mut s, PlayerEvent::Restarted);
            heard(&mut s, 0);
            assert_eq!(s.history.entries.len(), 1, "{end}");
            stream_event(&mut s, PlayerEvent::Position(Duration::from_secs(300)));
            match end {
                "past the end by Next" => drop(s.update(Message::Next)),
                "on a device" => {
                    let _ = s.dlna_song_ended();
                    s.wait_at(Duration::ZERO); // and back to this computer
                }
                _ => ended(&mut s),
            }
            if end == "with a late report" {
                stream_event(&mut s, PlayerEvent::Position(Duration::from_secs(300)));
            }
            let _ = s.update(Message::Seek(5.0));
            assert!(press_play(&mut s).is_some(), "{end}");
            resolved(&mut s);
            stream_event(&mut s, PlayerEvent::Restarted);
            heard(&mut s, 5);
            assert_eq!(s.history.entries.len(), 2, "{end}");
        }
        // Stop rewinds the song, which stays loaded: Play goes on with the play that was counted.
        let mut s = live_on_long_songs(1);
        s.config.settings.playback.scrobble_at_secs = 10;
        resolved(&mut s);
        stream_event(&mut s, PlayerEvent::Restarted);
        heard(&mut s, 0);
        let _ = s.update(Message::Stop);
        assert_eq!(press_play(&mut s), None);
        heard(&mut s, 0);
        assert_eq!(s.history.entries.len(), 1);
    }

    #[test]
    fn each_lap_of_repeat_one_counts() {
        let mut s = live_on_long_songs(1);
        s.queue.repeat = Repeat::One;
        s.config.settings.playback.scrobble_at_secs = 10;
        resolved(&mut s);
        stream_event(&mut s, PlayerEvent::Restarted);
        for lap in 1..=3 {
            for at in 0..=20 {
                stream_event(&mut s, PlayerEvent::Position(Duration::from_secs(at)));
            }
            assert_eq!(s.history.entries.len(), lap);
            let end = Duration::from_secs(300);
            stream_event(&mut s, PlayerEvent::Finished { at: end, length: None });
            stream_event(&mut s, PlayerEvent::Advanced);
        }
    }

    #[test]
    fn a_seek_behind_the_real_end_of_a_song_ends_it() {
        for (count, repeat) in [(2, Repeat::Off), (1, Repeat::Off), (2, Repeat::All)] {
            let mut s = live_on_long_songs(count);
            s.queue.repeat = repeat;
            let last = s.queue.iter().last().map(|i| i.song.title.clone()).unwrap();
            heard_until(&mut s, 200);
            // Nothing is there to go on with.
            resolved(&mut s);
            stream_event(&mut s, PlayerEvent::Error(listen_player::NOTHING_TO_PLAY.into()));
            assert_eq!((title(&s), s.playback.position), (last, Duration::ZERO), "{count} songs");
            assert_eq!((s.playback.playing, s.playback.idle), (count == 2, count == 1));
            assert_eq!((s.failures, messages(&s).len()), (0, 0));
        }
    }

    #[test]
    fn a_connection_that_breaks_for_good_is_not_the_songs_end() {
        let mut s = live_on_long_songs(2);
        let first = title(&s);
        heard_until(&mut s, 100);
        resolved(&mut s);
        stream_event(&mut s, PlayerEvent::Error("loading failed".into()));
        assert_eq!((title(&s), s.resume_at), (first, Some((s.play_token, Duration::from_secs(100)))));
    }

    #[test]
    fn the_end_of_song_sleep_timer_pauses_after_a_song_that_was_shorter_than_its_tags_say() {
        use crate::app::sleep_timer::SleepTimer;
        let mut s = live_on_long_songs(2);
        let next = s.queue.peek_next().map(|i| i.song.title.clone()).unwrap();
        s.sleep_timer = Some(SleepTimer::end_of_song());
        heard_until(&mut s, 200);
        resolved(&mut s);
        stream_event(&mut s, PlayerEvent::Error(listen_player::NOTHING_TO_PLAY.into()));
        assert_eq!((title(&s), s.playback.playing, s.sleep_timer.is_none()), (next, false, true));
        resolved(&mut s);
        assert_eq!((s.playback.playing, s.restored), (false, Some(Duration::ZERO)));
    }

    /// The next song's server is not connected, or its address was not there in time.
    #[test]
    fn the_end_of_song_sleep_timer_pauses_when_the_player_has_no_next_song() {
        use crate::app::sleep_timer::SleepTimer;
        let mut s = live_on_long_songs(3);
        let next = s.queue.peek_next().map(|i| i.song.title.clone()).unwrap();
        s.sleep_timer = Some(SleepTimer::end_of_song());
        resolved(&mut s);
        stream_event(&mut s, PlayerEvent::Restarted);
        stream_event(&mut s, PlayerEvent::Position(Duration::from_secs(300)));
        ended(&mut s);
        assert_eq!((title(&s), s.playback.playing, s.sleep_timer.is_none()), (next.clone(), false, true));
        let failed = Err("not connected".into());
        let _ = s.update(Message::StreamsResolved { token: s.play_token, current: failed, next: None });
        assert_eq!((title(&s), s.playback.playing, s.restored), (next, false, Some(Duration::ZERO)));
        assert!(s.keep_going().is_none(), "nothing starts by itself");
    }

    #[test]
    fn the_end_of_song_sleep_timer_holds_after_the_last_song() {
        use crate::app::sleep_timer::SleepTimer;
        for ai_dj in [false, true] {
            let mut s = live_on_long_songs(1);
            s.paths = None;
            s.config.settings.ai_dj.enabled = ai_dj;
            let song = title(&s);
            s.sleep_timer = Some(SleepTimer::end_of_song());
            resolved(&mut s);
            stream_event(&mut s, PlayerEvent::Restarted);
            ended(&mut s);
            assert_eq!((title(&s), s.playback.playing, s.sleep_timer.is_none()), (song.clone(), false, true));
            assert!(messages(&s)[0].contains(&song), "{:?}", messages(&s));
            // What a DJ was still looking for arrives.
            let _ = s.autodj_queue(vec![(demo::album_songs(1)[0].clone(), dj_why())], false);
            assert_eq!((title(&s), s.playback.playing), (song.clone(), false), "AI DJ: {ai_dj}");
            assert_eq!(press_play(&mut s), Some(Duration::ZERO));
            assert_eq!(title(&s), song);
        }
    }

    #[test]
    fn the_end_of_song_sleep_timer_is_used_up_by_the_last_song_on_a_device() {
        let mut s = live_on_long_songs(1);
        s.sleep_timer = Some(crate::app::sleep_timer::SleepTimer::end_of_song());
        let _ = s.dlna_song_ended();
        assert!(s.sleep_timer.is_none() && !s.playback.playing);
        assert_eq!(messages(&s).len(), 1);
    }

    #[test]
    fn a_queue_that_stops_without_a_timer_goes_on_when_songs_come() {
        let mut s = live_on_long_songs(2);
        let song = title(&s);
        resolved(&mut s);
        stream_event(&mut s, PlayerEvent::Restarted);
        ended(&mut s);
        assert_eq!((title(&s), s.playback.idle), (song, true));
    }

    #[test]
    fn a_song_that_is_cut_on_a_later_lap_goes_on_where_it_was() {
        let mut s = live_on_long_songs(1);
        s.queue.repeat = Repeat::One;
        heard_until(&mut s, 100);
        heard_until(&mut s, 100); // that is its end
        heard_until(&mut s, 50);
        assert_eq!(s.resume_at, Some((s.play_token, Duration::from_secs(50))));
    }

    #[test]
    fn a_song_that_does_not_play_does_not_get_the_length_of_the_next() {
        let mut s = live_on_long_songs(6);
        for _ in 0..3 {
            resolved(&mut s);
            stream_event(&mut s, PlayerEvent::Duration(Duration::from_secs(55)));
            fail_ladder(&mut s);
            // mpv has moved on to the entry behind it.
            stream_event(&mut s, PlayerEvent::Duration(Duration::from_secs(55)));
            assert_eq!(s.duration(), Duration::from_secs(300));
        }
        assert!(!s.playback.playing);
        // The next start gets its own length.
        press_play(&mut s);
        resolved(&mut s);
        stream_event(&mut s, PlayerEvent::Duration(Duration::from_secs(301)));
        assert_eq!(s.duration(), Duration::from_secs(301));
    }

    #[test]
    fn the_heart_and_the_stars_leave_the_song_under_a_station_alone() {
        use crate::app::fullscreen_state::FullscreenMsg;
        use crate::app::hotkeys::{FavoriteMode, HotkeysMsg, SongRef};
        use crate::app::integrations::IntegrationsMsg;
        use crate::remote::Command;
        let mut s = live_on_a_dead_server();
        let song = s.queue.current().map(|i| i.song.clone()).unwrap();
        assert!(song.rating != Some(2));
        let remote = |cmd| Message::Integrations(IntegrationsMsg::Remote(cmd));
        let press = |s: &mut Listen| {
            let mut changed = Vec::new();
            let likes = [
                Message::ToggleFavorite,
                Message::Hotkeys(HotkeysMsg::Favorite(SongRef::Current, FavoriteMode::Toggle)),
                remote(Command::Favorite { id: song.id.clone(), favorite: !song.favorite }),
            ];
            let stars = [
                Message::Hotkeys(HotkeysMsg::Rate(2)),
                Message::Fullscreen(FullscreenMsg::Rate(2)),
                remote(Command::Rating { id: song.id.clone(), rating: 2 }),
            ];
            for message in likes.into_iter().chain(stars) {
                s.queue.for_each_song_mut(|q| (q.favorite, q.rating) = (song.favorite, song.rating));
                let _ = s.update(message);
                let now = &s.queue.current().unwrap().song;
                changed.push((now.favorite, now.rating) != (song.favorite, song.rating));
            }
            changed
        };
        assert_eq!(press(&mut s), [true; 6], "they rate the song that plays");
        play_station(&mut s);
        assert_eq!(press(&mut s), [false; 6]);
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

    // ---- a seek while the stream opens ------------------------------------------------------

    /// Where mpv was told to go, in seconds.
    fn seeks(recorded: &listen_player::mpv::Recorded) -> Vec<f64> {
        let commands = recorded.lock().unwrap();
        commands.iter().filter(|c| c[0] == "seek").filter_map(|c| c[1].as_f64()).collect()
    }

    #[test]
    fn a_place_chosen_while_the_song_opens_holds() {
        let place = Duration::from_secs;
        let choices: [(&str, &[Message], u64); 4] = [
            ("the seek bar", &[Message::Seek(30.0)], 30),
            ("the last one counts", &[Message::Seek(30.0), Message::Seek(60.0)], 60),
            ("the skip button", &[Message::SkipForward], 110),
            ("stop", &[Message::Stop], 0),
        ];
        for (what, messages, wanted) in choices {
            let mut s = live_on_long_songs(3);
            let _ = s.start_current_at(place(100)); // a song restored there
            let (player, recorded) = listen_player::Player::recording();
            s.decks.set(0, Some(player));
            resolved(&mut s);
            for m in messages {
                let task = s.update(m.clone());
                settle(&mut s, task);
            }
            assert_eq!(s.playback.position, place(wanted), "{what}");
            assert!(seeks(&recorded).is_empty(), "{what}: mpv has no file yet");
            // The file is open; mpv still tells where the stream began.
            let duration = PlayerEvent::Duration(place(300));
            for event in [duration, PlayerEvent::Position(place(100)), PlayerEvent::Restarted] {
                let task = s.update(Message::Deck(0, PlayerMsg::Event(event)));
                settle(&mut s, task);
            }
            assert_eq!(seeks(&recorded), [wanted as f64], "{what}");
            assert_eq!(s.playback.position, place(wanted), "{what}");
            // The song plays from there and says so.
            stream_event(&mut s, PlayerEvent::Position(place(wanted + 1)));
            assert_eq!(s.playback.position, place(wanted + 1), "{what}");
        }
    }

    #[test]
    fn a_place_chosen_while_the_song_opens_outlives_the_retries() {
        for loading in [false, true] {
            let mut s = live_on_long_songs(3);
            heard_until(&mut s, 100);
            if !loading {
                resolved(&mut s);
            }
            let _ = s.update(Message::Seek(30.0));
            if loading {
                resolved(&mut s);
            }
            // The break was the first of three.
            for _ in 0..2 {
                fail(&mut s);
                assert_eq!(s.resume_at, Some((s.play_token, Duration::from_secs(30))), "{loading}");
                resolved(&mut s);
            }
            // A new start knows nothing of it.
            let _ = s.start_current();
            resolved(&mut s);
            assert_eq!(s.seek_open, None);
        }
    }

    // ---- paused or stopped while a stream opens ---------------------------------------------

    #[test]
    fn what_fails_after_a_pause_or_stop_does_not_start_the_music() {
        type Act = fn(&mut Listen);
        let quiet: [(&str, Act, u64); 4] = [
            ("pause", |s| drop(s.update(Message::TogglePlay)), 100),
            (
                "the pause key",
                |s| drop(s.update(Message::Hotkeys(super::super::hotkeys::HotkeysMsg::Pause))),
                100,
            ),
            ("stop", |s| drop(s.update(Message::Stop)), 0),
            ("the sleep timer", |s| drop(s.sleep_fire(None)), 100),
        ];
        for (what, act, place) in quiet {
            // On the first try, on a retry, and when only skipping it would be left.
            for tries in 0..4 {
                let mut s = live_on_long_songs(3);
                let song = title(&s);
                s.resume_from(Duration::from_secs(100));
                for _ in 0..tries {
                    resolved(&mut s);
                    fail(&mut s);
                }
                resolved(&mut s);
                act(&mut s);
                fail(&mut s);
                let place = Duration::from_secs(place);
                assert_eq!((title(&s), s.playback.playing), (song.clone(), false), "{what}, {tries}");
                assert_eq!(s.restored, Some(place), "{what}, {tries}");
                assert!(!s.is_loading() && s.keep_going().is_none() && messages(&s).len() <= 1);
                assert_eq!(press_play(&mut s), Some(place), "{what}, {tries}: Play tries it again");
                for _ in 0..3 {
                    fail(&mut s);
                }
                assert_eq!(title(&s), song, "{what}: with all its retries");
            }
        }
    }

    #[test]
    fn a_song_that_breaks_off_as_it_is_paused_waits() {
        let mut s = live_on_long_songs(3);
        let song = title(&s);
        heard_until(&mut s, 100);
        resolved(&mut s);
        let _ = s.update(Message::TogglePlay);
        stream_event(&mut s, PlayerEvent::Error(listen_player::NOTHING_TO_PLAY.into()));
        assert_eq!((title(&s), s.playback.playing), (song, false));
        assert_eq!(press_play(&mut s), Some(Duration::from_secs(100)));
    }

    #[test]
    fn a_dj_clip_that_fails_while_paused_leaves_the_next_song_waiting() {
        let mut s = live_on_long_songs(2);
        let next = s.queue.peek_next().map(|i| i.song.title.clone()).unwrap();
        resolved(&mut s);
        s.dj.brk = super::super::dj::Break::Airing { clip: "clip.wav".into() };
        let _ = s.update(Message::TogglePlay);
        fail(&mut s);
        resolved(&mut s);
        assert_eq!((title(&s), s.playback.playing, s.restored), (next, false, Some(Duration::ZERO)));
    }

    // ---- what mpv plays next --------------------------------------------------------------

    /// [`live_on_a_dead_server`] with the song loaded, and what mpv has after it: the song's id.
    fn loaded() -> (Listen, impl Fn() -> Option<String>) {
        let mut s = live_on_a_dead_server();
        s.config.settings.lyrics.sources.clear();
        s.paths = None;
        let (player, recorded) = listen_player::Player::recording();
        s.decks.set(0, Some(player));
        let current = Ok(listen_player::Track::url("/music/song.flac"));
        let task = s.update(Message::StreamsResolved { token: s.play_token, current, next: None });
        settle(&mut s, task);
        let next = move || {
            let (pos, list) = listen_player::mpv::recorded_playlist(&recorded.lock().unwrap());
            assert!(list.len() <= pos + 2, "one song after the playing one: {list:?}");
            let url = list.get(pos + 1)?;
            Some(url.split(['?', '&']).find_map(|p| p.strip_prefix("id=")).unwrap_or(url).to_string())
        };
        assert_eq!(next(), upcoming(&s, 1));
        (s, next)
    }

    /// The id of the song `n` places after the playing one.
    fn upcoming(s: &Listen, n: usize) -> Option<String> {
        s.queue.item_at(s.queue.len() - s.queue.upcoming() - 1 + n).map(|i| i.song.id.clone())
    }

    fn elsewhere(mut song: Song) -> Song {
        song.server_id = listen_core::model::ServerId("away".into());
        song
    }

    #[test]
    fn a_next_song_that_cannot_be_prepared_leaves_nothing_behind_the_playing_one() {
        let (mut s, next) = loaded();
        s.queue.enqueue_next(vec![elsewhere(demo::album_songs(1)[0].clone())]);
        let task = s.refresh_next();
        settle(&mut s, task);
        assert_eq!(next(), None, "mpv would play a song that is not next any more");
        // Repeat one, and off again.
        for expected in [upcoming(&s, 0), None] {
            s.queue.repeat = if expected.is_some() { Repeat::One } else { Repeat::Off };
            let task = s.refresh_next();
            settle(&mut s, task);
            assert_eq!(next(), expected);
        }
    }

    #[test]
    fn a_late_lookup_does_not_replace_the_song_that_is_next_by_now() {
        // The queue changed twice; the first lookup takes longer.
        let (mut s, next) = loaded();
        let late = s.refresh_next();
        s.queue.remove(s.queue.peek_next().unwrap().uid);
        let task = s.refresh_next();
        settle(&mut s, task);
        settle(&mut s, late);
        assert_eq!(next(), upcoming(&s, 1));
        // The song changed meanwhile.
        let late = s.refresh_next();
        let task = s.apply_player_event(PlayerEvent::Advanced);
        settle(&mut s, task);
        settle(&mut s, late);
        assert_ne!(next(), upcoming(&s, 0));
    }

    #[test]
    fn whatever_changes_the_queue_tells_mpv() {
        type Change = fn(&mut Listen) -> Task<Message>;
        let changes: [(&str, Change); 4] = [
            ("a DJ pick is not wanted any more", |s| {
                let songs = vec![s.queue.peek_next().unwrap().song.clone()];
                s.on_exclude(super::super::exclude::ExcludeMsg::Snooze(songs))
            }),
            ("the hidden songs of another device arrive", |s| {
                let mut theirs = s.exclusions.set.clone();
                theirs.snooze(&s.queue.peek_next().unwrap().song.clone(), listen_core::history::now_secs());
                s.on_exclude(super::super::exclude::ExcludeMsg::Synced(Ok(theirs)))
            }),
            ("the Auto-DJ adds songs behind the last one, with repeat on", |s| {
                let mut song = demo::album_songs(1)[0].clone();
                song.server_id = listen_core::model::ServerId("nd".into());
                while s.queue.upcoming() > 0 {
                    s.queue.remove(s.queue.peek_next().unwrap().uid);
                }
                s.queue.repeat = Repeat::All;
                s.autodj_queue(vec![(song, dj_why())], false)
            }),
            ("a song is removed while the AI DJ talks", |s| {
                s.dj.brk = super::super::dj::Break::Airing { clip: "/clip.wav".into() };
                s.queue.remove(s.queue.peek_next().unwrap().uid);
                s.refresh_next()
            }),
        ];
        for (what, change) in changes {
            let (mut s, next) = loaded();
            s.config.settings.history.dislike_not_interested = false;
            let playing = s.queue.current().unwrap().song.clone();
            let picks = demo::album_songs(0).into_iter().skip(2).map(|mut song| {
                song.server_id = playing.server_id.clone();
                (song, dj_why())
            });
            let picks = picks.collect();
            s.queue.set(vec![playing], 0);
            s.queue.add_picked(picks);
            let task = s.refresh_next();
            settle(&mut s, task);
            assert_eq!(next(), upcoming(&s, 1));
            let before = next();
            let task = change(&mut s);
            settle(&mut s, task);
            assert_ne!(next(), before, "{what}");
            assert_eq!(next(), upcoming(&s, 1), "{what}");
        }
    }

    fn dj_why() -> listen_core::queue::Why {
        listen_core::queue::Why::new(
            listen_core::queue::Picker::AutoDj,
            listen_core::queue::WhyCode::NewToYou,
        )
    }
}
