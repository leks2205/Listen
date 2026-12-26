//! Toasts and modals rendered and clicked headlessly.

mod common;

use iced::advanced::InputMethod;
use iced::advanced::widget::Id;
use iced::advanced::widget::operation::scrollable::AbsoluteOffset;
use iced::advanced::widget::operation::{Focusable, Operation, Scrollable};
use iced::event::Status;
use iced::keyboard::Key;
use iced::keyboard::key::{Named, NativeCode, Physical};
use iced::{Rectangle, Vector};
use iced_runtime::user_interface::{Cache, UserInterface};
use iced_test::simulator::Simulator;
use listen::app::list::{ListId, ListMenu};
use listen::app::list_query::ListQueryMsg;
use listen::app::menu::{MenuAction, MenuMsg, MenuTarget};
use listen::app::overlay::{Confirm, OverlayMsg, Toast};
use listen::app::{Listen, Message, Route};
use listen::{Args, demo};

fn state() -> Listen {
    let (mut s, _) = Listen::boot(&Args { demo: true, theme: Some("tokyoNight".into()), ..Args::default() });
    s.queue.set(demo::album_songs(0), 0);
    let _ = s.update(Message::WindowResized(iced::Size::new(1200.0, 700.0)));
    s
}

/// Clicks the widget showing `text`; returns the messages it sent.
fn click_text(s: &mut Listen, text: &str) -> Vec<Message> {
    let messages: Vec<Message> = {
        let _gpu = common::gpu();
        let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
        ui.click(text).unwrap_or_else(|_| panic!("no widget with “{text}”"));
        ui.into_messages().collect()
    };
    for m in messages.clone() {
        let _ = s.update(m);
    }
    messages
}

fn has_text(s: &Listen, text: &str) -> bool {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
    ui.find(text).is_ok()
}

#[test]
fn toast_renders_until_cleared() {
    let mut s = state();
    s.toast(Toast::error("The disk is on fire").titled("Uh oh"));
    assert!(has_text(&s, "Uh oh"));
    assert!(has_text(&s, "The disk is on fire"));
    s.overlay.toasts.clear();
    assert!(!has_text(&s, "The disk is on fire"));
}

#[test]
fn confirm_dialog_confirm_runs_the_message() {
    let mut s = state();
    s.toast_info("pending toast".into());
    let id = s.overlay.toasts[0].id;
    s.confirm(Confirm::new("Delete it?", "Really delete it?", Message::Overlay(OverlayMsg::CloseToast(id))));
    assert!(has_text(&s, "Delete it?") && has_text(&s, "Really delete it?"));
    let sent = click_text(&mut s, "Confirm");
    assert!(matches!(sent.first(), Some(Message::Overlay(OverlayMsg::Confirmed))));
    assert!(s.overlay.modal.is_none());
    assert!(s.overlay.toasts.is_empty(), "the confirmed message ran");
}

#[test]
fn confirm_dialog_cancel_closes_without_running_it() {
    let mut s = state();
    s.toast_info("stays".into());
    let id = s.overlay.toasts[0].id;
    s.confirm(Confirm::new("Delete it?", "Really?", Message::Overlay(OverlayMsg::CloseToast(id))));
    let sent = click_text(&mut s, "Cancel");
    assert!(matches!(sent.first(), Some(Message::Overlay(OverlayMsg::CloseModal))));
    assert!(s.overlay.modal.is_none());
    assert_eq!(s.overlay.toasts.len(), 1);
}

/// Scrolls every scrollable and focuses every text field of a window (`act`), or notes where they stand,
/// from the page up to the topmost layer.
#[derive(Default)]
struct Widgets {
    act: bool,
    offsets: Vec<Vector>,
    focus: Vec<bool>,
}

impl Operation for Widgets {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        _: Option<&Id>,
        _: Rectangle,
        _: Rectangle,
        translation: Vector,
        state: &mut dyn Scrollable,
    ) {
        if self.act {
            state.scroll_to(AbsoluteOffset { x: None, y: Some(60.0) });
        }
        self.offsets.push(translation);
    }

    fn focusable(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn Focusable) {
        if self.act {
            state.focus();
        }
        self.focus.push(state.is_focused());
    }
}

/// One window drawn again and again as the app does it: every frame starts with the widget state of the one
/// before (a `Simulator` starts from nothing). Holds the shared GPU lock: one at a time.
struct Frames {
    renderer: iced::Renderer,
    cache: Cache,
    _gpu: std::sync::MutexGuard<'static, ()>,
}

impl Frames {
    fn new() -> Self {
        use iced::advanced::renderer::Headless;
        let _gpu = common::gpu();
        // Loads the app's fonts as well.
        let _ = Simulator::with_size(common::iced_settings(), iced::Size::new(1.0, 1.0), {
            let empty: iced::Element<'_, Message> = iced::widget::space().into();
            empty
        });
        let renderer = iced_test::futures::futures::executor::block_on(<iced::Renderer as Headless>::new(
            listen::app::INTER,
            iced::Pixels(16.0),
            None,
        ))
        .expect("a headless renderer");
        Self { renderer, cache: Cache::new(), _gpu }
    }

    fn frame(&mut self, s: &Listen, act: bool) -> Widgets {
        let mut ui = UserInterface::build(
            s.view(),
            s.window_size,
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        );
        let mut widgets = Widgets { act, ..Widgets::default() };
        ui.operate(&self.renderer, &mut widgets);
        self.cache = ui.into_cache();
        widgets
    }

    /// Presses `key` as the window gets it: the messages it caused, and whether no widget took it (only then
    /// it reaches the hotkeys and the Escape that closes a dialog).
    fn press(&mut self, s: &Listen, key: Key) -> (Vec<Message>, bool) {
        let text = match &key {
            Key::Character(c) => Some(c.clone()),
            _ => None,
        };
        let press = iced::Event::Keyboard(iced::keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: Physical::Unidentified(NativeCode::Unidentified),
            location: iced::keyboard::Location::Standard,
            modifiers: iced::keyboard::Modifiers::default(),
            text,
            repeat: false,
        });
        let (messages, status, _) = self.send(s, press);
        (messages, status == Status::Ignored)
    }

    /// Sends `event`; also tells whether a text field asks for the input method.
    fn send(&mut self, s: &Listen, event: iced::Event) -> (Vec<Message>, Status, bool) {
        let mut ui = UserInterface::build(
            s.view(),
            s.window_size,
            std::mem::take(&mut self.cache),
            &mut self.renderer,
        );
        let mut messages = Vec::new();
        let (state, statuses) = ui.update(
            &[event],
            iced::mouse::Cursor::Unavailable,
            &mut self.renderer,
            &mut iced::advanced::clipboard::Null,
            &mut messages,
        );
        self.cache = ui.into_cache();
        let ime = matches!(
            state,
            iced_runtime::user_interface::State::Updated { input_method: InputMethod::Enabled { .. }, .. }
        );
        (messages, statuses[0], ime)
    }
}

type Change = fn(&mut Listen);

/// Everything that can lie over a page; a new kind of popup or dialog gets a line here.
fn layers() -> Vec<(&'static str, Change)> {
    use listen::app::audio::AudioMsg;
    use listen::app::queue_ui::QueueMsg;
    use listen::app::sidebar_state::SidebarMsg;
    const AT: iced::Point = iced::Point::new(300.0, 200.0);
    vec![
        ("a toast", |s| s.toast_info("Saved.".into())),
        ("a dialog", |s| s.confirm(Confirm::new("Delete it?", "Really?", Message::Noop))),
        ("a dialog with a text field", |s| s.open_modal(listen::app::palette::MODAL_KEY)),
        ("the filters", |s| {
            let _ = s.update(Message::ListQuery(ListQueryMsg::OpenFilters(ListId::Songs)));
        }),
        ("the sort list", |s| {
            let _ = s.update(Message::ListQuery(ListQueryMsg::OpenSort(ListId::Songs, AT)));
        }),
        ("the collections", |s| {
            let _ = s.update(Message::ListQuery(ListQueryMsg::OpenCollections(ListId::Songs, AT)));
        }),
        ("the list options", |s| s.lists.menu = Some(ListMenu::Config { list: ListId::Songs, at: AT })),
        ("a context menu", |s| {
            let song = s.library.songs[0].clone();
            let _ = s.update(Message::Menu(MenuMsg::OpenAt(MenuTarget::song(&song), AT)));
        }),
        ("the app menu", |s| {
            let _ = s.update(Message::Sidebar(SidebarMsg::OpenAppMenu(AT)));
        }),
        ("the queue's menu", |s| {
            let _ = s.update(Message::Queue(QueueMsg::MoreMenu(Some((AT, 3)))));
        }),
        ("the player options", |s| {
            let _ = s.update(Message::Audio(AudioMsg::TogglePopover));
        }),
        ("the sleep timer", |s| s.fs.sleep_ui.open = true),
        ("the devices", |s| s.dlna.open = true),
        ("the sidebar drawer", |s| s.drawer_open = true),
        ("the volume", |s| s.volume_popup = true),
    ]
}

/// What is open over the page.
fn open(s: &Listen) -> Vec<&'static str> {
    [
        (s.menu.is_some(), "menu"),
        (s.overlay.modal.is_some(), "dialog"),
        (s.list_queries.popup.is_some(), "sort list or collections"),
        (s.lists.menu.is_some(), "list options"),
        (s.sb.popup.is_some(), "sidebar menu"),
        (s.queue_ui.more_menu.is_some(), "queue menu"),
        (s.audio.popup.is_some(), "player options"),
        (s.fs.sleep_ui.open, "sleep timer"),
        (s.dlna.open, "devices"),
        (s.drawer_open, "drawer"),
        (s.volume_popup, "volume"),
    ]
    .into_iter()
    .filter_map(|(open, name)| open.then_some(name))
    .collect()
}

#[test]
fn escape_closes_whatever_is_open_over_the_page() {
    use iced::keyboard::{Event, Key, key};
    let escape = || {
        let key = Key::Named(key::Named::Escape);
        Message::Keyboard(Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: key::Physical::Code(key::Code::Escape),
            location: iced::keyboard::Location::Standard,
            modifiers: iced::keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        })
    };
    let mut left = Vec::new();
    for (name, change) in layers() {
        // A toast goes by itself; the palette has its own keys.
        if matches!(name, "a toast" | "a dialog with a text field") {
            continue;
        }
        let mut s = state();
        let _ = s.update(Message::Navigate(Route::Tracks));
        change(&mut s);
        assert!(!open(&s).is_empty(), "{name} did not open");
        let _ = s.update(escape());
        if !open(&s).is_empty() {
            left.push(name);
        }
        assert_eq!(s.route, Route::Tracks);
    }
    assert!(left.is_empty(), "Escape leaves open: {left:?}");
}

/// Whatever opens or closes over the page: the page's lists stay where they were scrolled to and its text
/// field keeps the focus.
#[test]
fn nothing_over_the_page_resets_its_scrolling_or_the_typing_focus() {
    let mut lost = Vec::new();
    for (size, route) in [
        (iced::Size::new(1200.0, 700.0), Route::Tracks),
        (iced::Size::new(1200.0, 700.0), Route::Settings),
        (iced::Size::new(700.0, 700.0), Route::Tracks),
    ] {
        for (name, open) in layers() {
            let build = || {
                let mut s = state();
                let _ = s.update(Message::WindowResized(size));
                let _ = s.update(Message::Navigate(route.clone()));
                s
            };
            let (closed, mut opened) = (build(), build());
            open(&mut opened);
            let mut frames = Frames::new();
            frames.frame(&closed, true);
            let before = frames.frame(&closed, false);
            assert!(before.offsets.iter().any(|o| o.y > 0.0), "{route:?} does not scroll");
            assert!(before.focus.contains(&true), "{route:?} has no text field");
            let same = |after: &Widgets| {
                after.offsets.starts_with(&before.offsets) && after.focus.starts_with(&before.focus)
            };
            if !same(&frames.frame(&opened, false)) {
                lost.push(format!("{route:?} at {} px: opening {name}", size.width));
            }
            // From fresh again: closing must not lose it either.
            drop(frames);
            let mut frames = Frames::new();
            frames.frame(&opened, true);
            let before = frames.frame(&opened, false);
            let after = frames.frame(&closed, false);
            if !before.offsets.starts_with(&after.offsets) || !before.focus.starts_with(&after.focus) {
                lost.push(format!("{route:?} at {} px: closing {name}", size.width));
            }
        }
    }
    assert!(lost.is_empty(), "the page started over: {lost:#?}");
}

/// The same inside a dialog: a toast that comes or runs out over it changes nothing in it.
#[test]
fn a_toast_over_a_dialog_leaves_the_dialog_alone() {
    let mut s = state();
    s.open_modal(listen::app::palette::MODAL_KEY);
    let mut frames = Frames::new();
    frames.frame(&s, true);
    let before = frames.frame(&s, false);
    s.toast_info("Saved.".into());
    let with_toast = frames.frame(&s, false);
    s.overlay.toasts.clear();
    let after = frames.frame(&s, false);
    assert_eq!((&before.offsets, &before.focus), (&with_toast.offsets, &with_toast.focus));
    assert_eq!((&before.offsets, &before.focus), (&after.offsets, &after.focus));
}

/// Panels and the window's own bar beside the page: showing or hiding them leaves the page alone, too.
#[test]
fn the_queue_panel_and_the_title_bar_leave_the_page_alone() {
    use listen_core::settings::SideQueueLayout;
    let changes: [(&str, Change); 3] = [
        ("the queue panel", |s| {
            let _ = s.update(Message::ToggleQueue);
        }),
        ("the queue panel under the page", |s| {
            s.config.settings.queue.side_layout = SideQueueLayout::Vertical;
            let _ = s.update(Message::ToggleQueue);
        }),
        ("the title bar", |s| {
            let bar = &mut s.config.settings.window.custom_title_bar;
            *bar = !*bar;
        }),
    ];
    let mut lost = Vec::new();
    for (name, change) in changes {
        let mut s = state();
        let _ = s.update(Message::Navigate(Route::Settings));
        if name.ends_with("under the page") {
            s.config.settings.queue.side_layout = SideQueueLayout::Vertical;
        }
        let mut frames = Frames::new();
        frames.frame(&s, true);
        let before = frames.frame(&s, false);
        change(&mut s);
        let after = frames.frame(&s, false);
        // The page's own list is the longest: the sidebar and the queue hold less.
        let deepest = |w: &Widgets| w.offsets.iter().filter(|o| o.y == 60.0).count();
        if deepest(&after) < deepest(&before) || !after.focus.contains(&true) {
            lost.push(name);
        }
    }
    assert!(lost.is_empty(), "the page started over with {lost:?}");
}

/// The keys a dialog has no use for go to the hotkeys and close it (Escape); they never reach the text field
/// of the page behind it, although that one keeps the focus for afterwards.
#[test]
fn typing_in_a_dialog_does_not_reach_the_page_behind_it() {
    let letter = || Key::Character("x".into());
    let redraw = || iced::Event::Window(iced::window::Event::RedrawRequested(std::time::Instant::now()));
    let commit = || iced::Event::InputMethod(iced::advanced::input_method::Event::Commit("か".into()));
    let page = |route: Route| {
        let mut s = state();
        let _ = s.update(Message::Navigate(route));
        s.config.settings.settings_tab = listen_core::settings::SettingsTab::Advanced; // Enter imports a file
        s
    };
    let mut wrong = Vec::new();
    let dialogs: [(&str, Route, Change); 3] = [
        ("a question over Tracks", Route::Tracks, |s| {
            s.confirm(Confirm::new("Delete it?", "Really?", Message::Noop));
        }),
        ("a question over the settings", Route::Settings, |s| {
            s.confirm(Confirm::new("Import the settings?", "Really?", Message::Noop));
        }),
        ("a song's details", Route::Tracks, |s| {
            let song = s.library.songs[0].clone();
            let _ = s.update(Message::Menu(MenuMsg::OpenAt(MenuTarget::song(&song), iced::Point::ORIGIN)));
            let _ = s.update(Message::Menu(MenuMsg::Do(MenuAction::GetInfo)));
        }),
    ];
    for (name, route, open) in dialogs {
        let mut s = page(route);
        let mut frames = Frames::new();
        frames.frame(&s, true);
        let (messages, ignored) = frames.press(&s, letter());
        assert!(!messages.is_empty() && !ignored, "{name}: the page's field has the focus");
        assert!(frames.send(&s, redraw()).2, "{name}: and the input method");
        open(&mut s);
        assert!(s.overlay.modal.is_some(), "{name}");
        for key in [letter(), Key::Named(Named::Enter), Key::Named(Named::Escape)] {
            let (messages, ignored) = frames.press(&s, key.clone());
            if !messages.is_empty() || !ignored {
                wrong.push(format!("{name}: {key:?} sent {messages:?}, free for the hotkeys: {ignored}"));
            }
        }
        if !frames.send(&s, commit()).0.is_empty() {
            wrong.push(format!("{name}: the input method wrote into the page"));
        }
        if frames.send(&s, redraw()).2 {
            wrong.push(format!("{name}: the page holds the input method"));
        }
        s.overlay.modal = None;
        let (messages, _) = frames.press(&s, letter());
        if messages.is_empty() {
            wrong.push(format!("{name}: the page's field lost the focus"));
        }
    }

    // Ctrl pressed over the page and released in the dialog it opened (Ctrl+K) is not held afterwards.
    let ctrl = |m| iced::Event::Keyboard(iced::keyboard::Event::ModifiersChanged(m));
    let mut s = page(Route::Tracks);
    let mut frames = Frames::new();
    frames.frame(&s, true);
    frames.send(&s, ctrl(iced::keyboard::Modifiers::CTRL));
    s.open_modal(listen::app::palette::MODAL_KEY);
    frames.send(&s, ctrl(iced::keyboard::Modifiers::default()));
    s.overlay.modal = None;
    let (messages, _) = frames.press(&s, Key::Character("c".into()));
    assert!(!messages.is_empty(), "the page's field still writes");
    drop(frames);

    // A dialog's own field takes the keys.
    let mut s = page(Route::Tracks);
    s.open_modal(listen::app::palette::MODAL_KEY);
    let mut frames = Frames::new();
    frames.frame(&s, true);
    let (messages, ignored) = frames.press(&s, letter());
    assert!(!ignored && matches!(messages[..], [Message::Palette(_)]), "{messages:?}");
    drop(frames);

    // A toast leaves the typing alone; the full-screen player has the page's place, and its field is gone.
    let mut s = page(Route::Tracks);
    let mut frames = Frames::new();
    frames.frame(&s, true);
    s.toast_info("Saved.".into());
    assert!(!frames.press(&s, letter()).1, "typing goes on under a toast");
    s.fullscreen = true;
    let (messages, ignored) = frames.press(&s, letter());
    assert!(messages.is_empty() && ignored, "the full-screen player: {messages:?}");
    assert!(wrong.is_empty(), "{wrong:#?}");
}
