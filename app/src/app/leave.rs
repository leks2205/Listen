//! Leaving Listen: what every way out has in common (quitting, a relaunch, the Windows installer, and on
//! Linux the signals that end a program, for example when the desktop session closes).

use super::*;
use crate::shutdown::{Leave, QUIT_GRACE, watchdog};

/// How long leaving waits for the device that is cast to.
const CAST_GRACE: Duration = Duration::from_millis(1500);

/// Ends the event loop, as an event of its own: run together with the message that asks for it, the exit comes
/// just before the loop waits, and on Windows it then waits for one more event, which never comes once the
/// window is gone.
fn exit() -> Task<Message> {
    Task::future(tokio::task::yield_now()).then(|()| iced::exit())
}

impl Listen {
    /// Quits for good, with the players.
    pub(crate) fn quit(&mut self) -> Task<Message> {
        self.leave(QUIT_GRACE, Leave::WithChildren, "quit")
    }

    /// Saves everything, stops what would go on without Listen and leaves. The exit watchdog makes sure a
    /// shutdown that stalls cannot leave a frozen Listen (and its players) running.
    pub(super) fn leave(&mut self, grace: Duration, how: Leave, why: &'static str) -> Task<Message> {
        self.save_all();
        watchdog(grace, how, why);
        self.leave_others();
        exit()
    }

    /// Queue, position, window and volume; every other setting is written when it changes, here only
    /// when that failed.
    pub(super) fn save_all(&mut self) {
        self.save_queue_now();
        self.save_marks();
        self.save_window_state_now();
        self.save_volume();
    }

    /// A slider changes the volume many times a second, so it is written every few seconds. Also what
    /// could not be written when it changed.
    pub(super) fn save_volume(&self) {
        if self.volume_saved.get() != self.config.settings.playback.volume || self.config_unsaved.get() {
            self.save_config();
        }
    }

    /// Everything outside this process that would go on showing or playing a song of a Listen that is gone.
    #[doc(hidden)]
    pub fn leave_others(&mut self) {
        self.leave_tray();
        let cast = self.dlna_leave();
        self.leave_discord();
        if let Some(stopped) = cast {
            let _ = stopped.recv_timeout(CAST_GRACE);
        }
    }

    /// Clears the Discord status (bounded: the IPC is blocking).
    fn leave_discord(&self) {
        let discord = self.discord.clone();
        let (done, wait) = std::sync::mpsc::channel();
        let started = std::thread::Builder::new().name("discord-quit".into()).spawn(move || {
            discord.quit();
            let _ = done.send(());
        });
        if started.is_ok() {
            let _ = wait.recv_timeout(Duration::from_millis(800));
        }
    }

    /// Takes the icon out of the tray: Windows would show the icon of a Listen that is gone until the
    /// mouse passes over it.
    fn leave_tray(&mut self) {
        #[cfg(any(target_os = "linux", windows))]
        if let Some(tray) = self.tray.take() {
            tray.close();
        }
    }
}

/// Asked to end from outside: leaves like Quit.
#[cfg(unix)]
pub(super) fn signals() -> iced::Subscription<Message> {
    iced::Subscription::run(signal_stream).map(|()| {
        // From here on, so that a Listen that hangs still ends.
        watchdog(QUIT_GRACE + CAST_GRACE, Leave::WithChildren, "signal");
        Message::Sidebar(sidebar_state::SidebarMsg::Quit)
    })
}

#[cfg(unix)]
fn signal_stream() -> impl iced::futures::Stream<Item = ()> {
    use tokio::signal::unix::{SignalKind, signal};
    // `nohup` starts a program with the hang-up ignored: it stays so.
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let hangup = (!ignores_hangup(&status)).then(SignalKind::hangup);
    let kinds = [SignalKind::terminate(), SignalKind::interrupt()].into_iter().chain(hangup);
    iced::futures::stream::select_all(kinds.filter_map(|kind| {
        let mut signal = signal(kind).inspect_err(|e| tracing::warn!("no handler for {kind:?}: {e}")).ok()?;
        Some(iced::futures::stream::poll_fn(move |cx| signal.poll_recv(cx)))
    }))
}

/// `status`: `/proc/<pid>/status`, with the ignored signals as a bit mask (SIGHUP is the first).
#[cfg(unix)]
fn ignores_hangup(status: &str) -> bool {
    let mask = status.lines().find_map(|l| l.strip_prefix("SigIgn:"));
    mask.and_then(|m| u64::from_str_radix(m.trim(), 16).ok()).is_some_and(|m| m & 1 == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use listen_core::config::{Config, Paths};

    /// A Listen with its own settings folder.
    fn listen(name: &str) -> (Listen, Paths) {
        let dir = std::env::temp_dir().join(format!("listen-leave-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let paths = Paths {
            config_dir: dir.join("config"),
            cache_dir: dir.join("cache"),
            data_dir: dir.join("data"),
        };
        let (mut s, _) = Listen::boot(&crate::Args { ephemeral: true, ..crate::Args::default() });
        s.ephemeral = false;
        s.paths = Some(paths.clone());
        (s, paths)
    }

    /// A file that cannot be written for a while: the full disk, or no handles left.
    fn block(file: &std::path::Path) -> impl Fn() + use<> {
        std::fs::create_dir_all(file.join("inside")).unwrap();
        let file = file.to_path_buf();
        move || std::fs::remove_dir_all(&file).unwrap()
    }

    /// Nothing changes any more after the save that failed, not even a position.
    #[test]
    fn a_save_that_failed_is_tried_again() {
        let (mut s, paths) = listen("again");
        let free = [paths.config_file(), paths.queue_file()].map(|f| block(&f));
        let _ = s.update(Message::PlayDemoAlbum(0));
        s.config.settings.appearance.follow_desktop_theme =
            !s.config.settings.appearance.follow_desktop_theme;
        s.save_config();
        let _ = s.update(Message::SaveQueue);
        drop(s.queue_write.lock());
        std::thread::sleep(Duration::from_millis(200));
        free.iter().for_each(|f| f());
        let _ = s.update(Message::SaveQueue);
        for _ in 0..100 {
            if paths.queue_file().is_file() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let config = Config::load(&paths.config_file()).unwrap();
        assert_eq!(config.settings, s.config.settings);
        let queue = listen_core::queue::SavedQueue::load(&paths.queue_file()).expect("the queue is saved");
        assert_eq!(queue.queue.len(), s.queue.len());

        // Quitting right after the save that failed.
        std::fs::remove_file(paths.config_file()).unwrap();
        let free = block(&paths.config_file());
        s.config.settings.appearance.follow_desktop_theme =
            !s.config.settings.appearance.follow_desktop_theme;
        s.save_config();
        free();
        s.save_all();
        assert_eq!(Config::load(&paths.config_file()).unwrap().settings, s.config.settings);
        let _ = std::fs::remove_dir_all(paths.config_dir.parent().unwrap());
    }

    #[test]
    fn a_station_that_plays_does_not_move_the_saved_song() {
        use crate::playback::PlayerMsg;
        use listen_player::PlayerEvent;
        use std::time::Duration;
        let (mut s, paths) = listen("station");
        let _ = s.update(Message::PlayDemoAlbum(0));
        s.playback.position = Duration::from_secs(20);
        s.radio.stations = vec![listen_source::InternetRadio {
            id: "r".into(),
            name: "Radio".into(),
            stream_url: "http://radio.example/live".into(),
            home_page_url: None,
            image_id: None,
        }];
        let _ = s.update(Message::Radio(super::radio::RadioMsg::Play("r".into())));
        let clock = PlayerEvent::Position(Duration::from_secs(600));
        let _ = s.update(Message::Deck(0, PlayerMsg::Event(clock)));
        s.save_queue_now();
        let saved = listen_core::queue::SavedQueue::load(&paths.queue_file()).expect("the queue is saved");
        assert_eq!(saved.position_secs, 20.0);
        let _ = std::fs::remove_dir_all(paths.config_dir.parent().unwrap());
    }

    fn saved_volume(paths: &Paths) -> u8 {
        Config::load(&paths.config_file()).unwrap().settings.playback.volume
    }

    /// On Windows the loop does not look at an exit it gets just before it waits: with the window already
    /// gone nothing woke it up again, and only the watchdog ended Listen.
    #[tokio::test]
    async fn the_exit_reaches_the_loop_as_an_event() {
        use iced::futures::StreamExt;
        let mut actions = iced_runtime::task::into_stream(exit()).unwrap();
        let first = iced::futures::poll!(actions.next());
        assert!(first.is_pending(), "not run at once, together with the message");
        assert!(matches!(actions.next().await, Some(iced_runtime::Action::Exit)));
    }

    #[test]
    fn the_volume_survives_leaving() {
        let (mut s, paths) = listen("volume");
        let _ = s.update(Message::Volume(23.0));
        s.save_all();
        assert_eq!(saved_volume(&paths), 23);
        std::fs::remove_dir_all(paths.config_dir.parent().unwrap()).ok();
    }

    /// Someone may edit the file while Listen runs.
    #[test]
    fn leaving_with_nothing_unsaved_leaves_the_settings_file_alone() {
        let (mut s, paths) = listen("untouched");
        let _ = s.update(Message::Volume(23.0));
        let _ = s.update(Message::SaveQueue);
        std::fs::write(paths.config_file(), "# by hand").unwrap();
        s.save_all();
        assert_eq!(std::fs::read_to_string(paths.config_file()).unwrap(), "# by hand");
        std::fs::remove_dir_all(paths.config_dir.parent().unwrap()).ok();
    }

    /// Another setting takes the volume of that moment to the file.
    #[test]
    fn a_volume_turned_back_after_another_save_is_written() {
        let (mut s, paths) = listen("back");
        let before = s.config.settings.playback.volume;
        let _ = s.update(Message::Volume(31.0));
        s.save_config();
        let _ = s.update(Message::Volume(f32::from(before)));
        s.save_all();
        assert_eq!(saved_volume(&paths), before);
        std::fs::remove_dir_all(paths.config_dir.parent().unwrap()).ok();
    }

    #[test]
    fn a_changed_volume_is_written_while_listen_runs() {
        let (mut s, paths) = listen("tick");
        let _ = s.update(Message::SaveQueue);
        assert!(!paths.config_file().exists(), "nothing changed, nothing written");
        let _ = s.update(Message::Volume(31.0));
        let _ = s.update(Message::SaveQueue);
        assert_eq!(saved_volume(&paths), 31);
        std::fs::remove_dir_all(paths.config_dir.parent().unwrap()).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_signal_reaches_the_app() {
        use iced::futures::StreamExt;
        // A hang-up that is ignored (tests run with `nohup`) stays so.
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let hangup = (!ignores_hangup(&status)).then_some("-HUP");
        let mut signals = signal_stream();
        for name in ["-TERM", "-INT"].into_iter().chain(hangup) {
            let sent =
                std::process::Command::new("kill").args([name, &std::process::id().to_string()]).status();
            assert!(sent.unwrap().success());
            let got = tokio::time::timeout(Duration::from_secs(60), signals.next()).await;
            assert_eq!(got.expect("in time"), Some(()), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn nohup_keeps_the_hang_up_ignored() {
        assert!(ignores_hangup("Name:\tlisten\nSigIgn:\t0000000000001001\n"));
        assert!(!ignores_hangup("Name:\tlisten\nSigIgn:\t0000000000001000\n"));
        assert!(!ignores_hangup(""));
    }
}
