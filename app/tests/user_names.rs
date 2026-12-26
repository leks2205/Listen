//! What the library calls its albums, artists, genres and folders is shown as it is, also where the name is
//! a word of the user interface ("Unknown") and Listen speaks another language.
//!
//! One test only: the language is process-wide, and the tests of a binary run in parallel.

mod common;

use iced_test::selector::Candidate;
use iced_test::simulator::Simulator;
use listen::Args;
use listen::app::library_extra::ExtraMsg;
use listen::app::list::{ConfigEdit, ListId, ListMsg};
use listen::app::{Listen, Message, PlaylistDetail, Route};
use listen_core::model::{Album, Artist, ArtistRef, ServerId, Song, SourceKind};
use listen_core::settings::{CardSize, ColumnId, DisplayType, GenreTarget};

const NAME: &str = "Unknown";
const TRANSLATED: &str = "Unbekannt";

fn boot() -> Listen {
    let (mut s, _) = Listen::boot(&Args {
        demo: true,
        ephemeral: true,
        theme: Some("tokyoNight".into()),
        ..Args::default()
    });
    // A demo starts in English.
    listen::i18n::set_language("de");
    let _ = s.update(Message::WindowResized(iced::Size::new(1600.0, 950.0)));
    s
}

fn refs(artists: &mut [ArtistRef]) {
    artists.iter_mut().for_each(|a| a.name = NAME.into());
}

fn song(s: &mut Song) {
    s.title = NAME.into();
    s.album = Some(NAME.into());
    s.genres = vec![NAME.into()];
    refs(&mut s.artists);
    refs(&mut s.album_artists);
}

fn album(a: &mut Album) {
    a.name = NAME.into();
    a.genres = vec![NAME.into()];
    refs(&mut a.album_artists);
    a.songs.iter_mut().for_each(song);
}

/// The demo library has no list of artists.
fn artist() -> Artist {
    Artist {
        id: "ar".into(),
        server_id: ServerId("demo".into()),
        source: SourceKind::Subsonic,
        name: NAME.into(),
        image: None,
        album_count: Some(1),
        song_count: Some(9),
        favorite: false,
        biography: None,
        similar: vec![],
        rating: None,
    }
}

/// Everything that is loaded gets the name.
fn rename(s: &mut Listen) {
    let l = &mut s.library;
    l.albums.iter_mut().for_each(album);
    l.songs.iter_mut().chain(&mut l.favorites).for_each(song);
    l.artists.rows = vec![artist()];
    l.album.iter_mut().for_each(album);
    l.playlists.iter_mut().for_each(|p| p.name = NAME.into());
    if let Some(d) = &mut l.playlist {
        d.playlist.name = NAME.into();
        d.playlist.owner = Some(NAME.into());
        d.songs.iter_mut().for_each(song);
    }
    let x = &mut s.extra;
    x.genres_view.iter_mut().for_each(|g| g.name = NAME.into());
    if let Some(g) = &mut x.genre {
        g.albums.iter_mut().for_each(album);
        g.songs.iter_mut().for_each(song);
    }
    if let Some(f) = &mut x.folder {
        f.name = NAME.into();
        f.folders.iter_mut().for_each(|f| f.name = NAME.into());
        f.songs.iter_mut().for_each(song);
    }
}

/// How many texts of the window hold the name, and how many its translation.
fn count(s: &Listen) -> (usize, usize) {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), iced::Size::new(1600.0, 950.0), s.view());
    let mut found = (0, 0);
    let _ = ui.find(|c: Candidate<'_>| {
        if let Candidate::Text { content, .. } = c {
            found.0 += usize::from(content.contains(NAME));
            found.1 += usize::from(content.contains(TRANSLATED));
        }
        None::<()>
    });
    found
}

fn check(s: &mut Listen, what: &str, wrong: &mut Vec<String>) {
    rename(s);
    let (plain, translated) = count(s);
    if translated > 0 || plain == 0 {
        wrong.push(format!("{what}: {translated} translated, {plain} as they are"));
    }
}

#[test]
fn names_that_are_words_of_the_interface_stay_untranslated() {
    let mut wrong = Vec::new();
    let mut s = boot();
    let config = |s: &mut Listen, id: &ListId, edit: ConfigEdit| {
        let _ = s.update(Message::List(ListMsg::Config(id.clone(), edit)));
    };
    for (what, route, id) in [
        ("tracks", Route::Tracks, ListId::Songs),
        ("albums", Route::Albums, ListId::Albums),
        ("artists", Route::Artists, ListId::Artists),
        ("genres", Route::Genres, ListId::Genres),
        ("genre page", Route::Genre(NAME.into()), ListId::Genre(NAME.into())),
        ("folder", Route::Folder(Some(listen::demo::albums()[0].id.clone())), ListId::Folder),
        ("album page", Route::Album(listen::demo::albums()[0].id.clone()), ListId::Album("x".into())),
    ] {
        let _ = s.update(Message::Navigate(route));
        check(&mut s, what, &mut wrong);
        for (look, display) in
            [("table", DisplayType::Table), ("cards", DisplayType::Grid), ("details", DisplayType::Detail)]
        {
            config(&mut s, &id, ConfigEdit::Display(display));
            check(&mut s, &format!("{what} as {look}"), &mut wrong);
        }
        config(&mut s, &id, ConfigEdit::Display(DisplayType::Grid));
        config(&mut s, &id, ConfigEdit::CardSize(CardSize::Compact));
        check(&mut s, &format!("{what} as small cards"), &mut wrong);
        config(&mut s, &id, ConfigEdit::Display(DisplayType::Table));
        for column in [ColumnId::Title, ColumnId::GenreBadge, ColumnId::AlbumGroup, ColumnId::AlbumArtists] {
            config(&mut s, &id, ConfigEdit::ColumnEnabled(column, true));
        }
        check(&mut s, &format!("{what} with more columns"), &mut wrong);
    }
    let _ = s.update(Message::Navigate(Route::Genre(NAME.into())));
    let _ = s.update(Message::Extra(ExtraMsg::GenreTarget(GenreTarget::Tracks)));
    check(&mut s, "genre page, tracks", &mut wrong);
    let mut playlist = listen::demo::playlists().remove(0);
    playlist.name = NAME.into();
    let detail = PlaylistDetail { songs: listen::demo::album_songs(0), playlist };
    let _ = s.update(Message::Navigate(Route::Playlist(detail.playlist.id.clone())));
    let _ = s.update(Message::PlaylistLoaded(Ok(detail)));
    check(&mut s, "playlist", &mut wrong);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // The counts under a card are Listen's own words.
    let _ = s.update(Message::Navigate(Route::Artists));
    rename(&mut s);
    config(&mut s, &ListId::Artists, ConfigEdit::Display(DisplayType::Grid));
    config(&mut s, &ListId::Artists, ConfigEdit::CardSize(CardSize::Default));
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), iced::Size::new(1600.0, 950.0), s.view());
    assert!(ui.find("1 Album").is_ok(), "the count under a card is translated");
}
