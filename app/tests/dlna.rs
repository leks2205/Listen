//! DLNA casting against a fake renderer over loopback (no real device): the
//! connect / play / pause / seek / volume / end-of-song flow, YouTube Music
//! served from its local copy, the DJ features sitting out, and the popover.

mod common;

use async_trait::async_trait;
use iced::Task;
use iced_test::simulator::Simulator;
use listen::app::dlna::DlnaMsg;
use listen::app::{Listen, Message, SourceHandle};
use listen::{Args, demo};
use listen_core::config::ServerConfig;
use listen_core::model::{
    Album, Artist, ImageRef, Page, Playlist, SearchResults, ServerId, Song, SourceKind,
};
use listen_dlna::Renderer;
use listen_dlna::testing::FakeRenderer;
use listen_source::{
    AlbumQuery, Capabilities, ListQuery, MusicSource, Result, SongQuery, SourceError, StreamSource,
};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// One runtime for the fake renderer, the proxy and the app's tasks.
fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
    })
}

struct Src {
    kind: SourceKind,
    stream_url: String,
    headers: Vec<(String, String)>,
    local: Option<std::path::PathBuf>,
}

#[async_trait]
impl MusicSource for Src {
    fn kind(&self) -> SourceKind {
        self.kind
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::empty()
    }
    async fn ping(&self) -> Result<()> {
        Ok(())
    }
    async fn albums(&self, _: &AlbumQuery) -> Result<Page<Album>> {
        Err(SourceError::Unsupported)
    }
    async fn album(&self, _: &str) -> Result<Album> {
        Err(SourceError::Unsupported)
    }
    async fn artists(&self, _: &ListQuery) -> Result<Page<Artist>> {
        Err(SourceError::Unsupported)
    }
    async fn artist(&self, _: &str) -> Result<Artist> {
        Err(SourceError::Unsupported)
    }
    async fn artist_albums(&self, _: &str) -> Result<Vec<Album>> {
        Ok(vec![])
    }
    async fn top_songs(&self, _: &Artist, _: usize) -> Result<Vec<Song>> {
        Ok(vec![])
    }
    async fn songs(&self, _: &SongQuery) -> Result<Page<Song>> {
        Err(SourceError::Unsupported)
    }
    async fn random_songs(&self, _: usize, _: Option<&str>) -> Result<Vec<Song>> {
        Ok(vec![])
    }
    async fn search(&self, _: &str, _: usize) -> Result<SearchResults> {
        Ok(SearchResults::default())
    }
    async fn playlists(&self) -> Result<Vec<Playlist>> {
        Ok(vec![])
    }
    async fn playlist_songs(&self, _: &str) -> Result<Vec<Song>> {
        Ok(vec![])
    }
    async fn set_favorite(&self, _: &[String], _: bool) -> Result<()> {
        Ok(())
    }
    async fn stream(&self, _: &Song) -> Result<StreamSource> {
        if self.stream_url.is_empty() {
            return Err(SourceError::Other("no stream".into()));
        }
        Ok(StreamSource {
            url: self.stream_url.clone(),
            headers: self.headers.iter().cloned().collect(),
            expires_at: None,
        })
    }
    async fn local_copy(&self, _: &Song) -> Result<Option<std::path::PathBuf>> {
        Ok(self.local.clone())
    }
    fn image_url(&self, _: &ImageRef, _: u32) -> Option<String> {
        None
    }
}

fn songs(kind: SourceKind) -> Vec<Song> {
    demo::album_songs(0)
        .into_iter()
        .take(3)
        .map(|mut s| {
            s.server_id = ServerId("srv".into());
            s.source = kind;
            s
        })
        .collect()
}

fn app(src: Src) -> Listen {
    let mut s = common::boot_offline();
    let id = ServerId("srv".into());
    s.config.servers = vec![ServerConfig {
        id: id.clone(),
        name: "srv".into(),
        kind: src.kind,
        url: "https://x.example".into(),
        username: "me".into(),
    }];
    s.queue.set(songs(src.kind), 0);
    let _ = s.update(Message::Connected(id, Ok(SourceHandle(Arc::new(src)))));
    s
}

fn run(task: Task<Message>) -> Vec<Message> {
    use iced::futures::StreamExt;
    let Some(mut stream) = iced_runtime::task::into_stream(task) else { return vec![] };
    rt().block_on(async move {
        let mut out = Vec::new();
        while let Some(action) = stream.next().await {
            if let iced_runtime::Action::Output(m) = action {
                out.push(m);
            }
        }
        out
    })
}

async fn fake_and_renderer() -> (FakeRenderer, Renderer) {
    let fake = FakeRenderer::start().await;
    let r = Renderer::fetch(&fake.location).await.unwrap();
    (fake, r)
}

fn connected(src: Src) -> (Listen, FakeRenderer) {
    let mut s = app(src);
    let (fake, r) = rt().block_on(fake_and_renderer());
    s.dlna_found_for_test(vec![r]);
    // The song plays locally first.
    s.playback.playing = true;
    s.playback.position = Duration::from_secs(40);
    common::settle(&mut s, Message::Dlna(DlnaMsg::Connect(0)), 4, run);
    (s, fake)
}

fn plain() -> Src {
    Src {
        kind: SourceKind::Subsonic,
        stream_url: "http://nas.lan/rest/stream?id=1".into(),
        headers: vec![],
        local: None,
    }
}

#[test]
fn casting_hands_the_song_over_and_the_transport_goes_to_the_device() {
    let (mut s, fake) = connected(plain());
    assert!(s.dlna_casting());
    assert_eq!(s.dlna_device(), Some("Fake Speaker"));
    // A plain http stream goes out directly; the song continues at its position.
    {
        let st = fake.state();
        assert_eq!(st.uri, "http://nas.lan/rest/stream?id=1");
        assert_eq!(st.state, "PLAYING");
        assert!(st.didl.contains("<dc:title>"));
    }
    let actions = fake.actions();
    assert!(
        actions.contains(&"SetAVTransportURI".to_string()) && actions.contains(&"Play".to_string()),
        "{actions:?}"
    );
    assert_eq!(fake.state().position, 40, "resumed where the local player was");
    assert!(s.playback.playing);

    // The player bar's volume is the device's; the local volume is kept for later.
    let local = s.config.settings.playback.volume;
    assert_eq!(s.playback.volume, 30, "the device's volume is shown");
    common::settle(&mut s, Message::Volume(55.0), 4, run);
    assert_eq!(fake.state().volume, 55);
    assert_eq!(s.config.settings.playback.volume, local, "the saved local volume is not touched");
    common::settle(&mut s, Message::ToggleMute, 4, run);
    assert!(fake.state().muted);
    common::settle(&mut s, Message::ToggleMute, 4, run);
    assert!(!fake.state().muted);

    common::settle(&mut s, Message::TogglePlay, 4, run);
    assert_eq!(fake.state().state, "PAUSED_PLAYBACK");
    assert!(!s.playback.playing);
    common::settle(&mut s, Message::TogglePlay, 4, run);
    assert_eq!(fake.state().state, "PLAYING");
    common::settle(&mut s, Message::Seek(100.0), 4, run);
    assert_eq!(fake.state().position, 100);

    // The poll brings the device's position back.
    fake.state().position = 123;
    common::settle(&mut s, Message::Dlna(DlnaMsg::Poll), 4, run);
    assert_eq!(s.playback.position, Duration::from_secs(123));
    assert_eq!(s.playback.duration, Some(Duration::from_secs(205)));

    // The device ends the song (after the settle window): the queue moves on.
    s.dlna_settle_for_test();
    fake.state().state = "STOPPED";
    let first = s.queue.current().map(|i| i.uid);
    common::settle(&mut s, Message::Dlna(DlnaMsg::Poll), 4, run);
    assert_ne!(s.queue.current().map(|i| i.uid), first, "advanced to the next song");
    assert_eq!(fake.actions().iter().filter(|a| *a == "SetAVTransportURI").count(), 2);
    assert_eq!(fake.state().state, "PLAYING");

    // Next / Previous load on the device too.
    common::settle(&mut s, Message::Next, 4, run);
    assert_eq!(fake.actions().iter().filter(|a| *a == "SetAVTransportURI").count(), 3);

    // Back to this computer: the local volume returns and the device stops.
    common::settle(&mut s, Message::Dlna(DlnaMsg::Disconnect), 4, run);
    assert!(!s.dlna_casting());
    assert_eq!(s.playback.volume, local);
    assert!(fake.actions().contains(&"Stop".to_string()));
}

#[test]
fn a_settings_reset_while_casting_keeps_the_local_volume() {
    let (mut s, fake) = connected(plain());
    s.config.settings.playback.volume = 70;
    let reset = Message::Shell(listen::app::settings_shell::ShellMsg::ResetConfirmed);
    common::settle(&mut s, reset, 4, run);
    assert!(s.dlna_casting());
    assert_eq!((s.playback.volume, fake.state().volume), (30, 30), "the device keeps its own");
    assert_eq!(s.config.settings.playback.volume, 70, "the next start is as loud as before");
}

#[test]
fn the_end_of_the_queue_stops_the_device() {
    let (mut s, fake) = connected(plain());
    s.queue.set(songs(SourceKind::Subsonic).into_iter().take(1).collect(), 0);
    common::settle(&mut s, Message::Stop, 4, run);
    assert_eq!(fake.state().state, "STOPPED");
    assert!(!s.playback.playing);
    assert_eq!(s.playback.position, Duration::ZERO);
}

#[test]
fn songs_that_arrive_after_the_end_of_the_queue_start_on_the_device() {
    let (mut s, fake) = connected(plain());
    let load = |f: &FakeRenderer| f.actions().iter().filter(|a| *a == "SetAVTransportURI").count();
    let all = songs(SourceKind::Subsonic);
    let end = |s: &mut Listen| {
        common::settle(s, Message::Dlna(DlnaMsg::Poll), 4, run);
        s.dlna_settle_for_test();
        fake.state().state = "STOPPED";
        common::settle(s, Message::Dlna(DlnaMsg::Poll), 4, run);
    };
    s.queue.set(all[..1].to_vec(), 0);
    end(&mut s);
    assert!(!s.playback.playing);
    s.queue.enqueue(all[1..2].to_vec());
    common::settle(&mut s, Message::DjCheck, 4, run);
    assert_eq!(s.queue.current().map(|i| i.song.id.clone()), Some(all[1].id.clone()));
    assert_eq!((s.playback.playing, fake.state().state), (true, "PLAYING"));
    // After Stop nothing starts by itself.
    end(&mut s);
    common::settle(&mut s, Message::Stop, 4, run);
    s.queue.enqueue(all[2..].to_vec());
    let loads = load(&fake);
    common::settle(&mut s, Message::DjCheck, 4, run);
    assert_eq!((s.playback.playing, load(&fake)), (false, loads));
}

#[test]
fn a_station_ends_when_a_device_is_connected() {
    for with_queue in [true, false] {
        let mut s = app(plain());
        if !with_queue {
            s.queue.clear();
        }
        let (fake, r) = rt().block_on(fake_and_renderer());
        s.dlna_found_for_test(vec![r]);
        s.playback.position = Duration::from_secs(40);
        s.radio.stations = vec![listen_source::InternetRadio {
            id: "r".into(),
            name: "Test FM".into(),
            stream_url: "http://radio.example/live".into(),
            home_page_url: None,
            image_id: None,
        }];
        let _ = s.update(Message::Radio(listen::app::radio::RadioMsg::Play("r".into())));
        s.playback.playing = true;
        s.playback.position = Duration::from_secs(300);
        common::settle(&mut s, Message::Dlna(DlnaMsg::Connect(0)), 4, run);
        assert!(s.dlna_casting() && s.radio.active.is_none(), "stations play on this computer only");
        let loaded = fake.actions().contains(&"SetAVTransportURI".to_string());
        assert_eq!((s.playback.playing, loaded), (with_queue, with_queue));
        let position = fake.state().position;
        assert_eq!(position, if with_queue { 40 } else { 0 }, "the waiting song goes on where it was");
    }
}

#[test]
fn pausing_or_stopping_while_the_device_loads_holds() {
    for (message, at) in [(Message::TogglePlay, 40), (Message::Stop, 0)] {
        let (mut s, fake) = connected(plain());
        // Play again from 0:40; the device answers only after the button was pressed.
        let _ = s.update(Message::Dlna(DlnaMsg::Disconnect));
        s.playback.playing = true;
        s.playback.position = Duration::from_secs(40);
        let connecting = run(s.update(Message::Dlna(DlnaMsg::Connect(0))));
        let mut loads = Vec::new();
        for m in connecting {
            loads.push(s.update(m));
        }
        assert!(s.playback.playing, "loading counts as playing");
        let _ = s.update(message);
        assert!(!s.playback.playing);
        for task in loads {
            for m in run(task) {
                common::settle(&mut s, m, 4, run);
            }
        }
        assert!(!s.playback.playing, "still paused once the device has the song");
        assert_eq!(fake.state().state, "STOPPED");
        common::settle(&mut s, Message::TogglePlay, 4, run);
        assert!(s.playback.playing);
        assert_eq!(fake.state().state, "PLAYING");
        assert_eq!(fake.state().position, at, "it goes on where it was");
    }
}

#[test]
fn next_on_the_last_song_while_the_device_loads_ends_the_queue() {
    let (mut s, fake) = connected(plain());
    let last = s.queue.iter().last().map(|i| i.uid).unwrap();
    let load = s.update(Message::PlayQueueItem(last));
    let _ = s.update(Message::Next);
    assert!(s.queue.current().is_none());
    for m in run(load) {
        common::settle(&mut s, m, 4, run);
    }
    assert!(!s.playback.playing);
    assert_eq!(fake.state().state, "STOPPED");
}

#[test]
fn https_and_headers_go_through_the_proxy_without_cookies() {
    let src = Src {
        kind: SourceKind::Subsonic,
        stream_url: "https://music.example/rest/stream?id=1".into(),
        headers: vec![("Cookie".into(), "SID=secret".into()), ("X-Key".into(), "k".into())],
        local: None,
    };
    let (_s, fake) = connected(src);
    let uri = fake.state().uri.clone();
    assert!(uri.starts_with("http://127.0.0.1:"), "{uri}");
    assert!(uri.contains("/s/"), "{uri}");
    assert!(!uri.contains("secret") && !uri.contains("music.example"), "{uri}");
}

#[test]
fn youtube_music_is_served_from_its_local_copy() {
    let dir = std::env::temp_dir().join(format!("listen-dlna-app-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("abc.m4a");
    let bytes: Vec<u8> = (0..70_000u32).map(|i| (i % 253) as u8).collect();
    std::fs::write(&file, &bytes).unwrap();
    let src = Src {
        kind: SourceKind::YouTubeMusic,
        // The resolved googlevideo address would expire and needs headers: it must not be used.
        stream_url: "https://rr1.googlevideo.com/videoplayback?expire=1".into(),
        headers: vec![],
        local: Some(file),
    };
    let (_s, fake) = connected(src);
    let uri = fake.state().uri.clone();
    assert!(uri.starts_with("http://127.0.0.1:") && uri.ends_with(".m4a"), "{uri}");
    assert!(fake.state().didl.contains("audio/mp4"), "{}", fake.state().didl);
    rt().block_on(async {
        let http = reqwest::Client::new();
        let whole = http.get(&uri).send().await.unwrap();
        assert_eq!(whole.status(), 200);
        assert_eq!(whole.bytes().await.unwrap().as_ref(), bytes.as_slice());
        let part = http.get(&uri).header("Range", "bytes=65000-").send().await.unwrap();
        assert_eq!(part.status(), 206);
        assert_eq!(part.bytes().await.unwrap().as_ref(), &bytes[65_000..]);
    });
}

#[test]
fn dj_transitions_and_voice_sit_out_while_casting() {
    let (mut s, _fake) = connected(plain());
    s.config.settings.mixing.enabled = true;
    s.config.settings.auto_dj.enabled = true;
    assert!(!s.mixing_possible(), "no DJ transitions on a renderer");
    common::settle(&mut s, Message::Dlna(DlnaMsg::Disconnect), 4, run);
    assert!(s.mixing_possible(), "they are back on this computer");
}

#[test]
fn a_device_that_vanishes_hands_playback_back() {
    let (mut s, _fake) = connected(plain());
    // The device stops answering: after a few failed polls the app plays on.
    for _ in 0..listen::app::dlna::DLNA_MAX_POLL_FAILS - 1 {
        let _ = s.dlna_poll_failed_for_test();
    }
    assert!(s.dlna_casting(), "a few failed polls are not yet a lost device");
    let _ = s.dlna_poll_failed_for_test();
    assert!(!s.dlna_casting());
}

/// Next while casting to a device that takes the song but cannot fetch it, and says STOPPED.
fn a_song_that_does_not_start() -> (Listen, FakeRenderer) {
    let (mut s, fake) = connected(plain());
    common::settle(&mut s, Message::Next, 4, run);
    fake.state().state = "STOPPED";
    (s, fake)
}

fn poll(s: &mut Listen) {
    common::settle(s, Message::Dlna(DlnaMsg::Poll), 4, run);
}

#[test]
fn a_song_the_device_cannot_fetch_does_not_show_as_playing_for_ever() {
    let failed =
        |s: &Listen| s.overlay.toasts.iter().filter(|t| t.message.contains("could not play")).count();
    let (mut s, fake) = a_song_that_does_not_start();
    let song = s.queue.current().map(|i| i.uid);
    s.dlna_loaded_ago_for_test(Duration::from_secs(25));
    poll(&mut s);
    assert_eq!((s.playback.playing, failed(&s)), (true, 0), "a slow stream may still begin");
    let stops = |fake: &FakeRenderer| fake.actions().iter().filter(|a| *a == "Stop").count();
    let before = stops(&fake);
    s.dlna_loaded_ago_for_test(Duration::from_secs(31));
    poll(&mut s);
    poll(&mut s);
    assert_eq!((s.playback.playing, failed(&s)), (false, 1));
    assert_eq!(stops(&fake), before + 1, "it must not begin later on its own");
    assert_eq!(s.queue.current().map(|i| i.uid), song);
    // The server is back: Play hands the song over again.
    common::settle(&mut s, Message::TogglePlay, 4, run);
    poll(&mut s);
    assert_eq!((s.playback.playing, fake.state().state), (true, "PLAYING"));
    assert_eq!(s.queue.current().map(|i| i.uid), song);
    assert_eq!(fake.actions().iter().filter(|a| *a == "SetAVTransportURI").count(), 3);

    // Stopped by hand it says nothing, and Play gets the full time to begin.
    common::settle(&mut s, Message::Stop, 4, run);
    s.dlna_loaded_ago_for_test(Duration::from_secs(60));
    poll(&mut s);
    common::settle(&mut s, Message::TogglePlay, 4, run);
    fake.state().state = "STOPPED";
    poll(&mut s);
    assert_eq!((s.playback.playing, failed(&s)), (true, 1));
}

#[test]
fn a_song_that_begins_after_listen_gave_up_shows_as_playing_and_goes_on_at_its_end() {
    let (mut s, fake) = a_song_that_does_not_start();
    let song = s.queue.current().map(|i| i.uid);
    s.dlna_loaded_ago_for_test(Duration::from_secs(31));
    poll(&mut s);
    assert!(!s.playback.playing);
    // The device did not care about the stop.
    fake.state().state = "PLAYING";
    poll(&mut s);
    assert!(s.playback.playing);
    // It can be paused and goes on, without a new hand-over.
    let loads = |fake: &FakeRenderer| fake.actions().iter().filter(|a| *a == "SetAVTransportURI").count();
    let before = loads(&fake);
    common::settle(&mut s, Message::TogglePlay, 4, run);
    assert_eq!((s.playback.playing, fake.state().state), (false, "PAUSED_PLAYBACK"));
    common::settle(&mut s, Message::TogglePlay, 4, run);
    poll(&mut s);
    assert_eq!((s.playback.playing, fake.state().state), (true, "PLAYING"));
    assert_eq!(loads(&fake), before);
    // Its end is an end.
    fake.state().state = "STOPPED";
    poll(&mut s);
    assert_ne!(s.queue.current().map(|i| i.uid), song);
    assert!(s.playback.playing);
}

#[test]
fn a_device_that_stops_during_a_pause_keeps_the_song() {
    let (mut s, fake) = connected(plain());
    poll(&mut s);
    s.dlna_settle_for_test();
    let song = s.queue.current().map(|i| i.uid);
    common::settle(&mut s, Message::TogglePlay, 4, run);
    poll(&mut s);
    // It goes to sleep.
    fake.state().state = "STOPPED";
    fake.state().position = 0;
    poll(&mut s);
    poll(&mut s);
    assert_eq!(s.queue.current().map(|i| i.uid), song);
    assert_eq!((s.playback.playing, s.playback.position), (false, Duration::from_secs(40)));
    common::settle(&mut s, Message::TogglePlay, 4, run);
    assert_eq!(fake.state().state, "PLAYING");
    assert_eq!(fake.state().position, 40, "it goes on where it was");
    assert_eq!(s.queue.current().map(|i| i.uid), song);

    // Paused in the last moment, the song is over all the same: the next one waits.
    s.dlna_settle_for_test();
    fake.state().position = 203;
    poll(&mut s);
    common::settle(&mut s, Message::TogglePlay, 4, run);
    fake.state().state = "STOPPED";
    poll(&mut s);
    assert_ne!(s.queue.current().map(|i| i.uid), song);
    assert_eq!((s.playback.playing, s.playback.position), (false, Duration::ZERO));
}

/// The messages on screen that name a problem with the device.
fn device_errors(s: &Listen) -> Vec<String> {
    let texts = s.overlay.toasts.iter().map(|t| t.message.clone());
    texts.filter(|t| t.contains("Action Failed")).collect()
}

#[test]
fn a_lost_device_is_reported_once() {
    let (mut s, fake) = connected(plain());
    fake.state().failing = true;
    for _ in 1..listen::app::dlna::DLNA_MAX_POLL_FAILS {
        let _ = s.dlna_poll_failed_for_test();
    }
    // It is asked to stop all the same: maybe only the answers got lost.
    for message in run(s.dlna_poll_failed_for_test()) {
        let _ = s.update(message);
    }
    assert!(fake.actions().ends_with(&["Stop".to_string()]), "{:?}", fake.actions());
    assert_eq!(device_errors(&s), Vec::<String>::new());
}

#[test]
fn a_device_that_does_not_stop_is_named() {
    let (mut s, fake) = connected(plain());
    fake.state().failing = true;
    common::settle(&mut s, Message::Dlna(DlnaMsg::Disconnect), 4, run);
    let errors = device_errors(&s);
    assert!(matches!(&errors[..], [e] if e.starts_with("Fake Speaker: ")), "{errors:?}");
}

#[test]
fn leaving_listen_stops_the_device() {
    let (mut s, fake) = connected(plain());
    assert_eq!(fake.state().state, "PLAYING");
    let _runtime = rt().enter();
    s.leave_others();
    assert_eq!(fake.state().state, "STOPPED");
}

fn has_text(s: &Listen, text: &str) -> bool {
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), s.window_size, s.view());
    ui.find(text).is_ok()
}

fn demo_state() -> Listen {
    let (mut s, _) = Listen::boot(&Args { demo: true, theme: Some("tokyoNight".into()), ..Args::default() });
    s.queue.set(demo::album_songs(0), 0);
    s
}

#[test]
fn the_cast_button_shows_only_when_devices_were_found() {
    let mut s = demo_state();
    assert!(!s.dlna_visible());
    let (_fake, r) = rt().block_on(fake_and_renderer());
    s.dlna_found_for_test(vec![r]);
    assert!(s.dlna_visible());
    s.config.settings.playback.dlna_enabled = false;
    assert!(!s.dlna_visible(), "the setting hides it");
}

#[test]
fn the_popover_lists_this_computer_and_the_devices() {
    let mut s = demo_state();
    let (_fake, r) = rt().block_on(fake_and_renderer());
    s.dlna_found_for_test(vec![r]);
    assert!(!has_text(&s, "This computer"));
    s.dlna.open = true;
    assert!(has_text(&s, "This computer"));
    assert!(has_text(&s, "Fake Speaker"));
    assert!(has_text(&s, "Refresh"));
}

fn snapshot(name: &str, s: &Listen) {
    let theme = s.theme();
    let _gpu = common::gpu();
    let mut ui = Simulator::with_size(common::iced_settings(), iced::Size::new(1600.0, 950.0), s.view());
    let snap = ui.snapshot(&theme).expect("snapshot renders");
    common::save_png(&snap, name);
}

#[test]
fn snapshots_of_the_popover() {
    let mut s = demo_state();
    let (_fake, r) = rt().block_on(fake_and_renderer());
    let other =
        Renderer::new("Kitchen TV", "uuid:tv", url::Url::parse("http://127.0.0.1:9/avt").unwrap(), None);
    s.dlna_found_for_test(vec![r, other]);
    s.dlna.open = true;
    snapshot("dlna-popover", &s);

    let (mut c, _fake) = connected(plain());
    c.dlna.open = true;
    snapshot("dlna-popover-casting", &c);
}
