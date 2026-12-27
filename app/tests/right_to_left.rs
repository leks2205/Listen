//! Arabic and Hebrew: a one-row text with an alignment of its own is drawn where it belongs (iced 0.14 draws
//! it beside its box, see `ui::aligned`).
//!
//! One test only: the language is process-wide, and the tests of a binary run in parallel.

mod common;

use iced_test::selector::Candidate;
use iced_test::simulator::Simulator;
use listen::app::{FullscreenTab, Listen, Message};
use listen::{Args, demo};
use listen_core::model::Lyrics;

const SIZE: iced::Size = iced::Size::new(1300.0, 1400.0);

fn boot(lyrics_tab: bool) -> Listen {
    let (mut s, _) = Listen::boot(&Args {
        demo: true,
        show_queue: true,
        theme: Some("tokyoNight".into()),
        ..Args::default()
    });
    // A demo starts in English.
    listen::i18n::set_language("ar");
    let _ = s.update(Message::WindowResized(SIZE));
    s.queue.set(demo::album_songs(0), 0);
    s.config.settings.lyrics.opacity_non_active = 1.0;
    if lyrics_tab {
        let _ = s.update(Message::OpenFullscreenTab(FullscreenTab::Lyrics));
    }
    s
}

fn with_lyrics(lrc: &str, alignment: &str) -> Listen {
    let mut s = boot(true);
    let lyrics: Lyrics = listen_lyrics::parse_lrc(lrc);
    let id = s.queue.current().unwrap().song.id.clone();
    let _ = s.update(Message::LyricsLoaded(id, Some(lyrics)));
    s.config.settings.lyrics.alignment = alignment.into();
    s
}

/// The boxes of the visible texts `texts`, from one render, and the picture of it.
fn picture(s: &Listen, name: &str, texts: &[&str]) -> (Vec<iced::Rectangle>, image::RgbaImage) {
    picture_of(s.view(), name, texts)
}

fn picture_of(
    view: iced::Element<'_, Message>,
    name: &str,
    texts: &[&str],
) -> (Vec<iced::Rectangle>, image::RgbaImage) {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), SIZE, view);
    let boxes = texts
        .iter()
        .map(|text| {
            let wanted = text.to_string();
            ui.find(move |c: Candidate<'_>| match c {
                Candidate::Text { content, visible_bounds: Some(b), .. } if content == wanted => Some(b),
                _ => None,
            })
            .unwrap_or_else(|_| panic!("{name}: {text:?} is not in the window"))
        })
        .collect();
    let snapshot = ui.snapshot(&iced::Theme::Dark).unwrap();
    (boxes, common::pixels(&snapshot, name))
}

/// Left and right end of what is drawn inside `area`, in px from its left edge; `None` for an empty area.
fn ink(img: &image::RgbaImage, area: iced::Rectangle) -> Option<(f32, f32)> {
    let scale = img.width() as f32 / SIZE.width;
    let px = |v: f32| (v * scale) as u32;
    let ground = *img.get_pixel(px(area.x), px(area.y));
    let differs = |x: u32, y: u32| {
        let p = img.get_pixel(x, y);
        (0..3).map(|i| i32::from(p[i]).abs_diff(i32::from(ground[i]))).sum::<u32>() > 90
    };
    let (top, bottom) = (px(area.y), px(area.y + area.height).min(img.height()));
    let columns: Vec<u32> = (px(area.x)..px(area.x + area.width).min(img.width()))
        .filter(|x| (top..bottom).any(|y| differs(*x, y)))
        .collect();
    let to = |x: u32| x as f32 / scale - area.x;
    Some((to(*columns.first()?), to(*columns.last()?)))
}

#[derive(Clone, Copy)]
enum At {
    Left,
    Centre,
    Right,
}

/// What is wrong with the drawn text in `area`, if anything.
fn misplaced(img: &image::RgbaImage, area: iced::Rectangle, at: At) -> Option<String> {
    let Some((left, right)) = ink(img, area) else { return Some("nothing is drawn".into()) };
    let (before, after) = (left, area.width - right);
    let ok = match at {
        At::Left => before < 5.0,
        At::Centre => (before - after).abs() < 8.0,
        At::Right => after < 5.0,
    };
    (!ok)
        .then(|| format!("{before:.0} px free before it, {after:.0} after it, in a box of {:.0}", area.width))
}

/// Where [`listen::ui::aligned::aligned`] puts a text of its own in 400 px: the free room before and after it.
fn room_around(text: &'static str, align: iced::alignment::Horizontal) -> (f32, f32) {
    let _gpu = common::gpu();
    let line = listen::ui::verbatim(text, listen::ui::font(iced::font::Weight::Normal));
    let line = listen::ui::aligned::aligned(text, line, align);
    let mut ui = Simulator::with_size(common::iced_settings(), iced::Size::new(400.0, 100.0), line);
    let area = ui
        .find(|c: Candidate<'_>| match c {
            Candidate::Text { bounds, .. } => Some(bounds),
            _ => None,
        })
        .unwrap();
    (area.x, 400.0 - area.x - area.width)
}

#[test]
fn one_row_right_to_left_texts_are_drawn_in_their_place() {
    listen::i18n::set_language("ar");
    let tr = listen::i18n::tr;
    let wrong = std::cell::RefCell::new(Vec::new());
    let check = |s: &Listen, name: &str, at: At, texts: &[&str]| {
        let (boxes, img) = picture(s, name, texts);
        for (area, text) in boxes.into_iter().zip(texts) {
            if let Some(what) = misplaced(&img, area, at) {
                wrong.borrow_mut().push(format!("{name}: {text}: {what}"));
            }
        }
    };

    // The collapsed sidebar and the empty queue.
    let mut s = boot(false);
    s.queue.clear();
    let _ = s.update(Message::ToggleSidebar);
    let rail = ["Home", "Tracks", "Playlists"].map(tr);
    check(&s, "rtl-rail", At::Centre, &rail);
    let empty = [tr("The queue is empty"), tr("Drop songs, albums or playlists here to play them.")];
    check(&s, "rtl-empty-queue", At::Centre, &empty);

    // Lyrics: no lyrics, then one-row and wrapped lines in every alignment, and word by word.
    let mut s = boot(true);
    s.lyrics = None;
    s.lyrics_loading = false;
    check(&s, "rtl-no-lyrics", At::Centre, &[tr("No lyrics found for this song.")]);
    s.lyrics_loading = true;
    check(&s, "rtl-lyrics-loading", At::Centre, &[tr("Looking for lyrics…")]);
    let short = "مرحبا بالعالم";
    let long = "هذا سطر طويل جدا من كلمات الأغنية لا يتسع له صف واحد في اللوحة ولذلك ينتقل إلى الصف التالي \
                ثم إلى صف آخر بعده";
    let lrc = format!("[00:00.00]{short}\n[00:05.00]שלום עולם\n[00:09.00]{long}");
    for (alignment, at) in [("center", At::Centre), ("left", At::Right), ("right", At::Right)] {
        let s = with_lyrics(&lrc, alignment);
        check(&s, &format!("rtl-lyrics-{alignment}"), at, &[short, "שלום עולם", long]);
    }
    // A left-to-right line keeps its place.
    let s = with_lyrics("[00:00.00]Neon lights\n[00:05.00]across the bay", "left");
    check(&s, "rtl-lyrics-latin", At::Left, &["Neon lights", "across the bay"]);
    // The words of a karaoke line are one rich text without a text of its own: it takes the plain line's place.
    let (boxes, _) = picture(&with_lyrics(&format!("[00:00.00]{short}"), "center"), "rtl-karaoke", &[short]);
    let words = "[00:00.00]<00:00.00>مرحبا <00:02.00>بالعالم";
    let (_, img) = picture(&with_lyrics(words, "center"), "rtl-karaoke", &[]);
    if let Some(what) = misplaced(&img, boxes[0], At::Centre) {
        wrong.borrow_mut().push(format!("karaoke: {what}"));
    }

    // The full-screen player: a title over several lines, and the About tab.
    let mut s = boot(true);
    let mut song = demo::album_songs(0)[0].clone();
    song.title = "أغنية جديدة".into();
    s.queue.set(vec![song], 0);
    s.config.settings.fullscreen.title_display = listen_core::settings::TitleDisplay::MultiLine;
    check(&s, "rtl-title", At::Centre, &["أغنية جديدة"]);
    let _ = s.update(Message::FullscreenTab(FullscreenTab::About));
    s.queue.clear();
    let nothing = tr("Nothing is playing.");
    check(&s, "rtl-nothing-playing", At::Centre, &[nothing]);
    // The tab on its own: without a song the player shows that text in its place.
    let (boxes, img) = picture_of(listen::ui::fullscreen::about::view(&s), "rtl-about", &[nothing]);
    if let Some(what) = misplaced(&img, boxes[0], At::Centre) {
        wrong.borrow_mut().push(format!("the About tab: {what}"));
    }

    // A paragraph with Latin words stays inside its room, at every width.
    let hint = tr(
        "The free tier is enough for normal listening. Outside the EU, UK and Switzerland, Google may use \
                   what Listen sends on the free tier (song titles and the DJ's lines) to improve its models.",
    );
    for width in (300..=700).step_by(20).map(|w| w as f32) {
        let text = listen::ui::wrapped(hint, 13.0, iced::Color::WHITE);
        let text = iced::widget::container(listen::ui::aligned::fitted(hint, text)).width(width);
        let (_, img) = picture_of(text.into(), "rtl-paragraph", &[]);
        let beside = iced::Rectangle::new(iced::Point::new(width + 1.0, 0.0), iced::Size::new(200.0, 200.0));
        let inside = iced::Rectangle::new(iced::Point::ORIGIN, iced::Size::new(width, 200.0));
        if ink(&img, inside).is_none() || ink(&img, beside).is_some() {
            wrong.borrow_mut().push(format!("a paragraph is missing or wider than its {width} px"));
        }
    }

    // The boxes themselves are where they belong.
    use iced::alignment::Horizontal;
    for text in ["Neon lights", short, "שלום עולם"] {
        let (before, after) = room_around(text, Horizontal::Center);
        assert!((before - after).abs() < 1.5 && before > 100.0, "{text}: {before} {after}");
        assert!(room_around(text, Horizontal::Left).0 < 1.0, "{text}");
        assert!(room_around(text, Horizontal::Right).1 < 1.0, "{text}");
    }

    listen::i18n::set_language("en");
    let wrong = wrong.into_inner();
    assert!(wrong.is_empty(), "{wrong:#?}");
}
