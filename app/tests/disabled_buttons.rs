//! A button that does nothing right now looks like it.

mod common;

use iced_test::selector::Candidate;
use iced_test::simulator::Simulator;
use listen::Args;
use listen::app::{Listen, Message, Route};
use listen_core::settings::SettingsTab;

const SIZE: iced::Size = iced::Size::new(1100.0, 1300.0);

/// How bright (0 to 255) the brightest pixel of each of the labels is.
fn brightness<const N: usize>(s: &Listen, name: &str, labels: [&str; N]) -> [u8; N] {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), SIZE, s.view());
    let boxes = labels.map(|text| {
        // The last one of that name: the buttons follow the texts that mention them.
        let mut last = None;
        let mut n = 0;
        while let Ok(b) = {
            let mut skip = n;
            let text = text.to_string();
            ui.find(move |c: Candidate<'_>| match c {
                Candidate::Text { content, visible_bounds: Some(b), .. } if content == text => {
                    if skip == 0 {
                        return Some(b);
                    }
                    skip -= 1;
                    None
                }
                _ => None,
            })
        } {
            last = Some(b);
            n += 1;
        }
        last.unwrap_or_else(|| panic!("{name}: no {text:?}"))
    });
    let img = common::pixels(&ui.snapshot(&iced::Theme::Dark).unwrap(), name);
    let scale = img.width() as f32 / SIZE.width;
    boxes.map(|b| {
        let range = |from: f32, len: f32| (from * scale) as u32..((from + len) * scale) as u32;
        range(b.x, b.width)
            .flat_map(|x| range(b.y, b.height).map(move |y| (x, y)))
            .map(|(x, y)| {
                let p = img.get_pixel(x, y);
                ((u32::from(p[0]) + u32::from(p[1]) + u32::from(p[2])) / 3) as u8
            })
            .max()
            .unwrap()
    })
}

#[test]
fn a_button_without_effect_is_dimmed() {
    let args =
        |onboarding| Args { demo: true, onboarding, theme: Some("tokyoNight".into()), ..Args::default() };
    let (mut s, _) = Listen::boot(&args(true));
    let _ = s.update(Message::WindowResized(SIZE));
    let [skip, back] = brightness(&s, "disabled-onboarding", ["Skip setup", "Back"]);
    assert!(back + 40 < skip, "the first step has no Back: {back} against {skip}");

    let (mut s, _) = Listen::boot(&args(false));
    let _ = s.update(Message::WindowResized(SIZE));
    let _ = s.update(Message::Navigate(Route::Settings));
    s.config.settings.settings_tab = SettingsTab::Advanced;
    // Without a file name there is nothing to import. (Searching keeps the section on the screen.)
    let _ = s.update(Message::Shell(listen::app::settings_shell::ShellMsg::Search("Import settings".into())));
    let row = brightness(&s, "disabled-settings", ["Reset to default", "Import"]);
    assert!(row[1] + 40 < row[0], "Import has no file yet: {row:?}");

    // While YouTube Music connects, neither the browser found first nor another one can be pressed.
    use listen_ytmusic::browser::{Engine, Profile};
    let profile = |browser: &str| Profile {
        browser: browser.into(),
        profile: "Default".into(),
        engine: Engine::Chromium,
        cookies: Default::default(),
        keyring_apps: Vec::new(),
        page_id: None,
        channel: None,
    };
    let (mut s, _) =
        Listen::boot(&Args { ephemeral: true, theme: Some("tokyoNight".into()), ..Args::default() });
    let _ = s.update(Message::WindowResized(SIZE));
    let _ = s.update(Message::AddServer);
    s.login.kind = listen_core::model::SourceKind::YouTubeMusic;
    s.login.browser = Some(Ok(profile("Brave")));
    s.login.browsers = vec![(profile("Brave"), Ok(())), (profile("Vivaldi"), Ok(()))];
    s.login.show_browsers = true;
    let ready = brightness(&s, "disabled-login-ready", ["Sign in with Brave", "Vivaldi"]);
    s.login.busy = true;
    let busy = brightness(&s, "disabled-login-busy", ["Connecting…", "Vivaldi"]);
    for (ready, busy) in ready.into_iter().zip(busy) {
        assert!(busy < ready - 40, "the sign-in while it connects: {busy} against {ready}");
    }
}

#[test]
fn the_lyrics_search_has_nothing_to_apply_before_a_result_is_picked() {
    let (mut s, _) = Listen::boot(&Args { demo: true, theme: Some("tokyoNight".into()), ..Args::default() });
    let _ = s.update(Message::WindowResized(SIZE));
    let _ = s.update(Message::Lyrics(listen::app::lyrics_state::LyricsMsg::SearchOpen));
    let [close, export, apply] = brightness(&s, "disabled-lyrics", ["Close", "Export", "Apply"]);
    assert!(export + 40 < close && apply + 20 < close, "{export} and {apply} against {close}");
}

/// Where in the player bar a press sends `wanted`.
fn glyph_at(s: &Listen, wanted: fn(&Message) -> bool) -> (f32, f32) {
    use iced::mouse::{Button, Event};
    let size = s.window_size;
    let _gpu = common::gpu();
    for y in [size.height - 40.0, size.height - 65.0] {
        for x in (10..size.width as u32).step_by(18) {
            let at = (x as f32, y);
            let mut ui = Simulator::with_size(common::iced_settings(), size, s.view());
            ui.point_at(at);
            let _ = ui.simulate(
                [Event::ButtonPressed(Button::Left), Event::ButtonReleased(Button::Left)]
                    .map(iced::Event::Mouse),
            );
            if ui.into_messages().any(|m| wanted(&m)) {
                return at;
            }
        }
    }
    panic!("no such button");
}

/// How bright the brightest pixel around `at` is.
fn brightest(s: &Listen, at: (f32, f32), name: &str) -> u8 {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
    let img = common::pixels(&ui.snapshot(&iced::Theme::Dark).unwrap(), name);
    let scale = img.width() as f32 / s.window_size.width;
    let around = |c: f32| ((c - 12.0) * scale) as u32..((c + 12.0) * scale) as u32;
    around(at.0)
        .flat_map(|x| around(at.1).map(move |y| (x, y)))
        .map(|(x, y)| img.get_pixel(x, y)[1])
        .max()
        .unwrap()
}

#[test]
fn the_heart_is_dimmed_when_the_queue_is_empty() {
    let (mut s, _) = Listen::boot(&Args { demo: true, theme: Some("tokyoNight".into()), ..Args::default() });
    let _ = s.update(Message::WindowResized(iced::Size::new(1400.0, 700.0)));
    s.queue.set(listen::demo::album_songs(0), 1);
    if let Some(i) = s.queue.current_mut() {
        i.song.favorite = false;
    }
    let at = glyph_at(&s, |m| matches!(m, Message::ToggleFavorite));
    let song = brightest(&s, at, "disabled-heart");
    s.queue.clear();
    let empty = brightest(&s, at, "disabled-heart");
    assert!(empty.saturating_add(60) < song, "{empty} against {song}");
}

#[test]
fn a_station_dims_the_buttons_that_do_nothing_with_it() {
    for (width, name) in [(1400.0, "disabled-station-wide"), (600.0, "disabled-station-narrow")] {
        let (mut s, _) =
            Listen::boot(&Args { demo: true, theme: Some("tokyoNight".into()), ..Args::default() });
        let size = iced::Size::new(width, 700.0);
        s.queue.set(listen::demo::album_songs(0), 1);
        let _ = s.update(Message::WindowResized(size));
        let at = glyph_at(&s, |m| matches!(m, Message::Next | Message::NextClick));
        let song = brightest(&s, at, name);
        s.radio.active = Some(listen::app::radio::ActiveStation {
            station: listen_source::InternetRadio {
                id: "r".into(),
                name: "Station".into(),
                stream_url: "https://radio.example/live".into(),
                home_page_url: None,
                image_id: None,
            },
            title: None,
        });
        let station = brightest(&s, at, name);
        assert!(station.saturating_add(60) < song, "{name}: {station} against {song}");
    }
}
