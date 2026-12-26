//! Playlists: the list page, the playlist page (search, sort, edit mode with
//! reorder, remove with a confirmation), the dialogs and the add-to-playlist
//! picker. Demo mode; writes are applied locally.

mod common;

use iced_test::simulator::Simulator;
use listen::app::album_page::TrackSort;
use listen::app::list::ListId;
use listen::app::menu::{MenuAction, MenuMsg, MenuPage, MenuTarget};
use listen::app::overlay::{Modal, OverlayMsg};
use listen::app::playlists::PlaylistPageMsg as P;
use listen::app::{Listen, Message, PlaylistDetail, Route};
use listen::{Args, demo};

fn boot() -> Listen {
    let (mut s, _) = Listen::boot(&Args { demo: true, theme: Some("tokyoNight".into()), ..Args::default() });
    let _ = s.update(Message::WindowResized(iced::Size::new(1400.0, 900.0)));
    s.library.playlists = demo::playlists();
    s
}

fn page(detail: PlaylistDetail) -> Listen {
    let mut s = boot();
    let _ = s.update(Message::Navigate(Route::Playlist(detail.playlist.id.clone())));
    let _ = s.update(Message::PlaylistLoaded(Ok(detail)));
    s
}

/// Hides the sidebar entries so a page-text check cannot be satisfied by a sidebar label
/// (`find` searches the whole window, sidebar included).
fn without_sidebar(s: &mut Listen) {
    for item in &mut s.config.settings.sidebar.items {
        item.visible = false;
    }
}

fn has_text(s: &Listen, text: &str) -> bool {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
    ui.find(text).is_ok()
}

fn click_text(s: &mut Listen, text: &str) -> Vec<Message> {
    let messages: Vec<Message> = {
        let _gpu = common::gpu();
        let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
        ui.click(text).unwrap_or_else(|_| panic!("no {text}"));
        ui.into_messages().collect()
    };
    for m in messages.clone() {
        let _ = s.update(m);
    }
    messages
}

fn titles(s: &Listen) -> Vec<String> {
    s.playlist_rows("nd-pl-road").iter().map(|x| x.title.clone()).collect()
}

/// The bin removes an uploaded cover: it isn't there on one the server made from the songs.
#[test]
fn only_an_uploaded_cover_has_a_bin() {
    let mut s = page(demo::navidrome_playlist());
    let id = demo::navidrome_playlist().playlist.id;
    let mut buttons = |uploaded: bool| {
        s.library.uploaded_covers = uploaded.then(|| id.clone()).into_iter().collect();
        let _gpu = common::gpu();
        let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
        for (x, y) in (0..60).flat_map(|x| (0..50).map(move |y| (x, y))) {
            ui.point_at(iced::Point::new(240.0 + 10.0 * x as f32, 10.0 * y as f32));
            let _ = ui.simulate(iced_test::simulator::click());
        }
        let clicked: Vec<Message> = ui.into_messages().collect();
        let has = |f: fn(&P) -> bool| clicked.iter().any(|m| matches!(m, Message::PlaylistPage(p) if f(p)));
        (has(|p| matches!(p, P::CoverPick)), has(|p| matches!(p, P::CoverDelete)))
    };
    assert_eq!((buttons(false), buttons(true)), ((true, false), (true, true)));
}

#[test]
fn the_list_page_shows_playlists_searches_and_sorts() {
    let mut s = boot();
    let _ = s.update(Message::Navigate(Route::Playlists));
    without_sidebar(&mut s);
    for t in ["Playlists", "Road trip", "Gym", "Create playlist", "Search"] {
        assert!(has_text(&s, t), "missing {t}");
    }
    assert_eq!(s.playlist_page.list.len(), 6);
    let _ = s.update(Message::PlaylistPage(P::ListSearch("amy".into())));
    assert_eq!(s.playlist_page.list.len(), 2);
    let _ = s.update(Message::PlaylistPage(P::ListSearch(String::new())));
    let _ = s.update(Message::PlaylistPage(P::ListSort(listen::app::playlists::PlaylistSort::SongCount)));
    assert_eq!(s.playlist_page.list[0].name, "Old favourites");
}

#[test]
fn create_dialog_submits_and_waits_for_the_server() {
    let mut s = boot();
    let _ = s.update(Message::Navigate(Route::Playlists));
    let _ = click_text(&mut s, "Create playlist");
    assert!(matches!(s.overlay.modal, Some(Modal::Custom(_))));
    let _ = s.update(Message::PlaylistPage(P::FormName("Summer".into())));
    let _ = s.update(Message::PlaylistPage(P::FormComment("sun".into())));
    let _ = s.update(Message::PlaylistPage(P::FormPublic(true)));
    let _ = s.update(Message::PlaylistPage(P::FormSubmit));
    assert!(s.playlist_page.form.as_ref().is_some_and(|f| f.busy));
}

#[test]
fn search_and_sort_keep_positions() {
    let mut s = page(demo::navidrome_playlist());
    assert_eq!(titles(&s).len(), 10);
    let _ = s.update(Message::PlaylistPage(P::Search("lantern".into())));
    // "Lanterns" is in the playlist twice.
    assert_eq!(s.playlist_page.pos, [1, 5]);
    let _ = s.update(Message::PlaylistPage(P::Search(String::new())));
    let _ = s.update(Message::PlaylistPage(P::Sort(TrackSort::Name)));
    let names = titles(&s);
    let mut sorted = names.clone();
    sorted.sort_by_key(|n| n.to_lowercase());
    assert_eq!(names, sorted);
}

#[test]
fn edit_mode_reorders_and_saves_after_a_confirmation() {
    let mut s = page(demo::navidrome_playlist());
    let before = titles(&s);
    let _ = click_text(&mut s, "Edit");
    assert!(s.playlist_page.edit.is_some());
    assert!(has_text(&s, "Save and replace") && has_text(&s, "Cancel"));
    let _ = s.update(Message::PlaylistDragStart(4));
    let _ =
        s.update(Message::List(listen::app::list::ListMsg::Hover(ListId::Playlist("nd-pl-road".into()), 0)));
    let _ = s.update(Message::PlaylistDragEnd);
    let moved = titles(&s);
    assert_eq!(moved[0], before[4]);
    // Cancel throws it away.
    let _ = click_text(&mut s, "Cancel");
    assert_eq!(titles(&s), before);
    // Again, and save: a confirm dialog first.
    let _ = s.update(Message::PlaylistPage(P::EditStart));
    let _ = s.update(Message::PlaylistDragStart(4));
    let _ = s.update(Message::PlaylistDragOver(0));
    let _ = s.update(Message::PlaylistDragEnd);
    let _ = click_text(&mut s, "Save and replace");
    assert!(matches!(s.overlay.modal, Some(Modal::Confirm(_))));
    let task_msgs = s.update(Message::Overlay(OverlayMsg::Confirmed));
    drop(task_msgs);
    let _ = s.update(Message::PlaylistPage(P::EditSaved("nd-pl-road".into(), Ok(()))));
    assert!(s.playlist_page.edit.is_none());
    assert_eq!(s.library.playlist.as_ref().unwrap().songs[0].title, before[4]);
}

#[test]
fn remove_asks_first_and_drops_the_songs() {
    let mut s = page(demo::navidrome_playlist());
    let list = ListId::Playlist("nd-pl-road".into());
    let gone = s.playlist_rows("nd-pl-road")[2].title.clone();
    s.lists.entry(&list).selection.set_only(2);
    let song = s.playlist_rows("nd-pl-road")[2].clone();
    let _ = s.update(Message::Menu(MenuMsg::OpenIn {
        target: MenuTarget::song(&song),
        at: None,
        list: list.clone(),
    }));
    // The entry is offered inside an editable playlist.
    let entries = listen::app::menu::entries(&s, s.menu.as_ref().unwrap());
    let remove = entries.iter().find(|e| e.label == "Remove from playlist").expect("entry");
    let listen::app::menu::EntryKind::Action(action) = &remove.kind else { panic!() };
    let _ = s.update(Message::Menu(MenuMsg::Do(action.clone())));
    assert!(matches!(s.overlay.modal, Some(Modal::Confirm(_))));
    let _ = s.update(Message::Overlay(OverlayMsg::Confirmed));
    // The row goes at once, before the server answers.
    assert_eq!(s.library.playlist.as_ref().unwrap().songs.len(), 9);
    assert!(!titles(&s).contains(&gone));
}

#[test]
fn picker_searches_and_pins_the_recent_playlist() {
    let mut s = boot();
    let song = demo::album_songs(1)[0].clone();
    let _ = s.update(Message::Menu(MenuMsg::Open(MenuTarget::song(&song))));
    let _ = s.update(Message::Menu(MenuMsg::Do(MenuAction::ChoosePlaylist)));
    s.playlist_page.recent.insert(song.server_id.clone(), "nd-pl-chill".into());
    if let Some(m) = s.menu.as_mut() {
        m.page = MenuPage::Playlists {
            list: Some(Ok(demo::playlists())),
            new_name: String::new(),
            search: String::new(),
        };
    }
    assert!(has_text(&s, "Chill evenings") && has_text(&s, "Skip duplicates"));
    let _ = s.update(Message::PlaylistPage(P::PickerSearch("gym".into())));
    let Some(MenuPage::Playlists { search, .. }) = s.menu.as_ref().map(|m| &m.page) else { panic!() };
    assert_eq!(search, "gym");
    let all = demo::playlists();
    let shown = listen::app::playlists::picker::ordered(&all, search, Some("nd-pl-chill"));
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].name, "Gym");
    // Without a search the recent playlist comes first.
    let pinned = listen::app::playlists::picker::ordered(&all, "", Some("nd-pl-chill"));
    assert_eq!(pinned[0].id, "nd-pl-chill");
    let _ = s.update(Message::PlaylistPage(P::SkipDuplicates(true)));
    assert!(s.config.settings.lists.skip_duplicates);
}

/// Every button of the header can be clicked, however long the name and narrow the page.
#[test]
fn the_header_keeps_its_buttons_in_a_narrow_window() {
    let long = "A rather long name of a playlist for the evening ".repeat(4);
    for (width, queue) in [(1700.0, false), (1400.0, true), (1200.0, false), (900.0, false), (780.0, false)] {
        for name in ["Night Drive", &long] {
            let mut detail = demo::navidrome_playlist();
            (detail.playlist.name, detail.playlist.description) = (name.into(), None);
            let mut s = page(detail);
            let _ = s.update(Message::WindowResized(iced::Size::new(width, 900.0)));
            s.show_queue = queue;
            let left = s.config.settings.sidebar.width + 5.0;
            let clicked = common::clicks(&s, left..left + s.page_width(), 30.0..560.0);
            let has = |what: &str, f: &dyn Fn(&P) -> bool| {
                let there = clicked.iter().any(|m| matches!(m, Message::PlaylistPage(p) if f(p)));
                assert!(there, "{what} is not there at {width} px, queue {queue}: {name}");
            };
            use listen::app::album_page::PagePlay;
            has("Play", &|p| matches!(p, P::Play(PagePlay::Now)));
            has("Add next", &|p| matches!(p, P::Play(PagePlay::Next)));
            has("Add last", &|p| matches!(p, P::Play(PagePlay::Last)));
            has("More play options", &|p| matches!(p, P::TogglePlayMenu));
            has("More options", &|p| matches!(p, P::More(_)));
            has("Tracks", &|p| matches!(p, P::Target(_)));
            has("Refresh", &|p| matches!(p, P::Refresh));
            has("Edit", &|p| matches!(p, P::EditStart));
            has("Collapse", &|p| matches!(p, P::ToggleCollapsed));
        }
    }
}
