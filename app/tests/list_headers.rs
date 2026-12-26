//! The header of the Tracks and Albums pages: sort dropdown and order toggle,
//! filters, search, refresh, play-all and the saved collections.

mod common;

use iced_test::simulator::Simulator;
use listen::Args;
use listen::app::list::ListId;
use listen::app::list_query::{FilterEdit, ListQueryMsg};
use listen::app::{Listen, Message, Route};
use listen_core::settings::{CollectionList, PlayBehavior};
use listen_source::{AlbumSort, QueryFilters, SongSort, SortOrder};

const SIZE: iced::Size = iced::Size::new(1600.0, 950.0);

fn page(route: Route) -> Listen {
    let (mut s, _) = Listen::boot(&Args {
        demo: true,
        ephemeral: true,
        theme: Some("tokyoNight".into()),
        ..Args::default()
    });
    let _ = s.update(Message::WindowResized(SIZE));
    let _ = s.update(Message::Navigate(route));
    without_sidebar(&mut s);
    s
}

/// Hides the sidebar entries so a page-text check cannot be satisfied by a sidebar label
/// (`in_tree` searches the whole window, sidebar included).
fn without_sidebar(s: &mut Listen) {
    for item in &mut s.config.settings.sidebar.items {
        item.visible = false;
    }
}

fn q(s: &mut Listen, msg: ListQueryMsg) {
    let _ = s.update(Message::ListQuery(msg));
}

fn click(s: &mut Listen, text: &str) {
    let messages: Vec<Message> = {
        let _gpu = common::gpu();
        let mut ui = Simulator::with_size(common::iced_settings(), SIZE, s.view());
        ui.click(text).unwrap_or_else(|e| panic!("no {text:?} on screen: {e:?}"));
        ui.into_messages().collect()
    };
    for m in messages {
        let _ = s.update(m);
    }
}

/// Whether any widget in the window draws exactly `text`, visible or not.
fn in_tree(s: &Listen, text: &str) -> bool {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), SIZE, s.view());
    ui.find(text).is_ok()
}

fn names(s: &Listen) -> Vec<String> {
    s.library.albums.iter().map(|a| a.name.clone()).collect()
}

#[test]
fn headers_show_the_controls_and_the_sort() {
    for (route, title) in [(Route::Albums, "Albums"), (Route::Tracks, "Tracks")] {
        let s = page(route);
        assert!(in_tree(&s, title));
        assert!(in_tree(&s, "Name"), "{title}: sort dropdown");
        assert!(in_tree(&s, "Play"), "{title}: play all");
    }
}

#[test]
fn the_sort_dropdown_lists_the_servers_options_and_sorts() {
    let mut s = page(Route::Albums);
    let before = names(&s);
    // The button opens the dropdown.
    click(&mut s, "Name");
    assert!(s.list_queries.popup.is_some());
    assert!(in_tree(&s, "Recently added") && in_tree(&s, "Song count"), "Navidrome's list");
    click(&mut s, "Recently added");
    assert!(s.list_queries.popup.is_none());
    assert_eq!(s.list_queries.albums.sort, AlbumSort::RecentlyAdded);
    // The option's own order (newest first) applies.
    assert_eq!(s.list_queries.albums.order, SortOrder::Descending);
    let mut reversed = before.clone();
    reversed.reverse();
    assert_eq!(names(&s), reversed);
    assert!(in_tree(&s, "Recently added"), "the button shows the sort");
}

#[test]
fn the_order_toggle_flips_the_list() {
    let mut s = page(Route::Albums);
    q(&mut s, ListQueryMsg::ToggleOrder(ListId::Albums));
    let desc = names(&s);
    let mut asc = desc.clone();
    asc.sort_by_key(|n| n.to_lowercase());
    asc.reverse();
    assert_eq!(desc, asc);
    q(&mut s, ListQueryMsg::ToggleOrder(ListId::Albums));
    let mut sorted = desc.clone();
    sorted.sort_by_key(|n| n.to_lowercase());
    assert_eq!(names(&s), sorted);
}

#[test]
fn search_filters_the_page_and_clears() {
    let mut s = page(Route::Albums);
    let all = s.library.albums.len();
    q(&mut s, ListQueryMsg::SearchInput(ListId::Albums, "night".into()));
    assert!(!s.library.albums.is_empty() && s.library.albums.len() < all);
    assert!(s.library.albums.iter().all(|a| a.name.to_lowercase().contains("night")));
    q(&mut s, ListQueryMsg::SearchInput(ListId::Albums, "zzzz".into()));
    assert!(s.library.albums.is_empty());
    assert!(in_tree(&s, "No albums match."));
    q(&mut s, ListQueryMsg::ClearSearch(ListId::Albums));
    assert_eq!(s.library.albums.len(), all);
    // The Tracks list has its own search.
    let mut t = page(Route::Tracks);
    let n = t.library.songs.len();
    q(&mut t, ListQueryMsg::SearchInput(ListId::Songs, "coastline".into()));
    assert!(t.library.songs.len() < n && !t.library.songs.is_empty());
}

#[test]
fn a_changed_query_resets_selection_and_page() {
    let mut s = page(Route::Albums);
    s.modifiers = iced::keyboard::Modifiers::CTRL;
    let _ = s.update(Message::List(listen::app::list::ListMsg::Press(ListId::Albums, 2)));
    assert!(!s.lists.get(&ListId::Albums).selection.is_empty());
    s.lists.entry(&ListId::Albums).scroll.offset = 500.0;
    q(&mut s, ListQueryMsg::ToggleOrder(ListId::Albums));
    assert!(s.lists.get(&ListId::Albums).selection.is_empty());
    assert_eq!(s.lists.scroll(&ListId::Albums).offset, 0.0, "back to the top");
}

#[test]
fn filters_open_in_a_modal_and_reset() {
    let mut s = page(Route::Albums);
    click(&mut s, "Name"); // open the dropdown, then close it
    q(&mut s, ListQueryMsg::ClosePopup);
    q(&mut s, ListQueryMsg::OpenFilters(ListId::Albums));
    assert!(in_tree(&s, "Album filters") && in_tree(&s, "Favorited") && in_tree(&s, "Compilation"));
    // The demo has no server: the genre picker shows; "Recently played" is a server filter.
    assert!(in_tree(&s, "Genres"));
    assert!(!s.query_filters(&ListId::Albums).contains(QueryFilters::RECENTLY_PLAYED));
    let all = s.library.albums.len();
    q(&mut s, ListQueryMsg::Filter(ListId::Albums, FilterEdit::YearFrom("2025".into())));
    assert!(s.list_queries.albums.filters.active());
    assert!(s.library.albums.len() < all);
    assert!(s.library.albums.iter().all(|a| a.year.is_some_and(|y| y >= 2025)));
    // Reset clears them all.
    click(&mut s, "Reset");
    assert!(!s.list_queries.albums.filters.active());
    assert_eq!(s.library.albums.len(), all);
}

#[test]
fn genre_and_artist_filters_pick_from_the_lists() {
    let mut s = page(Route::Albums);
    q(&mut s, ListQueryMsg::OpenFilters(ListId::Albums));
    assert!(!s.list_queries.artist_options.is_empty());
    let (id, name) = s.list_queries.artist_options[0].clone();
    q(&mut s, ListQueryMsg::Filter(ListId::Albums, FilterEdit::Artist(id, name.clone())));
    assert!(!s.library.albums.is_empty());
    assert!(s.library.albums.iter().all(|a| a.artist_line() == name));
    q(&mut s, ListQueryMsg::Filter(ListId::Albums, FilterEdit::Genre("Nope".into())));
    assert!(s.library.albums.is_empty());
    q(&mut s, ListQueryMsg::Filter(ListId::Albums, FilterEdit::Reset));
    assert!(!s.library.albums.is_empty());
}

#[test]
fn track_filters_favorite_yes_and_no() {
    let mut s = page(Route::Tracks);
    let all = s.library.songs.len();
    q(&mut s, ListQueryMsg::Filter(ListId::Songs, FilterEdit::Favorite(Some(true))));
    let liked = s.library.songs.len();
    assert!(liked > 0 && liked < all);
    assert!(s.library.songs.iter().all(|x| x.favorite));
    q(&mut s, ListQueryMsg::Filter(ListId::Songs, FilterEdit::Favorite(Some(false))));
    assert_eq!(s.library.songs.len(), all - liked);
    q(&mut s, ListQueryMsg::OpenFilters(ListId::Songs));
    assert!(in_tree(&s, "Track filters"));
    // Compilation is an album filter.
    assert!(!in_tree(&s, "Compilation"));
}

#[test]
fn play_all_queues_everything_the_filter_matches() {
    let mut s = page(Route::Albums);
    q(&mut s, ListQueryMsg::SearchInput(ListId::Albums, "night".into()));
    let expected: usize = s.library.albums.iter().map(|a| a.songs.len()).sum();
    assert!(expected > 0);
    q(&mut s, ListQueryMsg::PlayAll(ListId::Albums, PlayBehavior::Now, false));
    assert_eq!(s.queue.len(), expected);
    // Tracks: the shuffle variant queues the same songs.
    let mut t = page(Route::Tracks);
    q(&mut t, ListQueryMsg::Filter(ListId::Songs, FilterEdit::Favorite(Some(true))));
    let n = t.library.songs.len();
    q(&mut t, ListQueryMsg::PlayAll(ListId::Songs, PlayBehavior::Now, true));
    assert_eq!(t.queue.len(), n);
}

#[test]
fn clicking_play_sends_play_all_with_the_behaviour() {
    let mut s = page(Route::Tracks);
    s.config.settings.lists.play_behavior = PlayBehavior::Last;
    let messages: Vec<Message> = {
        let _gpu = common::gpu();
        let mut ui = Simulator::with_size(common::iced_settings(), SIZE, s.view());
        ui.click("Play last").expect("play button");
        ui.into_messages().collect()
    };
    assert!(messages.iter().any(|m| matches!(
        m,
        Message::ListQuery(ListQueryMsg::PlayAll(ListId::Songs, PlayBehavior::Last, false))
    )));
}

#[test]
fn collections_save_override_apply_and_delete() {
    let mut s = page(Route::Albums);
    q(&mut s, ListQueryMsg::Filter(ListId::Albums, FilterEdit::YearFrom("2025".into())));
    q(&mut s, ListQueryMsg::ToggleOrder(ListId::Albums));
    // Without a name nothing is stored.
    q(&mut s, ListQueryMsg::SaveCollection(ListId::Albums));
    assert!(s.config.settings.lists.collections.is_empty());
    q(&mut s, ListQueryMsg::CollectionName("New ones".into()));
    q(&mut s, ListQueryMsg::SaveCollection(ListId::Albums));
    let saved = s.config.settings.lists.collections.clone();
    assert_eq!(saved.len(), 1);
    assert_eq!(
        (saved[0].name.as_str(), saved[0].list, saved[0].descending),
        ("New ones", CollectionList::Albums, true)
    );
    assert_eq!(saved[0].year_min, Some(2025));
    // The same name overrides.
    q(&mut s, ListQueryMsg::CollectionName("New ones".into()));
    q(&mut s, ListQueryMsg::SaveCollection(ListId::Albums));
    assert_eq!(s.config.settings.lists.collections.len(), 1);
    // Change the list, then pick the collection: sort, order and filters come back.
    q(&mut s, ListQueryMsg::Filter(ListId::Albums, FilterEdit::Reset));
    q(&mut s, ListQueryMsg::ToggleOrder(ListId::Albums));
    let all = s.library.albums.len();
    q(&mut s, ListQueryMsg::ApplyCollection(0));
    assert_eq!(s.list_queries.albums.filters.year_min, Some(2025));
    assert_eq!(s.list_queries.albums.order, SortOrder::Descending);
    assert!(s.library.albums.len() < all);
    // The picker lists it.
    q(&mut s, ListQueryMsg::OpenCollections(ListId::Albums, iced::Point::new(300.0, 120.0)));
    assert!(in_tree(&s, "New ones"));
    q(&mut s, ListQueryMsg::DeleteCollection(0));
    assert!(s.config.settings.lists.collections.is_empty());
}

#[test]
fn a_collection_for_tracks_opens_the_tracks_page() {
    let mut s = page(Route::Albums);
    let mut tracks = page(Route::Tracks);
    q(&mut tracks, ListQueryMsg::Filter(ListId::Songs, FilterEdit::Favorite(Some(true))));
    q(&mut tracks, ListQueryMsg::CollectionName("Liked".into()));
    q(&mut tracks, ListQueryMsg::SaveCollection(ListId::Songs));
    s.config.settings.lists.collections = tracks.config.settings.lists.collections.clone();
    assert_eq!(s.list_queries.songs.sort, SongSort::Name);
    q(&mut s, ListQueryMsg::ApplyCollection(0));
    assert_eq!(s.route, Route::Tracks);
    assert!(s.library.songs.iter().all(|x| x.favorite));
}

#[test]
fn refresh_reloads_the_list() {
    let mut s = page(Route::Albums);
    s.library.albums.truncate(2);
    q(&mut s, ListQueryMsg::Refresh(ListId::Albums));
    assert!(s.library.albums.len() > 2);
}

/// The boxes of `texts` on the page of `route`, in a window `width` wide.
fn boxes(route: &Route, width: f32, texts: &[&str]) -> Vec<iced::Rectangle> {
    use iced_test::selector::Candidate;
    let window = iced::Size::new(width, 950.0);
    let mut s = page(Route::Home);
    let _ = s.update(Message::WindowResized(window));
    let _ = s.update(Message::Navigate(route.clone()));
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), window, s.view());
    let find = |text: &&str| {
        let wanted = text.to_string();
        ui.find(move |c: Candidate<'_>| match c {
            Candidate::Text { content, bounds, visible_bounds: Some(_), .. } if content == wanted => {
                Some(bounds)
            }
            _ => None,
        })
        .unwrap_or_else(|_| panic!("{route:?} at {width}: {text:?} is not in the window"))
    };
    texts.iter().map(find).collect()
}

#[test]
fn header_buttons_stay_whole_and_in_the_window_when_it_is_narrow() {
    let long = "Progressive Psychedelic Folk Metal of the Seventies";
    let genre = Route::Genre(long.into());
    let folder = Route::Folder(Some(listen::demo::albums()[0].id.clone()));
    for (route, texts) in [
        (folder, vec!["Play", "Play next", "Play last", "Shuffle", "Refresh"]),
        (Route::Genres, vec!["Genres", "5 genres"]),
        (Route::Favorites, vec!["Tracks", "Albums", "Artists", "Play"]),
        (genre, vec!["Albums", "Tracks", "Play"]),
        (Route::Tracks, vec!["Play", "Name"]),
        (Route::Playlists, vec!["Play", "Create playlist"]),
    ] {
        let wide = boxes(&route, 2600.0, &texts);
        // Beside its tree a folder needs more room than the narrowest window with a sidebar has.
        let widths = if matches!(route, Route::Folder(_)) { [1000.0, 640.0] } else { [780.0, 500.0] };
        for width in widths {
            let narrow = boxes(&route, width, &texts);
            for (i, (text, b)) in texts.iter().zip(&narrow).enumerate() {
                assert!(
                    (b.width - wide[i].width).abs() < 1.0,
                    "{route:?} at {width}: {text:?} is cut: {b:?}"
                );
                assert!(
                    b.x + b.width <= width - 8.0,
                    "{route:?} at {width}: {text:?} leaves the window: {b:?}"
                );
                for (other, o) in texts.iter().zip(&narrow).skip(i + 1) {
                    assert!(!b.intersects(o), "{route:?} at {width}: {text:?} lies on {other:?}");
                }
            }
        }
    }
}

#[test]
fn a_long_folder_name_ends_before_the_edge_of_the_page() {
    use iced_test::selector::Candidate;
    for width in [1600.0, 1000.0] {
        let window = iced::Size::new(width, 950.0);
        let mut s = page(Route::Folder(Some(listen::demo::albums()[0].id.clone())));
        let _ = s.update(Message::WindowResized(window));
        s.extra.folder.as_mut().unwrap().name = "Gammelbandaufnahmen der Hammondgruppe ".repeat(5);
        let _gpu = common::gpu();
        let mut ui = Simulator::with_size(common::iced_settings(), window, s.view());
        let title = |c: Candidate<'_>| match c {
            Candidate::Text { content, bounds, .. }
                if content.starts_with("Gammel") && bounds.height > 40.0 =>
            {
                Some(bounds)
            }
            _ => None,
        };
        let b = ui.find(title).expect("the title");
        // The box ends in time in any case; what is drawn does not.
        let img = common::pixels(&ui.snapshot(&s.theme()).unwrap(), &format!("folder-title-{width}"));
        let scale = img.width() as f32 / width;
        let px = |v: f32| (v * scale) as u32;
        let end = width - listen::style::metrics::PAGE_PADDING_X;
        let ground = *img.get_pixel(px(end + 8.0), px(b.y - 4.0));
        let drawn = (px(end + 1.0)..px(width - 1.0))
            .flat_map(|x| (px(b.y)..px(b.y + b.height)).map(move |y| (x, y)))
            .any(|(x, y)| *img.get_pixel(x, y) != ground);
        assert!(!drawn, "at {width}: the title goes on after {end}");
    }
}

#[test]
fn the_controls_of_the_genres_page_stand_in_rows() {
    use iced_test::selector::Candidate;
    let window = iced::Size::new(800.0, 950.0);
    let mut s = page(Route::Genres);
    let _ = s.update(Message::WindowResized(window));
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), window, s.view());
    let (mut count, mut search) = (None, None);
    let _ = ui.find(|c: Candidate<'_>| {
        match c {
            Candidate::Text { content: "5 genres", bounds, .. } => count = Some(bounds.center_y()),
            // The last field: the sidebar's comes first.
            Candidate::TextInput { bounds, .. } => search = Some(bounds.center_y()),
            _ => {}
        }
        None::<()>
    });
    let (count, search) = (count.expect("the count"), search.expect("the search field"));
    assert!((count - search).abs() < 2.0, "the count at {count}, the search field at {search}");
}

/// How far the text `wanted` is from the middle of the row (28 to 44 px high) it stands in.
fn off_centre(s: &Listen, wanted: &str) -> f32 {
    use iced_test::selector::Candidate;
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), SIZE, s.view());
    let (mut rows, mut found) = (Vec::<iced::Rectangle>::new(), None);
    let _ = ui.find(|c: Candidate<'_>| {
        match c {
            Candidate::Container { bounds, .. } if (28.0..=44.0).contains(&bounds.height) => {
                rows.push(bounds)
            }
            // The last one in a row: a popover is visited after the page.
            Candidate::Text { content, bounds, .. } if content == wanted => {
                let row = rows.iter().rfind(|r| r.contains(bounds.position()));
                found = row.map(|r| (r.center_y() - bounds.center_y()).abs()).or(found);
            }
            _ => {}
        }
        None::<()>
    });
    found.unwrap_or_else(|| panic!("{wanted:?} is not in a row"))
}

#[test]
fn names_stand_in_the_middle_of_their_rows() {
    let mut s = page(Route::Albums);
    q(&mut s, ListQueryMsg::Filter(ListId::Albums, FilterEdit::YearFrom("2025".into())));
    q(&mut s, ListQueryMsg::CollectionName("Brand new".into()));
    q(&mut s, ListQueryMsg::SaveCollection(ListId::Albums));
    let mut off = vec![("in the sidebar", off_centre(&s, "Brand new"))];
    q(&mut s, ListQueryMsg::OpenCollections(ListId::Albums, iced::Point::new(700.0, 120.0)));
    off.push(("in the collections list", off_centre(&s, "Brand new")));
    q(&mut s, ListQueryMsg::ClosePopup);
    q(&mut s, ListQueryMsg::OpenSort(ListId::Albums, iced::Point::new(700.0, 120.0)));
    off.push(("in the sort list", off_centre(&s, "Artist")));
    let _ = s.update(Message::Navigate(Route::Folders));
    let folder = s.extra.folder.as_ref().unwrap().folders[0].name.clone();
    off.push(("a folder", off_centre(&s, &folder)));
    let bad: Vec<_> = off.into_iter().filter(|(_, d)| *d > 2.0).collect();
    assert!(bad.is_empty(), "off centre: {bad:?}");
}

/// The messages of a short and a long click on `text`.
fn clicks(s: &Listen, text: &str) -> Vec<Message> {
    use iced::mouse::{Button, Event::*};
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), SIZE, s.view());
    let _ = ui.click(text).unwrap_or_else(|_| panic!("no {text:?}"));
    let _ = ui.simulate([iced::Event::Mouse(ButtonPressed(Button::Left))]);
    std::thread::sleep(listen::ui::long_press::HOLD + std::time::Duration::from_millis(50));
    let _ = ui.simulate([iced::Event::Mouse(ButtonReleased(Button::Left))]);
    ui.into_messages().collect()
}

fn plays(messages: &[Message]) -> bool {
    use listen::app::library_extra::ExtraMsg as E;
    messages.iter().any(|m| {
        matches!(
            m,
            Message::ListQuery(ListQueryMsg::PlayAll(..))
                | Message::Extra(E::FolderPlay(..) | E::FolderShuffle(..) | E::FavPlay(..))
        )
    })
}

#[test]
fn play_is_off_while_the_list_is_empty() {
    for (route, id) in [(Route::Albums, ListId::Albums), (Route::Tracks, ListId::Songs)] {
        let mut s = page(route.clone());
        assert!(plays(&clicks(&s, "Play")), "{route:?}: there is something to play");
        // Nothing matches the search.
        q(&mut s, ListQueryMsg::SearchInput(id, "no such thing".into()));
        s.library.albums.clear();
        s.library.songs.clear();
        (s.library.albums_done, s.library.songs_done) = (true, true);
        assert!(!plays(&clicks(&s, "Play")), "{route:?}: nothing to play");
        // More is on its way: Play waits for it, as before.
        (s.library.albums_done, s.library.songs_done) = (false, false);
        assert!(plays(&clicks(&s, "Play")), "{route:?}: not known yet");
    }
    let mut s = page(Route::Folder(Some(listen::demo::albums()[0].id.clone())));
    assert!(plays(&clicks(&s, "Play next")));
    s.extra.folder.as_mut().unwrap().songs.clear();
    for button in ["Play", "Play next", "Play last", "Shuffle"] {
        assert!(!plays(&clicks(&s, button)), "{button:?} on an empty folder");
    }
    // Songs may be in the folders inside.
    let inside = listen_core::model::FolderEntry { id: "x".into(), name: "Inside".into() };
    s.extra.folder.as_mut().unwrap().folders.push(inside);
    assert!(plays(&clicks(&s, "Play last")));
}
