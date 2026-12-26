//! The main window: saved size/place, hiding to the tray, the title text and
//! the sleep inhibitor.

use super::*;
#[cfg(any(not(windows), test))]
use listen_core::settings::Rect;
use listen_core::settings::{Restored, WindowState};

/// Messages of the window-state tracking.
#[derive(Debug, Clone)]
pub enum WindowStateMsg {
    /// Asked after a resize or move: the window's mode right now.
    Probe { maximized: bool, fullscreen: bool, minimized: bool },
    /// The debounce timer of that generation ran out (each resize or move starts a new generation;
    /// only the newest one saves).
    Flush(u64),
}

/// A change on the Window tab.
#[derive(Debug, Clone)]
pub enum WindowSetting {
    BarStyle(listen_core::settings::WindowBarStyle),
    TrackInfo(bool),
    MinimizeToTray(bool),
    StartMinimized(bool),
    PreventDisplaySleep(bool),
    PreventSystemSleep(bool),
}

/// What is known about the main window's geometry, without the zoom of the interface.
#[derive(Debug, Default)]
pub struct WinTrack {
    last_size: Option<iced::Size>,
    last_pos: Option<iced::Point>,
    /// Geometry of the normal window (not maximized, not fullscreen).
    normal_size: Option<iced::Size>,
    normal_pos: Option<iced::Point>,
    maximized: bool,
    fullscreen: bool,
    generation: u64,
    /// Opens the next window with this (set on start and after hiding).
    initial: Option<Restored>,
}

const MIN_SIZE: (f32, f32) = (480.0, 120.0);
const DEBOUNCE: Duration = Duration::from_millis(600);

/// Winit (0.29+) opens a Wayland window whenever `WAYLAND_DISPLAY` is set and not empty (it no longer
/// reads `WINIT_UNIX_BACKEND`); Wayland clients can neither read nor set their position.
pub fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
}

/// `xrandr --listmonitors` lines such as ` 0: +*DP-1 2560/597x1440/336+1920+0  DP-1`.
#[cfg(any(not(windows), test))]
pub fn parse_monitors(output: &str) -> Vec<Rect> {
    output
        .lines()
        .filter_map(|line| {
            let geometry = line.split_whitespace().find(|w| w.contains('x') && w.contains('+'))?;
            let (size, rest) = geometry.split_once('+')?;
            let (x, y) = rest.split_once('+')?;
            let (w, h) = size.split_once('x')?;
            let px = |s: &str| s.split('/').next()?.parse::<f32>().ok();
            Some(Rect::new(x.parse().ok()?, y.parse().ok()?, px(w)?, px(h)?))
        })
        .collect()
}

/// The displays (X11; Wayland places nothing, Windows has `displays_win`).
#[cfg(not(windows))]
fn displays() -> Vec<Rect> {
    std::process::Command::new("xrandr")
        .arg("--listmonitors")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_monitors(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

/// Feishin's window title: "Paused (3 / 40) Song — Artist — Listen", plus
/// "(Private mode)". With track info off it is just the app name. No `position`: a station.
pub fn format_title(
    track: Option<(&str, &str)>,
    position: Option<(usize, usize)>,
    playing: bool,
    info: bool,
    private: bool,
) -> String {
    let suffix = if private { format!(" ({})", crate::i18n::tr("Private mode")) } else { String::new() };
    let Some((title, artist)) = track.filter(|_| info) else { return format!("Listen{suffix}") };
    let paused = if playing { String::new() } else { format!("{} ", crate::i18n::tr("Paused")) };
    let artist = if artist.is_empty() { String::new() } else { format!(" — {artist}") };
    let position = position.map(|(n, of)| format!("({n} / {of}) ")).unwrap_or_default();
    format!("{paused}{position}{title}{artist} — Listen{suffix}")
}

/// What a new main window is asked once it is open. On Windows it is also put exactly where it belongs: it
/// can first appear on another monitor than the primary one, whose scale then turned the position into another.
pub(super) fn opened(id: window::Id, open: Restored) -> Task<Message> {
    #[cfg(windows)]
    let place = match open.position {
        Some((x, y)) if !open.maximized && !open.fullscreen => window::scale_factor(id).then(move |scale| {
            let to = crate::displays_win::primary_scale() / scale;
            window::move_to(id, iced::Point::new(x * to, y * to))
        }),
        _ => Task::none(),
    };
    #[cfg(not(windows))]
    let place = {
        let _ = open;
        Task::none()
    };
    Task::batch([
        window::scale_factor(id).map(Message::ScaleFactor),
        window::size(id).map(Message::WindowResized),
        place,
    ])
}

impl WinTrack {
    /// A new window follows: what the last one reported (minimised on Windows: -32000) says nothing about it.
    pub(super) fn forget_reported(&mut self) {
        self.last_size = None;
        self.last_pos = None;
    }
}

impl Listen {
    /// Reads the saved window state at start (not for demos, tests and
    /// explicit `--size`) and applies it to the first window.
    pub(super) fn win_restore(&mut self, args: &Args) {
        if self.demo || self.ephemeral || args.screenshot.is_some() || args.size.is_some() {
            return;
        }
        let Some(saved) = self.config.settings.window.state else { return };
        let zoom = self.zoom();
        #[cfg(windows)]
        let restored = crate::displays_win::restore(&saved, &crate::displays_win::monitors(), MIN_SIZE, zoom);
        #[cfg(not(windows))]
        let restored = {
            let wayland = is_wayland();
            // Displays also for a never-placed window: restore fits its size to one.
            let displays = if wayland { Vec::new() } else { displays() };
            saved.restore_scaled(&displays, MIN_SIZE, !wayland, 1.0, 1.0, zoom)
        };
        self.window_size = iced::Size::new(restored.size.0, restored.size.1);
        self.win.normal_size = Some(self.window_size * zoom);
        self.win.normal_pos = restored.position.map(|(x, y)| iced::Point::new(x, y));
        self.win.maximized = restored.maximized;
        self.win.fullscreen = restored.fullscreen;
        self.win.initial = Some(restored);
    }

    /// How the next window opens: the state of the last one.
    pub(super) fn win_open_state(&self) -> Restored {
        // iced takes a size in the interface's pixels, but a place without the zoom.
        let size = self.win.normal_size.map_or(self.window_size, |size| size / self.zoom());
        Restored {
            size: (size.width, size.height),
            position: self.win.normal_pos.map(|p| (p.x, p.y)),
            maximized: self.win.maximized,
            fullscreen: self.win.fullscreen,
        }
    }

    fn zoom(&self) -> f32 {
        self.config.settings.appearance.scale_factor()
    }

    /// Whether the window reports the size of a minimised one (Windows).
    pub(super) fn is_iconic(&self, size: iced::Size) -> bool {
        let size = size * self.zoom();
        WindowState::is_iconic(size.width, size.height)
    }

    /// A resize or move of the main window: ask for its mode and start the
    /// save timer (each change restarts it).
    pub(super) fn win_event(&mut self, id: window::Id, event: &window::Event) -> Task<Message> {
        match event {
            // The size of a minimised window on Windows; not one to keep.
            window::Event::Resized(size) if self.is_iconic(*size) => {}
            // Reported divided by the zoom.
            window::Event::Resized(size) => self.win.last_size = Some(*size * self.zoom()),
            window::Event::Moved(p) => {
                self.win.last_pos = Some(iced::Point::new(p.x * self.zoom(), p.y * self.zoom()));
            }
            _ => return Task::none(),
        }
        if self.ephemeral {
            return Task::none();
        }
        self.win.generation += 1;
        let generation = self.win.generation;
        let probe = window::is_maximized(id).then(move |maximized| {
            window::mode(id).then(move |mode| {
                window::is_minimized(id).map(move |minimized| {
                    Message::WindowState(WindowStateMsg::Probe {
                        maximized,
                        fullscreen: mode == window::Mode::Fullscreen,
                        minimized: minimized.unwrap_or(false),
                    })
                })
            })
        });
        let timer = Task::future(async move {
            tokio::time::sleep(DEBOUNCE).await;
            Message::WindowState(WindowStateMsg::Flush(generation))
        });
        Task::batch([probe, timer])
    }

    /// Test hook: the generation of the newest debounce timer (what its `Flush` carries).
    #[doc(hidden)]
    pub fn window_generation_for_test(&self) -> u64 {
        self.win.generation
    }

    pub(super) fn on_window_state(&mut self, msg: WindowStateMsg) -> Task<Message> {
        match msg {
            // A minimised window has no place, size or mode of its own (Windows moves it to -32000 and
            // drops the maximised flag): keep what it had, so it comes back like that.
            WindowStateMsg::Probe { minimized: true, .. } => return self.handle(Message::Minimized(true)),
            WindowStateMsg::Probe { maximized, fullscreen, .. } => {
                self.minimized = false;
                self.win.maximized = maximized;
                self.win.fullscreen = fullscreen;
                if !maximized && !fullscreen {
                    self.win.normal_size = self.win.last_size.or(self.win.normal_size);
                    // Windows: in the primary monitor's logical pixels (`displays_win`).
                    #[cfg(windows)]
                    let scale = self.scale_factor / crate::displays_win::primary_scale();
                    #[cfg(not(windows))]
                    let scale = 1.0;
                    let at = self.win.last_pos.map(|p| iced::Point::new(p.x * scale, p.y * scale));
                    self.win.normal_pos = at.or(self.win.normal_pos);
                }
            }
            WindowStateMsg::Flush(generation) => {
                if generation == self.win.generation {
                    self.save_window_state_now();
                }
            }
        }
        Task::none()
    }

    /// Writes the window state to the config when it changed.
    pub(super) fn save_window_state_now(&mut self) {
        if self.ephemeral || self.win.normal_size.is_none() && self.win.last_size.is_none() {
            return;
        }
        let open = self.win_open_state();
        let state = WindowState {
            width: open.size.0,
            height: open.size.1,
            x: open.position.map(|p| p.0),
            y: open.position.map(|p| p.1),
            maximized: open.maximized,
            fullscreen: open.fullscreen,
        };
        if self.config.settings.window.state != Some(state) {
            self.config.settings.window.state = Some(state);
            self.save_config();
        }
    }

    /// Closes the main window but keeps running in the tray; only when the tray icon exists.
    /// Wayland can't hide or un-minimize a window, so this closes it and
    /// [`Listen::reveal_main_window`] opens a new one.
    pub(super) fn hide_to_tray(&mut self) -> Option<Task<Message>> {
        #[cfg(any(target_os = "linux", windows))]
        self.tray.as_ref()?;
        #[cfg(not(any(target_os = "linux", windows)))]
        if true {
            return None;
        }
        let id = self.main_window.take()?;
        self.save_window_state_now();
        self.hidden = true;
        self.minimized = false;
        Some(window::close(id))
    }

    /// Applies a Window-tab change and saves it.
    pub(super) fn window_setting(&mut self, change: WindowSetting) -> Task<Message> {
        let w = &mut self.config.settings.window;
        let mut task = Task::none();
        match change {
            WindowSetting::BarStyle(style) => {
                let was_custom = w.custom_title_bar;
                w.set_bar_style(style);
                // Switching between the custom bar and the native frame takes effect now.
                if was_custom != w.custom_title_bar
                    && let Some(id) = self.main_window
                {
                    task = window::toggle_decorations(id);
                }
            }
            WindowSetting::TrackInfo(v) => w.title_bar_track_info = v,
            WindowSetting::MinimizeToTray(v) => w.minimize_to_tray = v,
            WindowSetting::StartMinimized(v) => w.start_minimized = v,
            WindowSetting::PreventDisplaySleep(v) => w.prevent_display_sleep = v,
            WindowSetting::PreventSystemSleep(v) => w.prevent_system_sleep = v,
        }
        self.save_config();
        task
    }

    /// Whether minimizing should hide to the tray.
    pub(super) fn minimize_to_tray(&self) -> bool {
        let w = &self.config.settings.window;
        w.minimize_to_tray && w.tray
    }

    /// Keeps the sleep inhibitor in step with playback and settings.
    pub(super) fn sync_inhibit(&mut self) {
        let w = &self.config.settings.window;
        let playing = self.playback.playing && (self.radio_active() || self.queue.current().is_some());
        let level = crate::inhibit::Level::wanted(playing, w.prevent_display_sleep, w.prevent_system_sleep);
        self.inhibitor.set(level);
    }

    /// The window title (also the custom bar's text).
    pub fn title(&self) -> String {
        let station = self.station_line();
        let position = self.queue.current_position().filter(|_| station.is_none());
        let line =
            station.or_else(|| self.queue.current().map(|i| (i.song.title.clone(), i.song.artist_line())));
        format_title(
            line.as_ref().map(|(title, artist)| (title.as_str(), artist.as_str())),
            position.map(|p| (p + 1, self.queue.len())),
            self.playback.playing,
            self.config.settings.window.title_bar_track_info,
            self.history_view.private,
        )
    }

    /// Something asked the running instance to come forward.
    pub(super) fn on_single_instance(&mut self, forward: crate::single_instance::Forward) -> Task<Message> {
        use crate::single_instance::Forward;
        let reveal = self.reveal_main_window();
        match forward {
            Forward::Show => reveal,
            Forward::Route(name) => match parse_route(&name) {
                Some(route) => Task::batch([reveal, self.navigate(route)]),
                None => reveal,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_formats_like_feishin() {
        let t = |track, playing, info, private| format_title(track, Some((3, 40)), playing, info, private);
        assert_eq!(t(Some(("Song", "Artist")), true, true, false), "(3 / 40) Song — Artist — Listen");
        assert_eq!(t(Some(("Song", "Artist")), false, true, false), "Paused (3 / 40) Song — Artist — Listen");
        assert_eq!(t(Some(("Song", "")), true, true, false), "(3 / 40) Song — Listen");
        assert_eq!(t(None, true, true, false), "Listen");
        assert_eq!(t(Some(("Song", "Artist")), true, false, false), "Listen");
        assert_eq!(
            t(Some(("Song", "Artist")), true, true, true),
            "(3 / 40) Song — Artist — Listen (Private mode)"
        );
        assert_eq!(t(None, false, true, true), "Listen (Private mode)");
    }

    #[test]
    fn during_a_station_the_title_names_the_station() {
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ephemeral: true, ..crate::Args::default() });
        s.queue.set(crate::demo::album_songs(0), 0);
        s.playback.playing = true;
        let song = s.title();
        assert!(song.starts_with("(1 / "), "{song}");
        s.radio.active = Some(crate::app::radio::ActiveStation {
            station: listen_source::InternetRadio {
                id: "r".into(),
                name: "Radio".into(),
                stream_url: "http://radio.example/live".into(),
                home_page_url: None,
                image_id: None,
            },
            title: None,
        });
        assert_eq!(s.title(), "Radio — Listen");
        s.radio.active.as_mut().unwrap().title = Some("Artist - Song".into());
        assert_eq!(s.title(), "Artist - Song — Radio — Listen");
        s.playback.playing = false;
        assert_eq!(s.title(), "Paused Artist - Song — Radio — Listen");
        // It keeps the computer awake like a song does, also with an empty queue.
        s.queue.clear();
        s.playback.playing = true;
        s.config.settings.window.prevent_system_sleep = true;
        s.sync_inhibit();
        assert_eq!(s.inhibitor.level(), crate::inhibit::Level::System);
        s.radio.active = None;
        s.playback.playing = false;
        assert_eq!(s.title(), "Listen");
    }

    /// Windows reports a minimised window as a 160x28 strip at -32000 and no longer maximised.
    #[test]
    fn a_minimised_window_keeps_its_size_place_and_mode() {
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ephemeral: true, ..crate::Args::default() });
        let id = s.main_window.expect("main window");
        let resized = |w, h| Message::WindowEvent(id, window::Event::Resized(iced::Size::new(w, h)));
        let moved = |x, y| Message::WindowEvent(id, window::Event::Moved(iced::Point::new(x, y)));
        let probe = |maximized, minimized| {
            Message::WindowState(WindowStateMsg::Probe { maximized, fullscreen: false, minimized })
        };
        for m in [resized(1234.0, 777.0), moved(50.0, 60.0), probe(false, false)] {
            let _ = s.update(m);
        }
        for m in [resized(2560.0, 1400.0), probe(true, false)] {
            let _ = s.update(m);
        }
        let open = s.win_open_state();
        assert_eq!((open.size, open.position, open.maximized), ((1234.0, 777.0), Some((50.0, 60.0)), true));
        for m in [moved(-32000.0, -32000.0), resized(0.0, 0.0), resized(160.0, 28.0), probe(false, true)] {
            let _ = s.update(m);
        }
        assert_eq!(s.win_open_state(), open);
        assert_eq!(s.window_size, iced::Size::new(2560.0, 1400.0), "the page keeps its layout");
    }

    /// iced reports places and sizes divided by the zoom, but opens windows at places that are not.
    #[test]
    fn the_zoom_does_not_move_the_window() {
        for zoom in [0.75, 1.5] {
            let (mut s, _) =
                Listen::boot(&crate::Args { demo: true, ephemeral: true, ..crate::Args::default() });
            s.config.settings.appearance.zoom = (zoom * 100.0) as u16;
            let id = s.main_window.expect("main window");
            let at = iced::Point::new(600.0 / zoom, 300.0 / zoom);
            for m in [
                Message::WindowEvent(id, window::Event::Resized(iced::Size::new(800.0, 500.0))),
                Message::WindowEvent(id, window::Event::Moved(at)),
                Message::WindowState(WindowStateMsg::Probe {
                    maximized: false,
                    fullscreen: false,
                    minimized: false,
                }),
            ] {
                let _ = s.update(m);
            }
            let open = s.win_open_state();
            assert_eq!((open.size, open.position), ((800.0, 500.0), Some((600.0, 300.0))), "zoom {zoom}");
            // Another zoom leaves the window alone; iced doesn't report it.
            s.config.settings.appearance.zoom = 100;
            let open = s.win_open_state();
            let same = (800.0 * zoom, 500.0 * zoom);
            assert_eq!((open.size, open.position), (same, Some((600.0, 300.0))), "from zoom {zoom}");
        }
    }

    /// Minimised to the tray and shown again: the new window doesn't take over where the old one was then.
    #[test]
    fn a_window_reopened_from_the_tray_is_where_it_was() {
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ephemeral: true, ..crate::Args::default() });
        let resized = |id| Message::WindowEvent(id, window::Event::Resized(iced::Size::new(1234.0, 777.0)));
        let moved = |id, x, y| Message::WindowEvent(id, window::Event::Moved(iced::Point::new(x, y)));
        let probe = || {
            Message::WindowState(WindowStateMsg::Probe {
                maximized: false,
                fullscreen: false,
                minimized: false,
            })
        };
        let id = s.main_window.expect("main window");
        for m in [resized(id), moved(id, 50.0, 60.0), probe(), moved(id, -32000.0, -32000.0)] {
            let _ = s.update(m);
        }
        // Hidden before the minimised window was asked for its mode.
        s.main_window = None;
        let _ = s.reveal_main_window();
        let id = s.main_window.expect("a new window");
        for m in [resized(id), probe()] {
            let _ = s.update(m);
        }
        assert_eq!(s.win_open_state().position, Some((50.0, 60.0)));
    }

    /// From its preview in the taskbar, or with all others: it loses no focus then.
    #[test]
    fn a_window_minimised_in_the_background_counts_as_minimised() {
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ephemeral: true, ..crate::Args::default() });
        // And back, still without the focus.
        for minimized in [true, false] {
            let _ = s.update(Message::WindowState(WindowStateMsg::Probe {
                maximized: false,
                fullscreen: false,
                minimized,
            }));
            assert_eq!(s.minimized, minimized);
        }
    }

    #[test]
    fn xrandr_monitors_parse() {
        let out = "Monitors: 2\n 0: +*DP-1 2560/597x1440/336+1920+0  DP-1\n 1: +HDMI-1 1920/527x1080/296+0+0  HDMI-1\n";
        assert_eq!(
            parse_monitors(out),
            vec![Rect::new(1920.0, 0.0, 2560.0, 1440.0), Rect::new(0.0, 0.0, 1920.0, 1080.0)]
        );
        assert!(parse_monitors("Monitors: 0\n").is_empty());
    }
}
