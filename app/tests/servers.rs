//! Sign-in extras headlessly: LAN discovery list, option toggles, Quick
//! Connect, the edit-server dialog and the action-required page.

mod common;

use iced_test::simulator::Simulator;
use listen::Args;
use listen::app::servers::{Failure, ServersMsg};
use listen::app::{Listen, LoginMsg, Message, SourceHandle};
use listen_core::config::ServerConfig;
use listen_core::model::{ServerId, SourceKind};
use listen_jellyfin::discovery::Found;
use listen_jellyfin::quick_connect::Initiated;
use std::sync::Arc;

fn state() -> Listen {
    let (mut s, _) =
        Listen::boot(&Args { theme: Some("tokyoNight".into()), ephemeral: true, ..Args::default() });
    s.connecting = false;
    let _ = s.update(Message::WindowResized(iced::Size::new(1200.0, 800.0)));
    s
}

fn nd() -> ServerConfig {
    ServerConfig {
        id: ServerId("test-nd".into()),
        name: "Home Navidrome".into(),
        kind: SourceKind::Subsonic,
        url: "https://music.example.com".into(),
        username: "alex".into(),
    }
}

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

fn found() -> Vec<Found> {
    vec![
        Found { name: "Living room NAS".into(), url: "http://192.168.1.20:8096".into(), id: "a".into() },
        Found { name: "Cellar".into(), url: "http://192.168.1.21:8096".into(), id: "b".into() },
    ]
}

#[test]
fn discovered_servers_are_listed_and_fill_the_sign_in_form() {
    let mut s = state();
    let _ = s.update(Message::Login(LoginMsg::Kind(SourceKind::Jellyfin)));
    // Nothing found yet (the scan may already be running on a fresh config).
    assert!(!has_text(&s, "Living room NAS"));
    let _ = s.update(Message::Servers(ServersMsg::Discovered(found())));
    assert!(has_text(&s, "Found on your network"));
    assert!(has_text(&s, "Living room NAS"));

    // The second "Use" belongs to “Cellar”; the first one fills the form.
    let messages = click_text(&mut s, "Use");
    assert!(messages.iter().any(|m| matches!(m, Message::Servers(ServersMsg::UseDiscovered(_)))));
    assert_eq!(s.login.kind, SourceKind::Jellyfin);
    assert_eq!(s.login.url, "http://192.168.1.20:8096");
}

#[test]
fn a_known_server_is_not_offered_again() {
    let mut s = state();
    s.config.servers = vec![ServerConfig {
        id: ServerId("test-jf".into()),
        name: "Known".into(),
        kind: SourceKind::Jellyfin,
        url: "http://192.168.1.20:8096".into(),
        username: "me".into(),
    }];
    let _ = s.update(Message::AddServer);
    let _ = s.update(Message::Login(LoginMsg::Kind(SourceKind::Jellyfin)));
    let _ = s.update(Message::Servers(ServersMsg::Discovered(found())));
    assert!(!has_text(&s, "Living room NAS"));
    assert!(has_text(&s, "Cellar"));
}

#[test]
fn option_toggles_follow_the_server_type() {
    let mut s = state();
    assert!(has_text(&s, "Legacy authentication"));
    assert!(has_text(&s, "Ignore certificate errors"));
    assert!(!has_text(&s, "Prefer instant mix"));
    let _ = s.update(Message::Servers(ServersMsg::LegacyAuth(true)));
    let _ = s.update(Message::Servers(ServersMsg::IgnoreSsl(true)));
    assert!(s.login.options.legacy_auth && s.login.options.ignore_ssl);

    let _ = s.update(Message::Login(LoginMsg::Kind(SourceKind::Jellyfin)));
    assert!(has_text(&s, "Prefer instant mix"));
    assert!(!has_text(&s, "Legacy authentication"));
    let _ = s.update(Message::Login(LoginMsg::Kind(SourceKind::YouTubeMusic)));
    assert!(!has_text(&s, "Ignore certificate errors"));
}

#[test]
fn quick_connect_shows_the_code_and_can_be_cancelled() {
    let mut s = state();
    let _ = s.update(Message::Login(LoginMsg::Kind(SourceKind::Jellyfin)));
    // Needs the server URL first.
    let _ = s.update(Message::Servers(ServersMsg::QuickConnectStart));
    assert!(s.servers.quick_connect.is_none());
    assert!(s.login.error.is_some());

    s.login.url = "jf.example.com".into();
    let _ = s.update(Message::Servers(ServersMsg::QuickConnectStart));
    let qc = s.servers.quick_connect.clone().expect("started");
    assert_eq!(qc.url, "https://jf.example.com");
    let started = Initiated { code: "482913".into(), secret: "s3".into() };
    let _ = s.update(Message::Servers(ServersMsg::QuickConnectStarted(Ok(started))));
    assert!(has_text(&s, "482913"));

    // An answer for another request is ignored.
    let _ = s.update(Message::Servers(ServersMsg::QuickConnectPolled("old".into(), Ok(true))));
    assert!(s.servers.quick_connect.is_some());

    click_text(&mut s, "Cancel Quick Connect");
    assert!(s.servers.quick_connect.is_none());
    assert!(has_text(&s, "Sign in with Quick Connect"));
}

fn handle() -> SourceHandle {
    let source: Arc<dyn listen_source::MusicSource> = Arc::new(
        listen_subsonic::Subsonic::new(ServerId("test-nd".into()), "https://new.example.com", "alex", "x")
            .unwrap(),
    );
    SourceHandle(source)
}

#[test]
fn editing_a_server_keeps_its_id_and_replaces_the_connection() {
    let mut s = state();
    s.config.servers = vec![nd()];
    let id = ServerId("test-nd".into());
    let _ = s.update(Message::Connected(id.clone(), Ok(handle())));
    assert_eq!(s.config.active_server, Some(id.clone()));

    let _ = s.update(Message::Servers(ServersMsg::Edit(id.clone())));
    assert!(has_text(&s, "Edit server"));
    let form = s.servers.edit.clone().expect("form");
    assert_eq!((form.name.as_str(), form.username.as_str()), ("Home Navidrome", "alex"));

    let _ = s.update(Message::Servers(ServersMsg::EditName("Renamed".into())));
    let _ = s.update(Message::Servers(ServersMsg::EditUrl("https://new.example.com".into())));
    let _ = s.update(Message::Servers(ServersMsg::EditIgnoreSsl(true)));
    let mut edited = nd();
    edited.name = "Renamed".into();
    edited.url = "https://new.example.com".into();
    let _ = s.update(Message::Servers(ServersMsg::EditSaved(Ok((edited, Some("pw".into()), handle())))));

    assert_eq!(s.config.servers.len(), 1);
    assert_eq!(s.config.servers[0].id, id);
    assert_eq!(s.config.servers[0].name, "Renamed");
    assert_eq!(s.config.servers[0].url, "https://new.example.com");
    assert!(s.config.options_of(&id).ignore_ssl);
    assert!(s.servers.edit.is_none());
    assert!(s.overlay.modal.is_none(), "dialog closed");
    assert_eq!(s.config.active_server, Some(id.clone()));
    assert!(s.sources.contains_key(&id));
}

#[test]
fn a_failed_check_keeps_the_dialog_open_with_the_reason() {
    let mut s = state();
    s.config.servers = vec![nd()];
    let _ = s.update(Message::Servers(ServersMsg::Edit(ServerId("test-nd".into()))));
    let _ = s.update(Message::Servers(ServersMsg::EditSaved(Err("Wrong username or password.".into()))));
    assert!(has_text(&s, "Wrong username or password."));
    assert_eq!(s.config.servers[0].name, "Home Navidrome", "nothing saved");
}

#[test]
fn an_unreachable_server_shows_the_action_required_page() {
    let mut s = state();
    s.config.servers = vec![nd()];
    let id = ServerId("test-nd".into());
    s.config.active_server = Some(id.clone());
    let _ = s.update(Message::Connected(id.clone(), Err("timed out".into())));
    assert_eq!(
        s.action_required(),
        Some(&Failure::Unreachable { id: id.clone(), reason: "timed out".into() })
    );
    assert!(has_text(&s, "Could not reach Home Navidrome"));
    assert!(has_text(&s, "timed out"));

    // "Edit server" opens the dialog on top of the page.
    click_text(&mut s, "Edit server");
    assert!(s.servers.edit.is_some());

    // "Add a server" leaves the page for the sign-in form, and Cancel comes back.
    let _ = s.update(Message::Overlay(listen::app::overlay::OverlayMsg::CloseModal));
    click_text(&mut s, "Add a server");
    assert!(s.action_required().is_none());
    assert!(has_text(&s, "Connect to Navidrome"));
    let _ = s.update(Message::CancelAddServer);
    assert!(s.action_required().is_some());
}

#[test]
fn wrong_credentials_ask_for_the_password() {
    let mut s = state();
    s.config.servers = vec![nd()];
    let id = ServerId("test-nd".into());
    s.config.active_server = Some(id.clone());
    let _ = s.update(Message::Connected(id.clone(), Err("Wrong username or password. (HTTP 401)".into())));
    assert_eq!(s.action_required(), Some(&Failure::Credentials { id }));
    assert!(has_text(&s, "Sign in to Home Navidrome again"));
    click_text(&mut s, "Enter the password");
    assert!(s.servers.edit.is_some());
}

#[test]
fn a_working_connection_clears_the_page() {
    let mut s = state();
    s.config.servers = vec![nd()];
    let id = ServerId("test-nd".into());
    s.config.active_server = Some(id.clone());
    let _ = s.update(Message::Connected(id.clone(), Err("timed out".into())));
    assert!(s.action_required().is_some());
    let _ = s.update(Message::Connected(id, Ok(handle())));
    assert!(s.action_required().is_none());
    assert!(!s.needs_login());
}

/// The box of the first text `text` that is not scrolled or cut away.
fn text_box(s: &Listen, text: &str) -> Option<iced::Rectangle> {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
    ui.find(text).ok().and_then(|t| iced_test::selector::Bounded::visible_bounds(&t))
}

#[test]
fn the_buttons_of_a_long_dialog_stay_in_a_small_window() {
    use listen::app::{fullscreen_state, lyrics_state};
    for size in [iced::Size::new(1366.0, 560.0), iced::Size::new(480.0, 480.0)] {
        let mut s = state();
        s.config.servers = vec![nd()];
        let _ = s.update(Message::WindowResized(size));
        let _ = s.update(Message::Servers(ServersMsg::Edit(ServerId("test-nd".into()))));
        let _ = s.update(Message::Servers(ServersMsg::EditIgnoreSsl(true)));
        let _ = s.update(Message::Servers(ServersMsg::EditSaved(Err("Wrong username or password.".into()))));
        let whole = |s: &Listen, button: &str| {
            let b = text_box(s, button).unwrap_or_else(|| panic!("{size:?}: no {button:?}"));
            // The button around the text needs a few px more.
            assert!(b.height > 12.0 && b.y + b.height + 8.0 <= size.height, "{size:?}: {button:?} at {b:?}");
        };
        whole(&s, "Cancel");
        whole(&s, "Save");
        s.open_modal(fullscreen_state::SETTINGS_MODAL);
        whole(&s, "Done");
        s.open_modal(lyrics_state::SETTINGS_MODAL);
        whole(&s, "Close");
    }
}

/// Looking for servers on the network must not move the form under the pointer: the box shows only once
/// there is something in it.
#[test]
fn looking_for_servers_does_not_move_the_sign_in_form() {
    let mut s = state();
    let _ = s.update(Message::Servers(ServersMsg::Discovered(Vec::new())));
    let before = text_box(&s, "Server URL").expect("the form");
    s.servers.discovering = true;
    assert_eq!(text_box(&s, "Server URL"), Some(before), "while it looks");
    let _ = s.update(Message::Servers(ServersMsg::Discovered(Vec::new())));
    assert_eq!(text_box(&s, "Server URL"), Some(before), "nothing found");
}

#[test]
fn every_source_name_fits_its_tab() {
    let s = state();
    for tab in ["Navidrome", "Jellyfin", "YouTube Music", "Local"] {
        let own = {
            let _gpu = common::gpu();
            let label = listen::ui::label_w(
                tab,
                listen::style::metrics::font_md(),
                iced::Color::WHITE,
                iced::font::Weight::Semibold,
            );
            let label: iced::Element<'_, Message> = label.into();
            let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, label);
            iced_test::selector::Bounded::bounds(&ui.find(tab).unwrap()).width
        };
        let shown = text_box(&s, tab).unwrap().width;
        assert!(shown >= own, "{tab:?} needs {own} px and has {shown}");
    }
}

/// In the smallest window the steps of the setup stand above the page, not beside it.
#[test]
fn the_setup_fits_a_small_window() {
    let (mut s, _) = Listen::boot(&Args { demo: true, onboarding: true, ..Args::default() });
    for (width, above) in [(480.0, true), (1200.0, false)] {
        let _ = s.update(Message::WindowResized(iced::Size::new(width, 800.0)));
        let title = text_box(&s, "Welcome to Listen").expect("the title");
        let whole = {
            let _gpu = common::gpu();
            let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
            iced_test::selector::Bounded::bounds(&ui.find("Welcome to Listen").unwrap())
        };
        assert!(title.width >= whole.width - 0.5, "{width}: {title:?} of {whole:?}");
        assert_eq!(text_box(&s, "4. AI DJ").expect("the steps").y < title.y, above, "{width}");
        for button in ["Skip setup", "Back", "Next"] {
            let b = text_box(&s, button).unwrap_or_else(|| panic!("{width}: no {button:?}"));
            assert!(b.x + b.width < width, "{width}: {button:?} at {b:?}");
        }
    }
    // The longest page: nothing beside the key field and in the last row is squeezed.
    use listen::app::onboarding::{OnboardMsg, Step};
    let _ = s.update(Message::Onboard(OnboardMsg::Go(Step::AiDj)));
    let texts = ["AI DJ: your Gemini API key", "Save key", "Skip setup", "Back", "Connect your music"];
    let widths = |s: &Listen| texts.map(|t| text_box(s, t).unwrap_or_else(|| panic!("no {t:?}")).width);
    let own = widths(&s);
    let _ = s.update(Message::WindowResized(iced::Size::new(480.0, 800.0)));
    assert_eq!(widths(&s), own);
}

/// While a folder is scanned its two buttons wait.
#[test]
fn rescan_is_off_while_it_runs() {
    let mut s = state();
    let local = |id: &str| ServerConfig { id: ServerId(id.into()), kind: SourceKind::Local, ..nd() };
    s.config.servers = vec![local("a")];
    let _ = s.update(Message::Connected(ServerId("a".into()), Ok(handle())));
    let _ = s.update(Message::Navigate(listen::app::Route::Settings));
    let rescans = |s: &mut Listen, label: &str| {
        click_text(s, label).iter().any(|m| matches!(m, Message::RescanServer(..)))
    };
    assert!(rescans(&mut s, "Rescan"));
    assert!(!rescans(&mut s, "Rescan") && !rescans(&mut s, "Full rescan"), "one is running");
    let _ = s.update(Message::Connected(ServerId("a".into()), Ok(handle())));
    assert!(rescans(&mut s, "Full rescan"));
}
