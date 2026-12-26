//! The settings in the narrowest window (480 px), in English and in German.
//!
//! One test only: the language is process-wide, and the tests of a binary run in parallel.

mod common;

use iced_test::selector::Candidate;
use iced_test::simulator::Simulator;
use listen::Args;
use listen::app::{Listen, Message, Route};
use listen::i18n::set_language;
use listen_core::settings::SettingsTab;
use std::sync::{Arc, Mutex};

const WIDE: iced::Size = iced::Size::new(1900.0, 900.0);
const NARROW: iced::Size = iced::Size::new(480.0, 900.0);

fn page(size: iced::Size, tab: SettingsTab) -> Listen {
    let (mut s, _) = Listen::boot(&Args { demo: true, ..Args::default() });
    s.queue.clear(); // the player bar shortens a title
    let _ = s.update(Message::WindowResized(size));
    let _ = s.update(Message::Navigate(Route::Settings));
    s.config.settings.settings_tab = tab;
    s
}

/// Every text of the window with its box, in drawing order.
fn texts(s: &Listen) -> Vec<(String, iced::Rectangle)> {
    let _gpu = common::gpu();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
    let _ = ui.find(move |c: Candidate<'_>| -> Option<()> {
        if let Candidate::Text { content, bounds, .. } = c {
            sink.lock().unwrap().push((content.to_string(), bounds));
        }
        None
    });
    std::mem::take(&mut *seen.lock().unwrap())
}

#[test]
fn no_text_of_the_settings_is_cut_in_a_narrow_window() {
    let mut cut = Vec::new();
    for code in ["en", "de"] {
        for tab in SettingsTab::ALL {
            let show = |size| {
                let s = page(size, tab);
                set_language(code); // the demo starts in English
                texts(&s)
            };
            let (wide, narrow) = (show(WIDE), show(NARROW));
            for (text, now) in narrow {
                // A text that wrapped is taller; one on a single row must be as wide as it is with room. Not
                // for sentences, which wrap with room, too.
                if text.chars().count() > 60 {
                    continue;
                }
                let natural = wide.iter().filter(|(t, _)| *t == text).map(|(_, b)| b);
                // (A text box may be wider than its text: then the estimated width of the text counts.)
                let whole = |b: &iced::Rectangle| {
                    let needed = b.width.min(listen::ui::text_px(&text, b.height / 1.3) * 0.9);
                    now.height > b.height + 1.0 || now.width + 1.0 >= needed
                };
                let mut natural = natural.peekable();
                if natural.peek().is_some() && !natural.any(whole) {
                    cut.push(format!("{code} {tab:?}: {text:?} has {} px", now.width));
                }
            }
        }
    }

    // A theme with a long name leaves the text beside the picker its room, too.
    set_language("de");
    let mut s = page(iced::Size::new(1200.0, 900.0), SettingsTab::General);
    s.config.settings.appearance.follow_system_theme = false;
    set_language("de");
    let name = "A theme with a very long name that somebody gave to a file in the themes folder once";
    let file = serde_json::json!({ "name": name, "colors": { "bogus": "#fff", "surface": "nope" } });
    let files = std::collections::BTreeMap::from([("long".to_string(), file)]);
    let (themes, _) = listen_core::theme::custom::resolve_all(&files);
    let before = texts(&s);
    s.appearance.loaded = Arc::new(listen_core::theme::custom::Loaded { themes, ..Default::default() });
    s.config.settings.appearance.theme = "long".into();
    let after = texts(&s);
    for (text, now) in &after {
        if let Some((_, b)) = before.iter().find(|(t, _)| t == text && t.chars().count() > 60)
            && now.height > b.height + 1.0
        {
            cut.push(format!("long theme name: {text:?} went from {} to {} px high", b.height, now.height));
        }
    }

    // The names of the built-in themes fit into the picker, which cuts a longer one without a sign of it.
    let width = |pick: iced::Element<'_, Message>| {
        let _gpu = common::gpu();
        let beside = iced::widget::row![pick, iced::widget::text("|")];
        let mut ui = Simulator::with_size(common::iced_settings(), WIDE, beside);
        ui.find("|").unwrap().bounds().x
    };
    {
        use listen::app::Setting;
        use listen::ui::settings::appearance::{theme_options, theme_pick};
        let (s, _) = Listen::boot(&Args { demo: true, ..Args::default() });
        let options = theme_options(&s);
        let has = width(theme_pick(&s, "nord", Setting::Theme));
        let any = options.first().cloned();
        let needs = width(iced::widget::pick_list(options, any, |_| Message::Noop).into());
        if has < needs {
            cut.push(format!("the theme picker is {has} px wide, its longest name needs {needs}"));
        }
        set_language("de");
    }

    // The notes about that theme are in the language of the app.
    for note in ["unbekannte Farbe „bogus“ ignoriert", "Ungültige Farbe für „surface“ verworfen: \"nope\""]
    {
        if !after.iter().any(|(t, _)| t.contains(note)) {
            cut.push(format!("no {note:?}"));
        }
    }
    set_language("en");
    assert!(cut.is_empty(), "{cut:#?}");
}
