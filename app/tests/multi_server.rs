//! Several servers at once: switching keeps connections and the queue;
//! removing the active server falls back to another one.

mod common;

use listen::app::{Listen, Message, Route, SourceHandle};
use listen::demo;
use listen_core::config::ServerConfig;
use listen_core::model::{ServerId, SourceKind};
use listen_source::MusicSource;
use std::sync::Arc;

fn server(id: &str, name: &str) -> ServerConfig {
    ServerConfig {
        id: ServerId(id.into()),
        name: name.into(),
        kind: SourceKind::Subsonic,
        url: format!("https://{id}.example"),
        username: "me".into(),
    }
}

fn source(id: &str) -> Arc<dyn MusicSource> {
    // No network needed: constructing a Subsonic client doesn't connect.
    Arc::new(
        listen_subsonic::Subsonic::new(ServerId(id.into()), &format!("https://{id}.example"), "me", "pw")
            .unwrap(),
    )
}

#[test]
fn switch_add_remove() {
    let mut state = common::boot_offline();
    state.config.servers = vec![server("nd", "Navidrome"), server("yt", "YouTube Music")];
    let (nd, yt) = (source("nd"), source("yt"));

    let _ = state.update(Message::Connected(ServerId("nd".into()), Ok(SourceHandle(nd.clone()))));
    assert_eq!(state.config.active_server, Some(ServerId("nd".into())));
    assert!(!state.needs_login());

    // Something from Navidrome is queued…
    let mut songs = demo::album_songs(0);
    for s in &mut songs {
        s.server_id = ServerId("nd".into());
    }
    state.queue.set(songs, 0);

    // A background connection doesn't take over browsing…
    let _ = state.update(Message::Connected(ServerId("yt".into()), Ok(SourceHandle(yt.clone()))));
    assert_eq!(state.config.active_server, Some(ServerId("nd".into())));
    assert!(Arc::ptr_eq(state.source.as_ref().unwrap(), &nd));
    // …switching to it is instant.
    let _ = state.update(Message::SwitchServer(ServerId("yt".into())));
    assert!(!state.connecting);
    assert_eq!(state.config.active_server, Some(ServerId("yt".into())));
    assert_eq!(state.sources.len(), 2, "both stay connected");
    assert_eq!(state.queue.len(), 6, "queue survives the switch");
    assert_eq!(state.route, Route::Home);

    // Switching back reuses the existing connection (no sign-in).
    let _ = state.update(Message::SwitchServer(ServerId("nd".into())));
    assert!(Arc::ptr_eq(state.source.as_ref().unwrap(), &nd));
    assert!(!state.connecting);

    // "Add server" shows the sign-in page without dropping anything.
    let _ = state.update(Message::AddServer);
    assert!(state.needs_login());
    let _ = state.update(Message::CancelAddServer);
    assert!(!state.needs_login());
    assert_eq!(state.sources.len(), 2);

    // Removing the browsed server drops its songs and falls back to the other.
    let _ = state.update(Message::RemoveServer(ServerId("nd".into())));
    assert_eq!(state.config.servers.len(), 1);
    assert!(state.queue.is_empty(), "Navidrome songs removed from the queue");
    assert_eq!(state.config.active_server, Some(ServerId("yt".into())));
    assert!(Arc::ptr_eq(state.source.as_ref().unwrap(), &yt));
}

/// Switching back to a server shows its library from memory, on the page you
/// left; a result that arrives for a server you've left is dropped.
#[test]
fn switching_back_keeps_the_library() {
    use listen_source::HomeShelf;
    let mut state = common::boot_offline();
    state.config.servers = vec![server("nd", "Navidrome"), server("yt", "YouTube Music")];
    let _ = state.update(Message::Connected(ServerId("yt".into()), Ok(SourceHandle(source("yt")))));
    let _ = state.update(Message::Connected(ServerId("nd".into()), Ok(SourceHandle(source("nd")))));
    let _ = state.update(Message::SwitchServer(ServerId("yt".into())));

    let shelf = |title: &str| HomeShelf {
        title: title.into(),
        albums: demo::albums(),
        playlists: vec![],
        songs: vec![],
    };
    let _ = state.update(Message::ForServer(
        ServerId("yt".into()),
        Box::new(Message::HomeLoaded(vec![shelf("Quick picks")])),
    ));
    let _ = state.update(Message::Navigate(Route::Albums));
    state.library.albums = demo::albums();
    state.library.albums_done = true;

    // To Navidrome: a late YouTube Music result must not land there.
    let _ = state.update(Message::SwitchServer(ServerId("nd".into())));
    assert!(state.library.home.is_empty() && state.library.albums.is_empty());
    let _ = state.update(Message::ForServer(
        ServerId("yt".into()),
        Box::new(Message::HomeLoaded(vec![shelf("Late")])),
    ));
    assert!(state.library.home.is_empty(), "late result for the other server is dropped");

    // Back to YouTube Music: everything is there at once, on the same page.
    let _ = state.update(Message::SwitchServer(ServerId("yt".into())));
    assert_eq!(state.route, Route::Albums);
    assert!(state.library.home_loaded);
    assert_eq!(state.library.home[0].title, "Quick picks");
    assert_eq!(state.library.albums.len(), demo::albums().len());
}

fn local(id: &str) -> ServerConfig {
    ServerConfig {
        kind: SourceKind::Local,
        url: "/music".into(),
        username: String::new(),
        ..server(id, "Music")
    }
}

/// Looking a server up again (a rescan, a reconnect) that fails leaves the connection that works alone.
#[test]
fn a_failed_rescan_or_reconnect_keeps_the_connection() {
    use listen::app::servers::ServersMsg;
    let mut state = common::boot_offline();
    state.config.servers = vec![local("a"), local("b")];
    for id in ["a", "b"] {
        let _ = state.update(Message::Connected(ServerId(id.into()), Ok(SourceHandle(source(id)))));
    }
    // "a" is browsed, "b" only plays.
    for id in ["a", "b"].map(|id| ServerId(id.into())) {
        for ask in
            [Message::RescanServer(id.clone(), false), Message::Servers(ServersMsg::Reconnect(id.clone()))]
        {
            let what = format!("{ask:?}");
            let _ = state.update(ask);
            assert!(state.sources.contains_key(&id), "{what}: its songs play while it looks");
            let _ = state.update(Message::Connected(id.clone(), Err("not a folder".into())));
            assert!(state.sources.contains_key(&id), "{what}: and after it failed");
        }
    }
}

fn browser(name: &str, page_id: Option<&str>) -> listen_ytmusic::browser::Profile {
    listen_ytmusic::browser::Profile {
        browser: name.into(),
        profile: "Default".into(),
        engine: listen_ytmusic::browser::Engine::Firefox,
        cookies: format!("/home/{name}/cookies.sqlite").into(),
        keyring_apps: vec![],
        page_id: page_id.map(Into::into),
        channel: page_id.map(|p| format!("Channel {p}")),
    }
}

/// Another YouTube Music channel is taken over when its sign-in works, not before.
#[test]
fn a_channel_that_cannot_be_used_changes_nothing() {
    use listen::app::servers::ServersMsg;
    let mut state = common::boot_offline();
    let mut yt = server("yt", "YouTube Music (One)");
    yt.kind = SourceKind::YouTubeMusic;
    state.config.servers = vec![yt];
    let id = ServerId("yt".into());
    let _ = state.update(Message::Connected(id.clone(), Ok(SourceHandle(source("yt")))));
    let _ = state.update(Message::Servers(ServersMsg::Edit(id.clone())));
    let profile = browser("Firefox", None);
    let channel = listen_ytmusic::channels::Channel {
        name: "Two".into(),
        handle: "@two".into(),
        page_id: Some("2".into()),
        songs: 1,
        more: false,
    };
    let edit = state.servers.edit.as_mut().unwrap();
    (edit.ytm_profile, edit.ytm_channels) = (Some(profile), vec![channel]);
    let _ = state.update(Message::Servers(ServersMsg::EditYtmPick(0)));
    let _ = state.update(Message::Servers(ServersMsg::EditSaved(Err("no answer".into()))));
    assert_eq!(state.config.servers[0].name, "YouTube Music (One)");
    assert!(state.sources.contains_key(&id));
    assert_eq!(state.servers.edit.as_ref().unwrap().error.as_deref(), Some("no answer"));
}

/// A rescan shows what it found, on the page that is open.
#[test]
fn a_rescan_shows_its_result_where_you_are() {
    let mut state = common::boot_offline();
    state.config.servers = vec![local("a"), local("b")];
    let (a, b) = (ServerId("a".into()), ServerId("b".into()));
    for id in [&a, &b] {
        let _ = state.update(Message::Connected(id.clone(), Ok(SourceHandle(source(&id.0)))));
    }
    let shown = |state: &mut Listen| {
        state.library.albums = demo::albums();
        state.library.albums_done = true;
    };
    // The folder that is browsed, with a page behind the open one.
    let _ = state.update(Message::Navigate(Route::Albums));
    let _ = state.update(Message::Navigate(Route::Settings));
    shown(&mut state);
    let _ = state.update(Message::RescanServer(a.clone(), false));
    assert!(state.still_connecting(&a), "its button is off");
    let _ = state.update(Message::Connected(a.clone(), Ok(SourceHandle(source("a")))));
    assert!(!state.still_connecting(&a));
    assert_eq!(state.route, Route::Settings, "the page stays");
    let _ = state.update(Message::Back);
    assert_eq!(state.route, Route::Albums, "and so does the way back");
    assert!(state.library.albums.is_empty() && state.library.albums_loading, "the list is read anew");
    // The same while another server is browsed.
    shown(&mut state);
    let _ = state.update(Message::SwitchServer(b.clone()));
    let _ = state.update(Message::RescanServer(a.clone(), false));
    assert!(state.still_connecting(&a) && !state.still_connecting(&b));
    let _ = state.update(Message::Connected(a.clone(), Ok(SourceHandle(source("a")))));
    assert_eq!(state.config.active_server, Some(b));
    let _ = state.update(Message::SwitchServer(a));
    assert_eq!(state.route, Route::Albums);
    assert!(state.library.albums.is_empty() && state.library.albums_loading, "not the list from before");
}

/// The end of a rescan is told, good or bad, for the folder that is browsed and for another one. A start, a new
/// sign-in or the tag editor say nothing of it.
#[test]
fn the_end_of_a_rescan_is_told() {
    let mut state = common::boot_offline();
    state.config.servers = vec![local("a"), local("b")];
    let ok = |id: &str| Message::Connected(ServerId(id.into()), Ok(SourceHandle(source(id))));
    let failed = |id: &str| Message::Connected(ServerId(id.into()), Err("no folder".into()));
    let told = |state: &mut Listen, end: Message| {
        state.overlay.toasts.clear();
        let _ = state.update(end);
        state.overlay.toasts.iter().map(|t| t.message.clone()).collect::<Vec<_>>()
    };
    for id in ["a", "b"] {
        assert!(told(&mut state, ok(id)).is_empty(), "connected at the start");
    }
    for (id, full) in [("a", false), ("a", true), ("b", false)] {
        let rescan = || Message::RescanServer(ServerId(id.into()), full);
        let _ = state.update(rescan());
        assert_eq!(told(&mut state, ok(id)), ["Music was scanned again.".to_string()]);
        let _ = state.update(rescan());
        assert_eq!(told(&mut state, failed(id)), ["Could not connect to Music: no folder".to_string()]);
        assert!(told(&mut state, ok(id)).is_empty(), "only the end of a rescan");
    }
}

/// A sign-in page that is open is not closed by the server that is browsed being ready again.
#[test]
fn a_rescan_does_not_close_the_sign_in_page() {
    let mut state = common::boot_offline();
    state.config.servers = vec![local("a")];
    let a = ServerId("a".into());
    let _ = state.update(Message::Connected(a.clone(), Ok(SourceHandle(source("a")))));
    let _ = state.update(Message::RescanServer(a.clone(), false));
    let _ = state.update(Message::AddServer);
    let _ = state.update(Message::Connected(a, Ok(SourceHandle(source("a")))));
    assert!(state.needs_login());
}

/// Folder "a" is browsed, "b" is not connected. Whatever is connected, and however it ends: what is still
/// being connected says so, and nothing else does.
#[test]
fn every_connect_ends() {
    let id = |s: &str| ServerId(s.into());
    let ok = |s: &str| Message::Connected(ServerId(s.into()), Ok(SourceHandle(source(s))));
    let failed = |s: &str| Message::Connected(ServerId(s.into()), Err("no answer".into()));
    let rescan = |s: &str| Message::RescanServer(ServerId(s.into()), false);
    let switch = |s: &str| Message::SwitchServer(ServerId(s.into()));
    // What happens, which servers are still being connected, which one is browsed.
    type Row = (Vec<Message>, &'static str, Option<&'static str>);
    let rows: Vec<Row> = vec![
        (vec![rescan("a")], "a", Some("a")),
        (vec![rescan("a"), ok("a")], "", Some("a")),
        (vec![rescan("a"), failed("a")], "", Some("a")),
        (vec![switch("b")], "b", Some("a")),
        (vec![switch("b"), ok("b")], "", Some("b")),
        (vec![switch("b"), failed("b")], "", Some("a")),
        (vec![rescan("b")], "b", Some("a")),
        (vec![rescan("b"), ok("b")], "", Some("a")),
        (vec![rescan("b"), failed("b")], "", Some("a")),
        // Two at once.
        (vec![rescan("a"), switch("b")], "ab", Some("a")),
        (vec![rescan("a"), switch("b"), ok("b")], "a", Some("b")),
        (vec![rescan("a"), switch("b"), failed("b")], "a", Some("a")),
        (vec![rescan("a"), switch("b"), ok("a")], "b", Some("a")),
        (vec![rescan("a"), switch("b"), failed("a")], "b", Some("a")),
        (vec![switch("b"), rescan("a"), ok("a"), ok("b")], "", Some("a")),
        (vec![rescan("a"), switch("b"), ok("a"), ok("b")], "", Some("b")),
        // The user went back to "a", or to the sign-in page, before "b" was there.
        (vec![switch("b"), switch("a")], "b", Some("a")),
        (vec![switch("b"), switch("a"), ok("b")], "", Some("a")),
        (vec![switch("b"), Message::AddServer, ok("b")], "", Some("a")),
        // Another one is browsed meanwhile.
        (vec![rescan("a"), ok("b"), switch("b")], "a", Some("b")),
        (vec![rescan("a"), ok("b"), switch("b"), ok("a")], "", Some("b")),
    ];
    let mut wrong = Vec::new();
    for (messages, connecting, browsed) in rows {
        let what = format!("{messages:?}").replace("ServerId", "");
        let mut state = common::boot_offline();
        state.config.servers = vec![local("a"), local("b")];
        let _ = state.update(ok("a"));
        for m in messages {
            let _ = state.update(m);
        }
        let now: String = ["a", "b"].into_iter().filter(|s| state.still_connecting(&id(s))).collect();
        let active = state.config.active_server.as_ref().map(|s| s.0.as_str());
        let idle = connecting.is_empty();
        if now != connecting || active != browsed || (idle && state.connecting) {
            wrong.push(format!("{what}: connecting {now:?} ({}), browsed {active:?}", state.connecting));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// The app starts with "a" as its server and "b" in the background; nothing is open yet.
#[test]
fn a_server_clicked_during_startup_is_opened() {
    let id = |s: &str| ServerId(s.into());
    let ok = |s: &str| Message::Connected(ServerId(s.into()), Ok(SourceHandle(source(s))));
    let failed = |s: &str| Message::Connected(ServerId(s.into()), Err("no answer".into()));
    let switch = |s: &str| Message::SwitchServer(ServerId(s.into()));
    let rows = [
        (vec![ok("a"), ok("b")], "a"),
        (vec![switch("b"), ok("a"), ok("b")], "b"),
        (vec![switch("b"), ok("b"), ok("a")], "b"),
        (vec![switch("b"), failed("a"), ok("b")], "b"),
        (vec![switch("b"), ok("a"), failed("b")], "a"),
        // Back to "a", or to the sign-in page.
        (vec![switch("b"), ok("a"), switch("a"), ok("b")], "a"),
        (vec![switch("b"), switch("a"), ok("a"), ok("b")], "a"),
        (vec![switch("b"), Message::AddServer, ok("a"), ok("b")], "a"),
    ];
    for (messages, browsed) in rows {
        let what = format!("{messages:?}").replace("ServerId", "");
        let mut state = common::boot_offline();
        state.config.servers = vec![local("a"), local("b")];
        state.config.active_server = Some(id("a"));
        for start in ["a", "b"] {
            let _ = state.update(Message::RescanServer(id(start), false));
        }
        for m in messages {
            let _ = state.update(m);
        }
        assert_eq!(state.config.active_server, Some(id(browsed)), "{what}");
        assert!(!state.connecting && !state.still_connecting(&id("a")) && !state.still_connecting(&id("b")));
    }
}

/// A connect that was started before its server was edited or removed changes nothing any more.
#[test]
fn only_the_newest_connect_counts() {
    let a = ServerId("a".into());
    let done = |n: u64, s: &str| Message::ConnectDone(n, ServerId(s.into()), Ok(SourceHandle(source(s))));
    let failed = |n: u64| Message::ConnectDone(n, ServerId("a".into()), Err("no answer".into()));
    let rescan = || Message::RescanServer(ServerId("a".into()), false);
    let start = |servers: &[&str]| {
        let mut state = common::boot_offline();
        state.config.servers = servers.iter().map(|s| local(s)).collect();
        let _ = state.update(Message::Connected(ServerId("a".into()), Ok(SourceHandle(source("a")))));
        state
    };
    // Its folder was changed while the old one was read.
    let mut state = start(&["a"]);
    let _ = state.update(rescan());
    let edited = source("a");
    let _ = state.update(Message::Connected(a.clone(), Ok(SourceHandle(edited.clone()))));
    assert!(!state.still_connecting(&a));
    let _ = state.update(done(1, "a"));
    assert!(Arc::ptr_eq(&state.sources[&a], &edited), "not the old folder again");
    // Two at once: the newer one is waited for, the older one only helps when that failed.
    let _ = (state.update(rescan()), state.update(rescan()));
    let _ = state.update(done(2, "a"));
    assert!(state.still_connecting(&a) && Arc::ptr_eq(&state.sources[&a], &edited));
    let _ = (state.update(failed(3)), state.update(done(2, "a")));
    assert!(!state.still_connecting(&a) && !Arc::ptr_eq(&state.sources[&a], &edited));
    // The only server is removed during its scan.
    for answer in [done(1, "a"), failed(1)] {
        let mut state = start(&["a"]);
        let _ = (state.update(rescan()), state.update(Message::RemoveServer(a.clone())));
        assert!(!state.connecting && state.needs_login());
        let _ = state.update(answer);
        assert!(state.needs_login() && state.sources.is_empty() && state.servers.failure.is_none());
        assert_eq!(state.config.active_server, None);
    }
    // With another one, that one is opened.
    let mut state = start(&["a", "b"]);
    let _ = (state.update(rescan()), state.update(Message::RemoveServer(a.clone())));
    let _ = (state.update(done(1, "a")), state.update(done(2, "b")));
    assert_eq!(state.config.active_server, Some(ServerId("b".into())));
    assert!(!state.connecting && !state.sources.contains_key(&a));
}

/// A server that is still being connected in the background is waited for, not connected a second time.
#[test]
fn choosing_a_connecting_server_waits_for_it() {
    let mut state = common::boot_offline();
    state.config.servers = vec![local("a"), local("b")];
    let (a, b) = (ServerId("a".into()), ServerId("b".into()));
    let _ = state.update(Message::Connected(a, Ok(SourceHandle(source("a")))));
    let _ = state.update(Message::RescanServer(b.clone(), false));
    let _ = (state.update(Message::SwitchServer(b.clone())), state.update(Message::SwitchServer(b.clone())));
    assert!(state.connecting && state.still_connecting(&b));
    let _ = state.update(Message::ConnectDone(1, b.clone(), Ok(SourceHandle(source("b")))));
    assert_eq!(state.config.active_server, Some(b.clone()));
    assert!(!state.connecting && !state.still_connecting(&b));
}

/// Listen has just started: the server browsed last answers while another one is being entered.
#[test]
fn add_server_stays_open_when_the_active_server_answers() {
    let mut state = common::boot_offline();
    state.config.servers = vec![server("nd", "Navidrome"), server("yt", "YouTube Music")];
    let nd = ServerId("nd".into());
    state.config.active_server = Some(nd.clone());
    state.config.servers[0].kind = SourceKind::Local; // needs no password
    let _ = state.update(Message::SwitchServer(nd.clone()));
    assert!(state.connecting);
    let _ = state.update(Message::AddServer);
    assert!(state.needs_login() && !state.connecting, "the page is there at once");
    let _ = state.update(Message::CancelAddServer);
    assert!(state.connecting && !state.needs_login(), "back to waiting");
    let _ = state.update(Message::AddServer);
    state.login.url = "music.exam".into();
    let _ = state.update(Message::ConnectDone(1, nd.clone(), Ok(SourceHandle(source("nd")))));
    assert!(state.needs_login(), "the page stays");
    assert_eq!(state.login.url, "music.exam");
    let _ = state.update(Message::CancelAddServer);
    assert!(!state.needs_login() && state.source.is_some(), "behind it the server is open");
    // Choosing a server closes the page.
    let _ = state.update(Message::AddServer);
    let _ = state.update(Message::SwitchServer(nd));
    assert!(!state.needs_login());
    // So does the server entered there.
    let _ = state.update(Message::AddServer);
    let new = (server("new", "New"), "pw".to_string(), SourceHandle(source("new")));
    let _ = state.update(Message::LoggedIn(Ok(new)));
    assert!(!state.needs_login());
    assert_eq!(state.config.active_server, Some(ServerId("new".into())));
}

/// The song that is current after the playing one went with its server shows its own length.
#[test]
fn the_next_song_after_a_removed_server_shows_its_own_length() {
    let mut state = common::boot_offline();
    state.config.servers = vec![server("nd", "Navidrome"), server("yt", "YouTube Music")];
    let song = |id: &str, secs: u64| listen_core::model::Song {
        server_id: ServerId(id.into()),
        duration: std::time::Duration::from_secs(secs),
        ..demo::album_songs(0).remove(0)
    };
    state.queue.set(vec![song("nd", 300), song("yt", 77)], 0);
    state.playback.duration = Some(std::time::Duration::from_secs(300));
    let _ = state.update(Message::RemoveServer(ServerId("nd".into())));
    assert_eq!(state.duration().as_secs(), 77);
}
