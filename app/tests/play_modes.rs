//! The play-mode cycle (Off -> Shuffle -> Auto-DJ -> AI DJ) from every control, and its effects.

mod common;

use iced::mouse::{Button, Event as MouseEvent};
use iced_test::simulator::Simulator;
use listen::app::play_mode::PlayMode;
use listen::app::{Listen, Message};
use listen::{Args, demo};

fn state() -> Listen {
    let (mut s, _) = Listen::boot(&Args {
        demo: true,
        show_queue: true,
        theme: Some("tokyoNight".into()),
        ..Args::default()
    });
    s.config.settings.auto_dj.enabled = false; // on by default; start in Off
    s.queue.set(demo::album_songs(0), 0);
    let _ = s.update(Message::WindowResized(iced::Size::new(1600.0, 950.0)));
    s
}

fn feed(s: &mut Listen, messages: Vec<Message>) {
    for m in messages {
        let _ = s.update(m);
    }
}

fn click_text(s: &mut Listen, text: &str) {
    let messages: Vec<Message> = {
        let _gpu = common::gpu();
        let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
        ui.click(text).unwrap_or_else(|e| panic!("no {text:?}: {e:?}"));
        ui.into_messages().collect()
    };
    feed(s, messages);
}

/// What a press at `at` sends; the state is not changed.
fn press_at(s: &Listen, at: (f32, f32)) -> Vec<Message> {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
    ui.point_at(at);
    let _ = ui.simulate([
        iced::Event::Mouse(MouseEvent::ButtonPressed(Button::Left)),
        iced::Event::Mouse(MouseEvent::ButtonReleased(Button::Left)),
    ]);
    ui.into_messages().collect()
}

fn click_at(s: &mut Listen, at: (f32, f32)) {
    let messages = press_at(s, at);
    feed(s, messages);
}

/// Finds the shuffle button by pressing along the player bar's centre row (no press reaches the state).
fn find_bar_button(s: &Listen) -> (f32, f32) {
    find_in_bar(s, |m| matches!(m, Message::ToggleShuffle)).expect("the player bar has a shuffle button")
}

fn find_in_bar(s: &Listen, sends: fn(&Message) -> bool) -> Option<(f32, f32)> {
    for dy in [30.0, 45.0, 60.0, 20.0] {
        let y = s.window_size.height - dy;
        for x in (300..1300).step_by(12) {
            let at = (x as f32, y);
            if press_at(s, at).iter().any(sends) {
                return Some(at);
            }
        }
    }
    None
}

#[test]
fn the_player_bar_button_cycles_the_modes() {
    let mut s = state();
    let at = find_bar_button(&s);
    let mut seen = vec![s.play_mode()];
    for _ in 0..3 {
        click_at(&mut s, at);
        seen.push(s.play_mode());
    }
    use PlayMode::*;
    assert_eq!(seen, [Off, Shuffle, AutoDj, Off]);
}

/// Mode, repeat and "Shuffle all songs" need no song, as in the queue panel; a station has none of them.
#[test]
fn the_player_bar_buttons_work_without_a_song() {
    let mut s = state();
    s.queue.clear();
    let at = find_bar_button(&s);
    click_at(&mut s, at);
    assert_eq!(s.play_mode(), PlayMode::Shuffle);
    let repeat = |m: &Message| matches!(m, Message::CycleRepeat);
    let at = find_in_bar(&s, repeat).expect("the repeat button works");
    click_at(&mut s, at);
    assert_ne!(s.queue.repeat, listen_core::queue::Repeat::Off);
    assert!(find_in_bar(&s, |m| matches!(m, Message::ShuffleAll)).is_some());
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
    assert_eq!(find_in_bar(&s, repeat), None);
    assert_eq!(find_in_bar(&s, |m| matches!(m, Message::ShuffleAll)), None);
}

/// The queue header's mode button names the current mode and each click moves to the next.
#[test]
fn the_queue_toggle_cycles_the_modes() {
    let mut s = state();
    assert_eq!(s.play_mode(), PlayMode::Off);
    click_text(&mut s, "Off");
    assert_eq!(s.play_mode(), PlayMode::Shuffle);
    assert!(s.queue.shuffle());
    click_text(&mut s, "Shuffle");
    assert_eq!(s.play_mode(), PlayMode::AutoDj);
    assert!(s.config.settings.auto_dj.enabled && !s.queue.shuffle());
    // Without a Gemini key the AI DJ is skipped.
    assert!(!s.ai_dj_available());
    click_text(&mut s, "Auto");
    assert_eq!(s.play_mode(), PlayMode::Off);
    assert!(!s.config.settings.auto_dj.enabled);
}

#[test]
fn the_hotkey_advances_the_mode() {
    let mut s = state();
    let m = s.hotkey_message("toggleShuffle");
    assert!(matches!(m, Some(Message::ToggleShuffle)));
    let _ = s.update(m.unwrap());
    assert_eq!(s.play_mode(), PlayMode::Shuffle);
    let _ = s.update(Message::ToggleShuffle);
    assert_eq!(s.play_mode(), PlayMode::AutoDj);
}

#[cfg(target_os = "linux")]
#[test]
fn mpris_shuffle_is_true_only_for_shuffle() {
    use listen::mpris::{MprisCmd, MprisMsg};
    let mut s = state();
    let _ = s.update(Message::Mpris(MprisMsg::Command(MprisCmd::Shuffle(true))));
    assert_eq!(s.play_mode(), PlayMode::Shuffle);
    let _ = s.update(Message::Mpris(MprisMsg::Command(MprisCmd::Shuffle(false))));
    assert_eq!(s.play_mode(), PlayMode::Off);
    // False while Auto-DJ runs: setting false changes nothing.
    let _ = s.update(Message::SetPlayMode(PlayMode::AutoDj));
    let _ = s.update(Message::Mpris(MprisMsg::Command(MprisCmd::Shuffle(false))));
    assert_eq!(s.play_mode(), PlayMode::AutoDj);
    // Asking for true from Auto-DJ moves to Shuffle (and so clears Auto-DJ).
    let _ = s.update(Message::Mpris(MprisMsg::Command(MprisCmd::Shuffle(true))));
    assert_eq!(s.play_mode(), PlayMode::Shuffle);
    assert!(!s.config.settings.auto_dj.enabled);
}
