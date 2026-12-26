//! Play and Add on something that is fetched first (an album, a playlist, a radio): what the user did last
//! counts, however long an answer takes.
//!
//! - A later Play, Pause, Stop or Clear calls an earlier Play off; its answer, and its error, are dropped.
//! - Added songs are never lost, only a Clear or a Play asked for after them calls them off. They wait for a
//!   Play asked for before them, which replaces the queue, and for the answer to "Replace the queue?".
//!   After a Pause or Stop they start nothing.

use super::menu::{MenuAction, MenuMsg};
use super::overlay::{Confirm, Modal};
use super::queue_ui::QueueMsg;
use super::*;

#[derive(Default)]
pub(super) struct Asks {
    /// The number of the last thing the user did.
    last: u64,
    /// The number of the answer being handled.
    now: Option<u64>,
    /// The last Play, Pause, Stop or Clear.
    player: u64,
    /// The last Play or Clear that changed the queue.
    queue: u64,
    /// The Play still on its way.
    coming: Option<u64>,
    /// The Play that asks whether it may replace the queue.
    question: Option<u64>,
    /// Added songs that wait for one of the two.
    held: Vec<(u64, Message)>,
}

/// What an answer does once it is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    Play,
    Add,
}

impl MenuAction {
    /// How the action concerns the player's queue; `None` for all others (Download, Add to playlist, …).
    pub(super) fn ask(&self) -> Option<Ask> {
        match self {
            MenuAction::StartRadio => Some(Ask::Play),
            MenuAction::PlayNext
            | MenuAction::AddToQueue
            | MenuAction::PlayNextShuffled
            | MenuAction::AddToQueueShuffled
            | MenuAction::InsertBefore(_) => Some(Ask::Add),
            a => a.queues_songs().then_some(Ask::Play),
        }
    }
}

impl Asks {
    /// The number of what happens now; what an answer does belongs to the time it was asked for.
    pub(super) fn number(&mut self) -> u64 {
        self.now.unwrap_or_else(|| {
            self.last += 1;
            self.last
        })
    }

    /// The user chose what plays, paused or stopped: a Play still on its way is called off.
    pub(super) fn player(&mut self) -> u64 {
        self.player = self.number();
        self.coming = None;
        self.player
    }

    /// The queue was replaced or cleared.
    pub(super) fn queue_replaced(&mut self) {
        self.queue = self.player();
    }

    /// A Play is on its way.
    pub(super) fn play_coming(&self) -> bool {
        self.coming.is_some()
    }

    /// The queue may be about to go: songs added now have to wait.
    fn queue_may_go(&self) -> bool {
        self.coming.is_some() || self.question.is_some()
    }

    /// Whether what was asked for as `number` was called off since.
    pub(super) fn called_off(&self, ask: Ask, number: u64) -> bool {
        number
            < match ask {
                Ask::Play => self.player,
                Ask::Add => self.queue,
            }
    }

    /// The songs being added were asked for before the user paused, stopped or chose something else to play.
    pub(super) fn start_nothing(&self) -> bool {
        self.now.is_some_and(|n| self.called_off(Ask::Play, n))
    }
}

impl Listen {
    /// Nothing plays and nothing on its way may start: neither a song that waits for its server nor a Play,
    /// nor what a DJ adds to a queue that ended.
    pub(super) fn stay_quiet(&mut self) {
        self.waiting = None;
        self.playback.idle = false;
        self.dj_not_stalled();
        self.asks.player();
    }

    /// The answer of `task` plays or adds songs: it does so unless it was called off meanwhile.
    pub(super) fn asked(&mut self, ask: Ask, task: Task<Message>) -> Task<Message> {
        let number = match ask {
            Ask::Play => self.asks.player(),
            Ask::Add => self.asks.number(),
        };
        if ask == Ask::Play {
            self.asks.coming = Some(number);
        }
        task.map(move |m| Message::Asked(ask, number, Box::new(m)))
    }

    /// [`Self::asked`] for a menu action, which may have nothing to do with the player.
    pub(super) fn asked_by(&mut self, action: &MenuAction, task: Task<Message>) -> Task<Message> {
        match action.ask() {
            Some(ask) => self.asked(ask, task),
            None => task,
        }
    }

    pub(super) fn on_answer(&mut self, ask: Ask, number: u64, message: Message) -> Task<Message> {
        if self.asks.called_off(ask, number) {
            tracing::info!("dropped a late answer: something else was chosen since");
            return Task::none();
        }
        if self.asks.coming == Some(number) {
            self.asks.coming = None;
        }
        if ask == Ask::Add && self.asks.queue_may_go() {
            self.asks.held.push((number, message));
            return Task::none();
        }
        self.asks.now = Some(number);
        let task = self.handle(message);
        self.asks.now = None;
        task
    }

    /// Asks before a Play replaces the queue. An earlier Play is called off already: this one was chosen last.
    pub(super) fn ask_to_replace(&mut self, replace: QueueMsg) -> Task<Message> {
        self.asks.question = Some(self.asks.player());
        let text = "Playing this replaces the songs in your queue.";
        let confirm = Confirm::new("Replace the queue?", text, Message::Queue(replace));
        self.confirm(confirm.labels("Replace", "Cancel"));
        Task::none()
    }

    /// "Replace" was chosen: `play` replaces the queue. Songs added since the question came up follow it.
    pub(super) fn replace_confirmed(
        &mut self,
        play: impl FnOnce(&mut Self) -> Task<Message>,
    ) -> Task<Message> {
        let asked = self.asks.question.take().map_or(u64::MAX, |n| n.max(self.asks.queue));
        let task = self.without_queue_confirm(play);
        self.asks.queue = self.asks.queue.min(asked);
        task
    }

    /// Adding `songs` right now would lose them to a Play still on its way: they are added after it.
    pub(super) fn add_after_play(&mut self, action: &MenuAction, songs: &[Song]) -> bool {
        let waits = action.ask() == Some(Ask::Add) && self.asks.queue_may_go();
        if waits {
            let number = self.asks.number();
            let add = MenuMsg::Songs(action.clone(), Ok(songs.to_vec()));
            self.asks.held.push((number, Message::Menu(add)));
        }
        waits
    }

    /// Adds the songs that waited for a Play, once it is there or called off.
    pub(super) fn asks_settle(&mut self) -> Task<Message> {
        if !matches!(self.overlay.modal, Some(Modal::Confirm(_))) {
            self.asks.question = None; // cancelled
        }
        if self.asks.queue_may_go() || self.asks.held.is_empty() {
            return Task::none();
        }
        let held = std::mem::take(&mut self.asks.held);
        Task::batch(held.into_iter().map(|(n, m)| self.on_answer(Ask::Add, n, m)).collect::<Vec<_>>())
    }
}

#[cfg(test)]
mod tests {
    use super::super::menu::MenuTarget;
    use super::super::overlay::OverlayMsg;
    use super::super::test_server::{connected, notices, playlist, run, song};
    use super::*;

    /// The song "old" plays; the lists "a" and "b" are on the server.
    fn playing() -> Listen {
        let (mut s, server) = connected(&[]);
        for (name, songs) in [("a", ["a1", "a2"]), ("b", ["b1", "b2"])] {
            server.playlists.lock().unwrap().push((playlist(name), songs.map(song).to_vec()));
        }
        s.demo = true; // no mpv, playback is simulated
        let task = s.play_songs(vec![song("old")], 0);
        run(&mut s, task);
        s
    }

    /// The menu's `action` on a list whose songs are fetched first.
    fn choose(s: &mut Listen, action: MenuAction, list: &str) -> Task<Message> {
        s.apply_to_target(action, MenuTarget::Playlists(vec![playlist(list)]))
    }

    fn queue(s: &Listen) -> Vec<&str> {
        s.queue.iter().map(|i| i.song.id.as_str()).collect()
    }

    #[test]
    fn the_play_chosen_last_wins_however_long_the_first_takes() {
        type Play = fn(&mut Listen, &str) -> Task<Message>;
        let ways: [(&str, Play); 3] = [
            ("the menu", |s, list| choose(s, MenuAction::Play, list)),
            ("the album card", |s, list| s.update(Message::PlayAlbum(list.into()))),
            ("a phone", |s, list| {
                let fetch =
                    std::future::ready(Ok(vec![song(&format!("{list}1")), song(&format!("{list}2"))]));
                s.remote_fetch(fetch, "now".into(), None)
            }),
        ];
        for (name, play) in ways {
            let mut s = playing();
            let first = play(&mut s, "a");
            let second = play(&mut s, "b");
            run(&mut s, second);
            assert_eq!(queue(&s), ["b1", "b2"], "{name}");
            run(&mut s, first);
            assert_eq!(queue(&s), ["b1", "b2"], "{name}: the first answer came last");
            assert!(s.playback.playing);
            // The first alone still plays, also after one that was called off.
            let again = play(&mut s, "a");
            run(&mut s, again);
            assert_eq!(queue(&s), ["a1", "a2"], "{name}");
        }
    }

    #[test]
    fn a_song_chosen_while_an_album_is_fetched_stays() {
        let mut s = playing();
        let slow = choose(&mut s, MenuAction::Play, "a");
        let click = s.play_picked(vec![song("click")], 0);
        run(&mut s, click);
        run(&mut s, slow);
        assert_eq!(queue(&s), ["click"]);
        // The same with a row of the queue.
        let slow = choose(&mut s, MenuAction::Play, "a");
        let uid = s.queue.current().unwrap().uid;
        let row = s.update(Message::PlayQueueItem(uid));
        run(&mut s, row);
        run(&mut s, slow);
        assert_eq!(queue(&s), ["click"]);
    }

    #[test]
    fn pause_stop_and_clear_call_a_play_off() {
        type Act = fn(&mut Listen) -> Task<Message>;
        let acts: [(&str, Act, &[&str]); 4] = [
            ("pause", |s| s.update(Message::TogglePlay), &["old"]),
            ("the pause key", |s| s.update(Message::Hotkeys(super::hotkeys::HotkeysMsg::Pause)), &["old"]),
            ("stop", |s| s.update(Message::Stop), &["old"]),
            ("clear", |s| s.update(Message::Queue(QueueMsg::ClearConfirmed)), &[]),
        ];
        for (name, act, left) in acts {
            let mut s = playing();
            let slow = choose(&mut s, MenuAction::Play, "a");
            let task = act(&mut s);
            run(&mut s, task);
            run(&mut s, slow);
            assert_eq!((queue(&s), s.playback.playing), (left.to_vec(), false), "{name}");
        }
        // Skipping a song meanwhile does not: the list chosen is still wanted. Nor does Play after Pause.
        let mut s = playing();
        let _ = s.update(Message::TogglePlay);
        let slow = choose(&mut s, MenuAction::Play, "a");
        let _ = s.update(Message::TogglePlay);
        let _ = s.update(Message::Next);
        run(&mut s, slow);
        assert_eq!((queue(&s), s.playback.playing), (vec!["a1", "a2"], true));
    }

    #[test]
    fn added_songs_are_not_lost() {
        let mut s = playing();
        // Two at once: both, in the order they arrive.
        let a = choose(&mut s, MenuAction::AddToQueue, "a");
        let b = choose(&mut s, MenuAction::AddToQueue, "b");
        run(&mut s, b);
        run(&mut s, a);
        assert_eq!(queue(&s), ["old", "b1", "b2", "a1", "a2"]);
        // Added before the queue was cleared: cleared too. Added after it: there.
        let before = choose(&mut s, MenuAction::AddToQueue, "a");
        let _ = s.update(Message::Queue(QueueMsg::ClearConfirmed));
        let after = choose(&mut s, MenuAction::AddToQueue, "b");
        run(&mut s, after);
        run(&mut s, before);
        assert_eq!((queue(&s), s.playback.playing), (vec!["b1", "b2"], true));
        // Pause and Stop do not take it back.
        for act in [Message::TogglePlay, Message::Stop] {
            let mut s = playing();
            let add = choose(&mut s, MenuAction::AddToQueue, "a");
            let _ = s.update(act);
            run(&mut s, add);
            assert_eq!((queue(&s), s.playback.playing), (vec!["old", "a1", "a2"], false));
        }
    }

    #[test]
    fn songs_added_after_a_play_that_is_still_coming_follow_it() {
        // Fetched or there already, before or after the Play's answer.
        for early in [false, true] {
            let mut s = playing();
            let play = choose(&mut s, MenuAction::Play, "a");
            let add = choose(&mut s, MenuAction::AddToQueue, "b");
            let next = s.apply_to_songs(MenuAction::PlayNext, vec![song("next")]);
            run(&mut s, next);
            assert_eq!(queue(&s), ["old"], "nothing is added to the queue that goes");
            let (one, two) = if early { (add, play) } else { (play, add) };
            run(&mut s, one);
            run(&mut s, two);
            let mut order: Vec<_> = (0..s.queue.len()).map(|p| s.queue.item_at(p).unwrap()).collect();
            assert_eq!(order.remove(0).song.id, "a1", "the list chosen plays");
            assert_eq!(order.remove(0).song.id, "next");
            assert_eq!(order.iter().map(|i| i.song.id.as_str()).collect::<Vec<_>>(), ["b1", "b2", "a2"]);
        }
        // The Play is called off or fails: they are added to the queue there is.
        let mut s = playing();
        let play = choose(&mut s, MenuAction::Play, "a");
        let add = choose(&mut s, MenuAction::AddToQueue, "b");
        run(&mut s, add);
        let _ = s.update(Message::Stop);
        run(&mut s, play);
        assert_eq!((queue(&s), s.playback.playing), (vec!["old", "b1", "b2"], false));
        let play = choose(&mut s, MenuAction::Play, "gone");
        let add = choose(&mut s, MenuAction::AddToQueue, "a");
        run(&mut s, add);
        run(&mut s, play);
        assert_eq!(queue(&s), ["old", "b1", "b2", "a1", "a2"]);
        assert_eq!(notices(&s).iter().filter(|n| n.contains("not found")).count(), 1, "{:?}", notices(&s));
    }

    #[test]
    fn songs_added_around_the_question_about_the_queue_are_not_lost() {
        // Added songs play before the rest of a list.
        let added = ["early", "b1", "b2", "late"];
        for (answer, first, rest) in
            [(OverlayMsg::Confirmed, "a1", &["a2"][..]), (OverlayMsg::CloseModal, "old", &[])]
        {
            let mut s = playing();
            s.config.settings.queue.confirm_queue_changes = true;
            let play = choose(&mut s, MenuAction::Play, "a");
            let add = choose(&mut s, MenuAction::AddToQueue, "b");
            let early = s.apply_to_songs(MenuAction::AddToQueue, vec![song("early")]);
            run(&mut s, early);
            run(&mut s, play);
            assert!(s.overlay.modal.is_some(), "it asks");
            // While the question is open, too: the fetched ones, a phone's.
            run(&mut s, add);
            let late = s.apply_to_songs(MenuAction::AddToQueue, vec![song("late")]);
            run(&mut s, late);
            let task = s.update(Message::Overlay(answer));
            run(&mut s, task);
            assert_eq!(queue(&s), [&[first], &added[..], rest].concat());
            assert!(s.playback.playing);
            // Later ones go in at once.
            let more = s.apply_to_songs(MenuAction::AddToQueue, vec![song("more")]);
            run(&mut s, more);
            assert_eq!(queue(&s), [&[first], &added[..], &["more"], rest].concat());
        }
    }

    #[test]
    fn songs_added_before_a_stop_start_nothing() {
        let mut s = playing();
        let _ = s.update(Message::Queue(QueueMsg::ClearConfirmed));
        let add = choose(&mut s, MenuAction::AddToQueue, "a");
        let _ = s.update(Message::Stop);
        run(&mut s, add);
        assert_eq!((queue(&s), s.playback.playing), (vec!["a1", "a2"], false));
        let play = s.update(Message::TogglePlay);
        run(&mut s, play);
        assert_eq!(s.queue.current().map(|i| i.song.id.as_str()), Some("a1"));
        assert!(s.playback.playing);
    }

    #[test]
    fn what_has_nothing_to_do_with_the_player_is_never_called_off() {
        for action in
            [MenuAction::Download, MenuAction::SaveFile, MenuAction::AddToPlaylist("p".into(), "p".into())]
        {
            assert_eq!(action.ask(), None, "{action:?}");
        }
    }
}
