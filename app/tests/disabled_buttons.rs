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
}
