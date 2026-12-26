//! Home carousels, the command palette and the search page, driven through the Simulator.

mod common;

use iced::mouse::{Button, Event as MouseEvent};
use iced_test::simulator::Simulator;
use listen::Args;
use listen::app::home::{HomeMsg, RowId, Section};
use listen::app::palette::PaletteMsg;
use listen::app::{Listen, Message, Route};
use listen_core::settings::PlayBehavior;

fn state() -> Listen {
    let (mut s, _) = Listen::boot(&Args {
        demo: true,
        ephemeral: true,
        theme: Some("tokyoNight".into()),
        ..Args::default()
    });
    let _ = s.update(Message::WindowResized(iced::Size::new(1600.0, 950.0)));
    s
}

fn messages(s: &Listen, find: &str) -> Vec<Message> {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
    let target = ui.find(find).expect("text on screen");
    ui.point_at(target.visible_bounds().expect("visible").center());
    let _ = ui.simulate([
        iced::Event::Mouse(MouseEvent::ButtonPressed(Button::Left)),
        iced::Event::Mouse(MouseEvent::ButtonReleased(Button::Left)),
    ]);
    ui.into_messages().collect()
}

/// Hides the sidebar entries so a page-text check cannot be satisfied by a sidebar label
/// (`in_tree` searches the whole window, sidebar included).
fn without_sidebar(s: &mut Listen) {
    for item in &mut s.config.settings.sidebar.items {
        item.visible = false;
    }
}

/// Whether any widget in the window draws exactly `text`, visible or not.
fn in_tree(s: &Listen, text: &str) -> bool {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
    ui.find(text).is_ok()
}

#[test]
fn home_shows_the_feature_genres_and_rows() {
    let mut s = state();
    without_sidebar(&mut s);
    assert!(in_tree(&s, "Night Drive"));
    assert!(in_tree(&s, "Genres"));
    assert!(in_tree(&s, "Most Played"));
}

#[test]
fn the_play_button_of_the_feature_plays_the_album() {
    let mut s = state();
    // The way of the other Play buttons: it asks before it replaces a queue and keeps the player filters.
    let behaviors = [PlayBehavior::Now, PlayBehavior::Next];
    for behavior in behaviors {
        s.config.settings.lists.play_behavior = behavior;
        let msgs = messages(&s, behavior.button_label());
        let plays = |m: &Message| matches!(m, Message::PlayAlbumWith(_, how) if *how == behavior);
        assert!(msgs.iter().any(plays), "{msgs:?}");
    }
}

/// A title of one word ran over the arrow and out of the window.
#[test]
fn a_large_title_of_one_word_is_drawn_in_lines() {
    for width in [1600.0, 1000.0, 700.0] {
        for letters in [30, 60, 250] {
            let mut s = state();
            let _ = s.update(Message::WindowResized(iced::Size::new(width, 950.0)));
            let name = "W".repeat(letters);
            let feature = &mut s.library.home_state.feature;
            let index = feature.index;
            feature.albums[index].name = name.clone();
            let play = s.play_behavior().button_label();
            let _gpu = common::gpu();
            let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
            let title = ui.find(|c: iced_test::selector::Candidate<'_>| match c {
                iced_test::selector::Candidate::Text { content, bounds, .. }
                    if content.starts_with("WWW") =>
                {
                    Some(bounds)
                }
                _ => None,
            });
            let title = title.expect("the title");
            let play = ui.find(play).expect("Play").visible_bounds().expect("Play is in sight");
            assert!(play.height > 10.0, "{width} {letters}: {title:?} {play:?}");
            assert!(title.y + title.height <= play.y, "{width} {letters}: {title:?} {play:?}");
            assert!(title.height > 50.0 || letters == 30 && width > 1500.0, "{width} {letters}: {title:?}");
        }
    }
}

#[test]
fn row_arrows_page_the_carousel() {
    let mut s = state();
    let row = RowId::Section(Section::MostPlayed);
    let _ = s.update(Message::Home(HomeMsg::Page(row, 1, 2)));
    let first = s.library.home_state.row(Section::MostPlayed).unwrap().first;
    assert_eq!(first, 2);
    let _ = s.update(Message::Home(HomeMsg::Page(row, -1, 2)));
    assert_eq!(s.library.home_state.row(Section::MostPlayed).unwrap().first, 0);
}

#[test]
fn the_sidebar_search_opens_the_palette_and_it_shows_commands() {
    let mut s = state();
    let msgs = messages(&s, "Search");
    assert!(msgs.iter().any(|m| matches!(m, Message::Palette(PaletteMsg::Open))), "{msgs:?}");
    for m in msgs {
        let _ = s.update(m);
    }
    assert!(s.palette_open());
    assert!(in_tree(&s, "Go to page..."));
    // Clicking it goes one page deeper.
    for m in messages(&s, "Go to page...") {
        let _ = s.update(m);
    }
    assert!(s.palette_items().iter().any(|i| i.label == "Home"), "the list of pages");
    let at = s.palette_items().iter().position(|i| i.label == "Tracks").expect("Tracks command");
    let _ = s.update(Message::Palette(PaletteMsg::Choose(at)));
    assert!(!s.palette_open());
    assert_eq!(s.route, Route::Tracks);
}

#[test]
fn the_search_page_has_tabs() {
    let mut s = state();
    let _ = s.update(Message::Navigate(Route::Search));
    without_sidebar(&mut s);
    assert!(in_tree(&s, "Tracks"));
    assert!(in_tree(&s, "Albums"));
    assert!(in_tree(&s, "Artists"));
}

/// A window that lives on between updates, so a list keeps its scroll position: what `task` does to the
/// widgets is done, then says where the text `find` is (None: not there or scrolled out of sight).
struct Window {
    cache: iced_runtime::user_interface::Cache,
    renderer: iced::Renderer,
}

impl Window {
    fn new() -> Self {
        use iced::advanced::renderer::Headless;
        let new = iced::Renderer::new(iced::Font::DEFAULT, 14.0.into(), None);
        let renderer = iced::futures::executor::block_on(new).expect("a renderer");
        Self { cache: Default::default(), renderer }
    }

    fn run(&mut self, s: &Listen, task: iced::Task<Message>, find: &str) -> Option<iced::Rectangle> {
        let find = find.to_string();
        use iced::advanced::widget::operation::{Operation, Outcome, black_box};
        use iced::futures::StreamExt;
        use iced_test::selector::{Candidate, Selector};
        let cache = std::mem::take(&mut self.cache);
        let mut ui = iced_runtime::UserInterface::build(s.view(), s.window_size, cache, &mut self.renderer);
        let mut stream = iced_runtime::task::into_stream(task);
        while let Some(action) = stream.as_mut().and_then(|t| iced::futures::executor::block_on(t.next())) {
            let iced_runtime::Action::Widget(mut op) = action else { continue };
            loop {
                ui.operate(&self.renderer, op.as_mut());
                let Outcome::Chain(next) = op.finish() else { break };
                op = next;
            }
        }
        // In the palette, not in the sidebar.
        let wanted = move |c: Candidate<'_>| match c {
            Candidate::Text { content, visible_bounds: Some(b), .. } if content == find && b.x > 480.0 => {
                Some(b)
            }
            _ => None,
        };
        let mut look = wanted.find();
        ui.operate(&self.renderer, &mut black_box(&mut look));
        let found = match look.finish() {
            Outcome::Some(found) => found,
            _ => None,
        };
        self.cache = ui.into_cache();
        found
    }
}

#[test]
fn the_arrow_keys_keep_the_selected_palette_item_in_sight() {
    let _gpu = common::gpu();
    let mut s = state();
    let mut w = Window::new();
    let _ = s.update(Message::Palette(PaletteMsg::Open));
    let at = s.palette_items().iter().position(|i| i.label == "Go to page...").unwrap();
    let _ = s.update(Message::Palette(PaletteMsg::Choose(at)));
    let pages: Vec<String> = s.palette_items().into_iter().map(|i| i.label).collect();
    assert!(pages.len() > 10, "more pages than fit");
    let whole = w.run(&s, iced::Task::none(), &pages[1]).expect("the list begins at its top").height;
    // Down to the last one, then around to the first, up to the last and back up.
    let down = (1..pages.len()).chain([0]).map(|i| (1, i));
    let up = (0..pages.len()).rev().map(|i| (-1, i));
    for (dir, i) in down.chain(up) {
        let task = s.update(Message::Palette(PaletteMsg::Move(dir)));
        assert_eq!(s.palette.selected, i);
        let seen = w.run(&s, task, &pages[i]).unwrap_or_else(|| panic!("{:?} is out of sight", pages[i]));
        assert!(seen.height >= whole - 0.5, "{:?} is cut off: {seen:?}", pages[i]);
    }
}

#[test]
fn a_failed_search_shows_the_error_and_not_the_results_of_the_text_before() {
    let mut s = state();
    let _ = s.update(Message::Navigate(Route::Search));
    without_sidebar(&mut s);
    let found =
        listen_core::model::SearchResults { songs: listen::demo::album_songs(0), ..Default::default() };
    let title = found.songs[0].title.clone();
    let _ = s.update(Message::SearchInput("ab".into()));
    let _ = s.update(Message::SearchLoaded(0, Ok(found.clone())));
    assert!(in_tree(&s, &title));
    let _ = s.update(Message::SearchInput("abcd".into()));
    let _ = s.update(Message::SearchLoaded(0, Err("server error 500".into())));
    assert!(in_tree(&s, "server error 500"));
    assert!(!in_tree(&s, &title), "a result of the old text");
    assert!(!in_tree(&s, "No results."), "it is not known that there are none");

    // The palette: the same, and it says when a text has no match.
    let mut s = state();
    without_sidebar(&mut s);
    let palette = |s: &mut Listen, m: PaletteMsg| {
        let _ = s.update(Message::Palette(m));
    };
    palette(&mut s, PaletteMsg::Open);
    palette(&mut s, PaletteMsg::Input("ab".into()));
    assert!(!in_tree(&s, "No results"));
    palette(&mut s, PaletteMsg::Loaded(0, Ok(found)));
    assert!(!in_tree(&s, "No results"));
    palette(&mut s, PaletteMsg::Input("abcd".into()));
    palette(&mut s, PaletteMsg::Loaded(0, Err("server error 500".into())));
    assert!(in_tree(&s, "server error 500"));
    assert!(!in_tree(&s, "No results"));
    palette(&mut s, PaletteMsg::Input("abcde".into()));
    palette(&mut s, PaletteMsg::Loaded(0, Ok(Default::default())));
    assert!(in_tree(&s, "No results"));
}
