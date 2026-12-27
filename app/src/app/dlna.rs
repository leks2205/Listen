//! Casting to a DLNA / UPnP renderer (Feishin's `dlna-cast-button.tsx`, `main/features/core/player/dlna`).
//! While casting mpv stays paused, transport and volume go to the renderer as SOAP actions, and
//! `GetPositionInfo` / `GetTransportInfo` are polled each second. DJ transitions and the AI DJ's
//! voice are off while casting.

use super::transport::END_TOLERANCE;
use super::{Listen, Message, err};
use iced::Task;
use listen_core::model::{Song, SourceKind};
use listen_dlna::soap::TrackMeta;
use listen_dlna::{PositionInfo, Proxy, Renderer, Source, TransportState};
use listen_player::PlayerEvent;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the renderer is asked where it is.
const POLL: Duration = Duration::from_secs(1);
/// How long a search for renderers listens.
const SCAN_FOR: Duration = Duration::from_secs(3);
/// Consecutive failed polls after which the device counts as gone.
pub const DLNA_MAX_POLL_FAILS: u8 = 5;
/// A STOPPED this soon after loading is the renderer still switching tracks, not the song's end.
const END_SETTLE: Duration = Duration::from_secs(2);
/// A device that took a song and still says STOPPED after this long cannot play it (its server is away, a
/// format it does not know). While it fetches the song most say TRANSITIONING, some STOPPED.
const START_LIMIT: Duration = Duration::from_secs(30);
/// A song is not seeked into below this (the click that started it was a start).
const MIN_RESUME: Duration = Duration::from_secs(3);

/// What the cast button and its popover show.
#[derive(Default)]
pub struct DlnaState {
    pub renderers: Vec<Renderer>,
    pub scanning: bool,
    pub open: bool,
    /// The name of the device being connected to.
    pub connecting: Option<String>,
    pub cast: Option<Cast>,
    /// Where the next load starts in the song (a hand-over from local playback).
    resume: Option<Duration>,
}

/// An open connection to a renderer.
pub struct Cast {
    pub renderer: Renderer,
    proxy: Arc<Proxy>,
    /// The local volume and mute, back when casting stops.
    local_volume: (u8, bool),
    /// The renderer has the current song loaded.
    pub loaded: bool,
    loading: bool,
    /// The renderer has reported `PLAYING` for this song (so `STOPPED` means it ended).
    seen_playing: bool,
    polling: bool,
    fails: u8,
    vol_busy: bool,
    vol_pending: Option<u8>,
    loaded_at: Option<Instant>,
    /// The song did not begin in time. It is still watched: the device may begin after all.
    given_up: bool,
}

/// What connecting found out.
#[derive(Debug, Clone)]
pub struct Connected {
    renderer: Renderer,
    proxy: Arc<Proxy>,
    volume: u8,
    muted: bool,
}

/// One poll's answer.
#[derive(Debug, Clone)]
pub struct Polled {
    state: TransportState,
    info: PositionInfo,
}

#[derive(Debug, Clone)]
pub enum DlnaMsg {
    /// The cast button: open / close the popover (and search when it opens).
    Toggle,
    Close,
    /// Search the network again.
    Scan,
    Scanned(Vec<Renderer>),
    /// Cast to the renderer at this index of the list.
    Connect(usize),
    Connected(Result<Box<Connected>, String>),
    /// "This computer": stop casting, continue here.
    Disconnect,
    SetEnabled(bool),
    Loaded {
        token: u64,
        result: Result<(), String>,
    },
    Poll,
    Polled {
        token: u64,
        result: Result<Box<Polled>, String>,
    },
    /// A fire-and-forget action on this device finished.
    Done {
        device: String,
        result: Result<(), String>,
    },
    VolumeDone,
}

/// Where a song's audio comes from for the renderer.
#[derive(Debug, Clone, PartialEq)]
pub enum Delivery {
    /// A plain `http://` address the renderer can fetch itself.
    Direct(String),
    /// A local file, served by the proxy.
    File(std::path::PathBuf),
    /// An address that needs TLS or headers: the proxy fetches it.
    Remote { url: String, headers: Vec<(String, String)> },
}

/// How to hand a resolved stream to a renderer: renderers rarely do TLS and
/// cannot send headers, so only a bare `http://` URL goes out directly, and only one they can reach.
pub fn delivery(url: &str, headers: &[(String, String)]) -> Delivery {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        // Local folders hand out `file://` addresses, in which characters are encoded; offline copies come as
        // plain paths.
        let path =
            url::Url::parse(url).ok().filter(|u| u.scheme() == "file").and_then(|u| u.to_file_path().ok());
        return Delivery::File(path.unwrap_or_else(|| url.into()));
    }
    let own = match url::Url::parse(url).ok().as_ref().and_then(|u| u.host()) {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if url.starts_with("http://") && headers.is_empty() && !own {
        return Delivery::Direct(url.to_string());
    }
    Delivery::Remote { url: url.to_string(), headers: headers.to_vec() }
}

/// The audio MIME type of a song: googlevideo says it in the URL, the song
/// knows its suffix, else the file or URL ends in an extension.
pub fn mime_of(song: &Song, url: &str) -> String {
    if let Ok(parsed) = url::Url::parse(url)
        && let Some((_, mime)) = parsed.query_pairs().find(|(k, _)| k == "mime")
        && mime.starts_with("audio/")
    {
        return mime.into_owned();
    }
    let ext = song.suffix.clone().filter(|s| !s.is_empty()).or_else(|| {
        let path = url::Url::parse(url).map(|u| u.path().to_string()).unwrap_or_else(|_| url.to_string());
        path.rsplit_once('.').map(|(_, e)| e.to_string())
    });
    listen_dlna::proxy::mime_for(&format!("x.{}", ext.unwrap_or_default())).to_string()
}

/// A short file name with an extension for the proxy URL.
fn proxy_name(song: &Song, mime: &str) -> String {
    let ext = match mime {
        "audio/flac" => "flac",
        "audio/mp4" => "m4a",
        "audio/ogg" => "ogg",
        "audio/opus" => "opus",
        "audio/wav" => "wav",
        "audio/webm" => "webm",
        _ => "mp3",
    };
    format!("{}.{ext}", song.id.chars().filter(char::is_ascii_alphanumeric).take(16).collect::<String>())
}

/// What the renderer shows about the song.
fn meta_of(song: &Song) -> TrackMeta {
    TrackMeta {
        title: song.title.clone(),
        artist: song.artist_line(),
        album: song.album.clone().unwrap_or_default(),
        art_url: None,
        duration: Some(song.duration).filter(|d| !d.is_zero()),
    }
}

/// Resolves the song and registers what the renderer must fetch. Returns its
/// address and MIME type.
pub async fn prepare(
    sources: &super::Sources,
    proxy: &Proxy,
    song: &Song,
) -> Result<(String, String), String> {
    // YouTube Music: the local copy (also what the DJ analyses). The resolved
    // googlevideo address expires and wants headers; the file does not.
    if let Some(source) = sources.get(&song.server_id)
        && source.kind() == SourceKind::YouTubeMusic
        && let Ok(Some(path)) = source.local_copy(song).await
    {
        let mime = mime_of(song, &path.to_string_lossy());
        let url = proxy.register(Source::File { path }, &proxy_name(song, &mime));
        return Ok((url, mime));
    }
    let track = super::stream_track(sources, song).await?;
    let mime = mime_of(song, &track.url);
    // Only the stream's own headers go on; never the account's cookies.
    let headers: Vec<(String, String)> =
        track.headers.into_iter().filter(|(k, _)| !k.eq_ignore_ascii_case("cookie")).collect();
    let url = match delivery(&track.url, &headers) {
        Delivery::Direct(url) => url,
        Delivery::File(path) => proxy.register(Source::File { path }, &proxy_name(song, &mime)),
        Delivery::Remote { url, headers } => {
            proxy.register(Source::Remote { url, headers }, &proxy_name(song, &mime))
        }
    };
    Ok((url, mime))
}

/// Loads the song on the renderer, plays it and moves to `start_at`.
async fn load(
    sources: super::Sources,
    proxy: Arc<Proxy>,
    renderer: Renderer,
    song: Song,
    start_at: Duration,
) -> Result<(), String> {
    let (url, mime) = prepare(&sources, &proxy, &song).await?;
    tracing::info!("casting “{}” to {} ({})", song.title, renderer.name, url.split('?').next().unwrap_or(""));
    renderer.set_uri(&url, &mime, &meta_of(&song)).await.map_err(err)?;
    renderer.play().await.map_err(err)?;
    if start_at >= MIN_RESUME {
        // Renderers only accept a seek once they are playing.
        for _ in 0..25 {
            match renderer.transport_state().await {
                Ok(TransportState::Playing | TransportState::Paused) => break,
                _ => tokio::time::sleep(Duration::from_millis(300)).await,
            }
        }
        renderer.seek(start_at).await.map_err(err)?;
    }
    Ok(())
}

impl Listen {
    /// Playback goes to a renderer.
    pub fn dlna_casting(&self) -> bool {
        self.dlna.cast.is_some()
    }

    /// The name of the device being cast to.
    pub fn dlna_device(&self) -> Option<&str> {
        self.dlna.cast.as_ref().map(|c| c.renderer.name.as_str())
    }

    /// The cast button is on the player bar: renderers were found (or one is in use).
    pub fn dlna_visible(&self) -> bool {
        self.dlna_casting() || (self.config.settings.playback.dlna_enabled && !self.dlna.renderers.is_empty())
    }

    /// Test hook: the renderers a search found.
    #[doc(hidden)]
    pub fn dlna_found_for_test(&mut self, renderers: Vec<Renderer>) {
        self.dlna.renderers = renderers;
    }

    /// Test hook: the current song was loaded on the renderer longer ago than the settle window,
    /// so a STOPPED now counts as its end.
    #[doc(hidden)]
    pub fn dlna_settle_for_test(&mut self) {
        if let Some(cast) = self.dlna.cast.as_mut() {
            cast.loaded_at = None;
        }
    }

    /// Test hook: the device took the current song this long ago.
    #[doc(hidden)]
    pub fn dlna_loaded_ago_for_test(&mut self, ago: Duration) {
        if let Some(cast) = self.dlna.cast.as_mut() {
            cast.loaded_at = Instant::now().checked_sub(ago);
        }
    }

    /// Test hook: one poll of the current song failed.
    #[doc(hidden)]
    pub fn dlna_poll_failed_for_test(&mut self) -> Task<Message> {
        let token = self.play_token;
        self.dlna_polled(token, Err("timeout".into()))
    }

    /// The first search, a moment after start-up.
    pub(super) fn dlna_boot(&mut self) -> Task<Message> {
        if self.demo || self.ephemeral || !self.config.settings.playback.dlna_enabled {
            return Task::none();
        }
        self.dlna.scanning = true;
        Task::perform(
            async {
                tokio::time::sleep(Duration::from_secs(4)).await;
                listen_dlna::discover(SCAN_FOR).await
            },
            |r| Message::Dlna(DlnaMsg::Scanned(r)),
        )
    }

    fn dlna_scan(&mut self) -> Task<Message> {
        if self.dlna.scanning {
            return Task::none();
        }
        self.dlna.scanning = true;
        Task::perform(listen_dlna::discover(SCAN_FOR), |r| Message::Dlna(DlnaMsg::Scanned(r)))
    }

    pub(super) fn dlna_subscriptions(&self) -> Vec<iced::Subscription<Message>> {
        match &self.dlna.cast {
            Some(c) if c.loaded && !c.loading => {
                vec![iced::time::every(POLL).map(|_| Message::Dlna(DlnaMsg::Poll))]
            }
            _ => Vec::new(),
        }
    }

    /// An action on a renderer in the background.
    fn dlna_run<F, Fut>(renderer: Renderer, f: F) -> Task<Message>
    where
        F: FnOnce(Renderer) -> Fut,
        Fut: std::future::Future<Output = Result<(), listen_dlna::Error>> + Send + 'static,
    {
        let device = renderer.name.clone();
        Task::perform(f(renderer), move |result| {
            Message::Dlna(DlnaMsg::Done { device: device.clone(), result: result.map_err(err) })
        })
    }

    /// An action on the connected renderer. Like every iced `Task` it does nothing until it is
    /// returned to the runtime (or batched into what is returned); `let _ =` drops the call.
    fn dlna_call<F, Fut>(&self, f: F) -> Task<Message>
    where
        F: FnOnce(Renderer) -> Fut,
        Fut: std::future::Future<Output = Result<(), listen_dlna::Error>> + Send + 'static,
    {
        match &self.dlna.cast {
            Some(c) => Self::dlna_run(c.renderer.clone(), f),
            None => Task::none(),
        }
    }

    pub(super) fn on_dlna(&mut self, msg: DlnaMsg) -> Task<Message> {
        match msg {
            DlnaMsg::Toggle => {
                self.dlna.open = !self.dlna.open;
                if self.dlna.open {
                    return self.dlna_scan();
                }
            }
            DlnaMsg::Close => self.dlna.open = false,
            DlnaMsg::Scan => return self.dlna_scan(),
            DlnaMsg::SetEnabled(on) => {
                self.config.settings.playback.dlna_enabled = on;
                self.save_config();
                if on {
                    return self.dlna_scan();
                }
                self.dlna.open = false;
                self.dlna.renderers.clear();
                if self.dlna_casting() {
                    return self.dlna_disconnect();
                }
            }
            DlnaMsg::Scanned(found) => {
                self.dlna.scanning = false;
                let casting = self.dlna.cast.as_ref().map(|c| c.renderer.clone());
                self.dlna.renderers = found;
                // The device in use stays listed even when it missed this search.
                if let Some(r) = casting
                    && !self.dlna.renderers.iter().any(|x| x.udn == r.udn)
                {
                    self.dlna.renderers.push(r);
                }
            }
            DlnaMsg::Connect(i) => {
                let Some(renderer) = self.dlna.renderers.get(i).cloned() else { return Task::none() };
                if self.dlna.connecting.is_some()
                    || self.dlna.cast.as_ref().is_some_and(|c| c.renderer == renderer)
                {
                    return Task::none();
                }
                self.dlna.connecting = Some(renderer.name.clone());
                return Task::perform(connect(renderer), |r| {
                    Message::Dlna(DlnaMsg::Connected(r.map(Box::new)))
                });
            }
            DlnaMsg::Connected(result) => return self.dlna_connected(result),
            DlnaMsg::Disconnect => {
                self.dlna.open = false;
                return self.dlna_disconnect();
            }
            DlnaMsg::Loaded { token, result } => {
                if token != self.play_token {
                    return Task::none(); // another song was started meanwhile
                }
                let held = self.load_ended();
                let Some(cast) = self.dlna.cast.as_mut() else { return Task::none() };
                cast.loading = false;
                match result {
                    // Paused or stopped meanwhile: the device stops again, Play hands the song over anew.
                    Ok(()) if held => {
                        self.dlna.resume = Some(self.playback.position).filter(|a| *a >= MIN_RESUME);
                        return self.dlna_stop_task().unwrap_or_else(Task::none);
                    }
                    Ok(()) => {
                        cast.loaded = true;
                        cast.loaded_at = Some(Instant::now());
                        cast.fails = 0;
                        self.playback.playing = true;
                    }
                    Err(e) => {
                        let name = cast.renderer.name.clone();
                        self.playback.playing = false;
                        self.toast_error(format!("{name} could not play this song: {e}"));
                    }
                }
            }
            DlnaMsg::Poll => {
                let Some(cast) = self.dlna.cast.as_mut() else { return Task::none() };
                if cast.polling || !cast.loaded || cast.loading {
                    return Task::none();
                }
                cast.polling = true;
                let (renderer, token) = (cast.renderer.clone(), self.play_token);
                return Task::perform(
                    async move {
                        let state = renderer.transport_state().await.map_err(err)?;
                        let info = renderer.position_info().await.map_err(err)?;
                        Ok(Box::new(Polled { state, info }))
                    },
                    move |result| Message::Dlna(DlnaMsg::Polled { token, result }),
                );
            }
            DlnaMsg::Polled { token, result } => return self.dlna_polled(token, result),
            DlnaMsg::Done { device, result } => {
                if let Err(e) = result {
                    tracing::warn!("DLNA: {device}: {e}");
                    self.toast_warning(format!("{device}: {e}"));
                }
            }
            DlnaMsg::VolumeDone => {
                // Volume changes while the last one was in flight: send the newest.
                let pending = self.dlna.cast.as_mut().and_then(|c| {
                    c.vol_busy = false;
                    c.vol_pending.take()
                });
                if let Some(v) = pending {
                    return self.dlna_send_volume(v);
                }
            }
        }
        Task::none()
    }

    fn dlna_send_volume(&mut self, volume: u8) -> Task<Message> {
        let Some(cast) = self.dlna.cast.as_mut() else { return Task::none() };
        if cast.vol_busy {
            cast.vol_pending = Some(volume);
            return Task::none();
        }
        if !cast.renderer.has_volume() {
            return Task::none();
        }
        cast.vol_busy = true;
        let renderer = cast.renderer.clone();
        Task::perform(
            async move {
                if let Err(e) = renderer.set_volume(volume).await {
                    tracing::warn!("DLNA volume: {e}");
                }
            },
            |()| Message::Dlna(DlnaMsg::VolumeDone),
        )
    }

    fn dlna_connected(&mut self, result: Result<Box<Connected>, String>) -> Task<Message> {
        self.dlna.connecting = None;
        let c = match result {
            Ok(c) => c,
            Err(e) => {
                self.toast_error(format!("Could not connect to the device: {e}"));
                return Task::none();
            }
        };
        self.dlna.open = false;
        let was_playing = self.playback.playing && !self.dlna.cast.as_ref().is_some_and(|c| !c.loaded);
        let at = self.song_position();
        self.restored = None;
        // A station cannot go to a device: it ends, and the queue's song plays there.
        let station = self.radio.active.take().is_some();
        // Switching devices: the old one stops, the local volume stays remembered.
        let (local_volume, old) = match self.dlna.cast.take() {
            Some(old) => (old.local_volume, Some(old.renderer)),
            None => ((self.playback.volume, self.playback.muted), None),
        };
        let mut tasks = Vec::new();
        if let Some(old) = old {
            tasks.push(Self::dlna_run(old, |r| async move { r.stop().await }));
        } else {
            // mpv rests while casting.
            tasks.push(self.mix_cancel("casting started"));
            self.dj_interrupt();
            tasks.push(self.player_task(move |p| async move {
                if station { p.stop().await } else { p.set_paused(true).await }
            }));
            if self.video.on {
                self.video.on = false;
                tasks.push(self.video_sync());
            }
        }
        self.playback.volume = c.volume;
        self.playback.muted = c.muted;
        self.dlna.cast = Some(Cast {
            renderer: c.renderer.clone(),
            proxy: c.proxy,
            local_volume,
            loaded: false,
            loading: false,
            seen_playing: false,
            polling: false,
            fails: 0,
            vol_busy: false,
            vol_pending: None,
            loaded_at: None,
            given_up: false,
        });
        self.toast_info(format!("Casting to {}", c.renderer.name));
        if self.queue.current().is_some() && was_playing {
            // The song goes on where it was.
            self.dlna.resume = Some(at).filter(|a| *a >= MIN_RESUME);
            tasks.push(self.start_again());
        } else {
            self.playback.playing = false;
            self.playback.position = at;
            self.dlna.resume = Some(at).filter(|a| *a >= MIN_RESUME);
        }
        Task::batch(tasks)
    }

    /// Hand the current song to the renderer (called when a song starts while casting).
    pub(super) fn dlna_load(&mut self) -> Task<Message> {
        let Some(song) = self.queue.current().map(|i| i.song.clone()) else { return Task::none() };
        let start_at = self.dlna.resume.take().unwrap_or(Duration::ZERO);
        let Some(cast) = self.dlna.cast.as_mut() else { return Task::none() };
        cast.loaded = false;
        cast.loading = true;
        cast.seen_playing = false;
        cast.given_up = false;
        cast.fails = 0;
        cast.polling = false;
        if start_at > Duration::ZERO {
            self.playback.position = start_at;
        }
        let token = self.play_token;
        let (sources, proxy, renderer) = (self.sources.clone(), cast.proxy.clone(), cast.renderer.clone());
        self.load_begins();
        Task::perform(load(sources, proxy, renderer, song, start_at), move |result| {
            Message::Dlna(DlnaMsg::Loaded { token, result })
        })
    }

    /// Stops the renderer and gives the local volume back. No local playback follows.
    pub(super) fn dlna_release(&mut self) -> Task<Message> {
        let Some(cast) = self.dlna.cast.take() else { return Task::none() };
        self.playback.volume = cast.local_volume.0;
        self.playback.muted = cast.local_volume.1;
        self.dlna.resume = None;
        self.load_ended();
        Self::dlna_run(cast.renderer, |r| async move { r.stop().await })
    }

    /// Asks the device to stop because Listen leaves (a `Task` no longer runs then); the answer comes
    /// through the receiver.
    pub(super) fn dlna_leave(&mut self) -> Option<std::sync::mpsc::Receiver<()>> {
        let cast = self.dlna.cast.take()?;
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        let (done, wait) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            if let Err(e) = cast.renderer.stop().await {
                tracing::warn!("{} did not stop: {e}", cast.renderer.name);
            }
            let _ = done.send(());
        });
        Some(wait)
    }

    /// "This computer": the song goes on here at the same position.
    fn dlna_disconnect(&mut self) -> Task<Message> {
        let position = self.playback.position;
        let was_playing = self.playback.playing && self.dlna.cast.as_ref().is_some_and(|c| c.loaded);
        let stop = self.dlna_release();
        self.toast_info("Playing on this computer again.".into());
        if self.queue.current().is_none() {
            self.playback.playing = false;
            return stop;
        }
        if was_playing {
            let start = self.start_current_at(position);
            return Task::batch([stop, start]);
        }
        // Paused: it waits here, and the next Play starts it at that position.
        self.wait_at(position);
        stop
    }

    fn dlna_polled(&mut self, token: u64, result: Result<Box<Polled>, String>) -> Task<Message> {
        let Some(cast) = self.dlna.cast.as_mut() else { return Task::none() };
        cast.polling = false;
        if token != self.play_token || !cast.loaded {
            return Task::none();
        }
        let polled = match result {
            Ok(p) => {
                cast.fails = 0;
                p
            }
            Err(e) => {
                cast.fails += 1;
                tracing::warn!("DLNA poll failed ({}): {e}", cast.fails);
                if cast.fails >= DLNA_MAX_POLL_FAILS {
                    let name = cast.renderer.name.clone();
                    self.toast_error(format!("Lost the connection to {name}; playing on this computer."));
                    // It is asked to stop as well, but that it does not answer is known by now.
                    return self.dlna_disconnect().then(|m| match m {
                        Message::Dlna(DlnaMsg::Done { .. }) => Task::none(),
                        m => Task::done(m),
                    });
                }
                return Task::none();
            }
        };
        let Polled { state, info } = *polled;
        let settled = cast.loaded_at.is_none_or(|t| t.elapsed() > END_SETTLE);
        let stopped = matches!(state, TransportState::Stopped | TransportState::NoMedia);
        let ended = stopped && cast.seen_playing && settled;
        let never_began =
            stopped && !cast.seen_playing && cast.loaded_at.is_some_and(|t| t.elapsed() > START_LIMIT);
        if matches!(state, TransportState::Playing | TransportState::Paused) {
            cast.seen_playing = true;
            cast.given_up = false;
        }
        let mut tasks = Vec::new();
        if let Some(d) = info.duration {
            tasks.push(self.apply_player_event(PlayerEvent::Duration(d)));
        }
        match state {
            TransportState::Playing => {
                self.playback.playing = true;
                if let Some(pos) = info.position {
                    tasks.push(self.apply_player_event(PlayerEvent::Position(pos)));
                }
            }
            TransportState::Paused => {
                self.playback.playing = false;
                if let Some(pos) = info.position {
                    self.playback.position = pos;
                }
            }
            // The device went to sleep during a pause: the song stays where it is, Play hands it over again.
            _ if ended && !self.playback.playing && !self.dlna_near_end() => self.dlna_unloaded(),
            _ if ended => tasks.push(self.dlna_song_ended()),
            _ if never_began && self.playback.playing => {
                let name = self.dlna_device().unwrap_or_default().to_string();
                if let Some(c) = self.dlna.cast.as_mut() {
                    c.given_up = true;
                }
                self.playback.playing = false;
                let reason = crate::i18n::tr("request timed out");
                self.toast_error(crate::i18n::trf("{} could not play this song: {}", &[&name, &reason]));
                // Its answer would only be a second message about the same song.
                tasks.push(self.dlna_call(|r| async move { r.stop().await }).discard());
            }
            _ => {}
        }
        Task::batch(tasks)
    }

    /// The device has no song any more: the next Play loads the current one.
    fn dlna_unloaded(&mut self) {
        if let Some(c) = self.dlna.cast.as_mut() {
            c.seen_playing = false;
            c.loaded = false;
        }
    }

    /// The current song is as good as over.
    fn dlna_near_end(&self) -> bool {
        let length = self.playback.duration.or_else(|| self.queue.current().map(|i| i.song.duration));
        length.is_some_and(|l| self.playback.position + END_TOLERANCE >= l)
    }

    /// The renderer finished the song: the next one, or the end of the queue.
    pub(super) fn dlna_song_ended(&mut self) -> Task<Message> {
        self.dlna_unloaded();
        if self.queue.peek_next().is_none() {
            return self.queue_ran_out().unwrap_or_else(Task::none);
        }
        let finished = self.queue.current().map(|i| i.song.title.clone());
        self.queue.advance();
        let sleep = self.sleep_advanced(finished);
        if !self.playback.playing {
            // The sleep timer ended it: the next song waits, paused.
            self.bump_token();
            self.playback.position = Duration::ZERO;
            self.playback.reset_scrobble();
            return Task::batch([sleep, self.on_track_changed()]);
        }
        Task::batch([sleep, self.start_current()])
    }

    /// Transport messages while casting. `Some` = handled here.
    pub(super) fn dlna_intercept(&mut self, message: &Message) -> Option<Task<Message>> {
        let cast = self.dlna.cast.as_ref()?;
        let (loaded, loading) = (cast.loaded && !cast.given_up, cast.loading);
        match message {
            Message::TogglePlay if self.queue.current().is_some() => {
                if loading {
                    self.held = !self.held;
                    self.playback.playing = !self.held;
                    return Some(Task::none());
                }
                self.waiting = None; // Play tries at once
                if let Some(task) = self.keep_going() {
                    return Some(task);
                }
                if !loaded {
                    // Nothing on the device yet (connected while paused, or the song ended).
                    let at = self.restored.take().unwrap_or(self.playback.position);
                    self.dlna.resume = Some(at).filter(|a| *a >= MIN_RESUME);
                    // From the start it is a new play.
                    return Some(if at.is_zero() { self.start_current() } else { self.start_again() });
                }
                let pause = self.playback.playing;
                if let Some(c) = self.dlna.cast.as_mut().filter(|c| !pause && !c.seen_playing) {
                    c.loaded_at = Some(Instant::now()); // it was stopped and begins again
                }
                self.playback.playing = !pause;
                Some(
                    self.dlna_call(
                        move |r| async move { if pause { r.pause().await } else { r.play().await } },
                    ),
                )
            }
            Message::Stop => {
                self.playback.playing = false;
                self.playback.position = Duration::ZERO;
                self.playback.halt();
                self.stay_quiet();
                self.held = loading;
                if let Some(c) = self.dlna.cast.as_mut() {
                    c.seen_playing = false;
                }
                Some(self.dlna_call(|r| async move { r.stop().await }))
            }
            Message::Seek(secs) => {
                let Some(pos) = super::seek_position(*secs) else { return Some(Task::none()) };
                self.playback.position = pos;
                if !loaded {
                    self.restored = None;
                    self.dlna.resume = Some(pos).filter(|a| *a >= MIN_RESUME);
                    return Some(Task::none());
                }
                Some(self.dlna_call(move |r| async move { r.seek(pos).await }))
            }
            Message::Volume(v) => {
                self.playback.volume = v.round().clamp(0.0, 100.0) as u8;
                let unmute = if self.playback.muted {
                    self.playback.muted = false;
                    self.dlna_call(|r| async move { r.set_mute(false).await })
                } else {
                    Task::none()
                };
                Some(Task::batch([unmute, self.dlna_send_volume(self.playback.volume)]))
            }
            Message::ToggleMute => {
                self.playback.muted = !self.playback.muted;
                let muted = self.playback.muted;
                Some(self.dlna_call(move |r| async move { r.set_mute(muted).await }))
            }
            _ => None,
        }
    }

    /// Stops the renderer when the queue ends (called from `stop_player`).
    pub(super) fn dlna_stop_task(&mut self) -> Option<Task<Message>> {
        self.dlna.cast.as_ref()?;
        self.dlna_unloaded();
        Some(self.dlna_call(|r| async move { r.stop().await }))
    }
}

/// Starts the proxy on the LAN address that reaches the device, checks it answers, reads its volume.
async fn connect(renderer: Renderer) -> Result<Connected, String> {
    let ip = renderer.ip().ok_or("the device has no address")?;
    let local = listen_dlna::local_ip_for(ip).ok_or("no network route to the device")?;
    let proxy =
        Proxy::start(SocketAddr::new(local, 0)).await.map_err(|e| format!("the stream server: {e}"))?;
    renderer.transport_state().await.map_err(err)?;
    let (volume, muted) = if renderer.has_volume() {
        (renderer.volume().await.unwrap_or(50), renderer.muted().await.unwrap_or(false))
    } else {
        (50, false)
    };
    Ok(Connected { renderer, proxy: Arc::new(proxy), volume, muted })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_auto_dj_asks_again_at_once_when_the_queue_ends_on_a_device() {
        let mut s = Listen::boot(&crate::Args { demo: true, ..crate::Args::default() }).0;
        s.queue.set(crate::demo::album_songs(0)[..1].to_vec(), 0);
        s.autodj_fails = 2;
        s.autodj_again = Some(Instant::now() + Duration::from_secs(40));
        let _ = s.dlna_song_ended();
        assert!(s.playback.idle && !s.playback.playing);
        assert!(s.autodj_again.is_some_and(|at| at <= Instant::now()));
        assert_eq!(s.autodj_fails, 0);
    }

    fn song(suffix: Option<&str>) -> Song {
        let mut s = crate::demo::album_songs(0).remove(0);
        s.suffix = suffix.map(str::to_string);
        s
    }

    #[test]
    fn only_bare_http_goes_out_directly() {
        assert_eq!(
            delivery("http://nas/stream?id=1", &[]),
            Delivery::Direct("http://nas/stream?id=1".into())
        );
        assert!(matches!(delivery("https://nas/stream?id=1", &[]), Delivery::Remote { .. }));
        // This computer's own address means the device itself over there.
        for own in ["http://localhost:4533/a", "http://127.0.0.1/a", "http://[::1]:4533/a"] {
            assert!(matches!(delivery(own, &[]), Delivery::Remote { .. }), "{own}");
        }
        let h = vec![("User-Agent".to_string(), "x".to_string())];
        assert!(matches!(delivery("http://x/a", &h), Delivery::Remote { .. }));
        assert_eq!(delivery("/home/me/a.flac", &[]), Delivery::File("/home/me/a.flac".into()));
    }

    /// Local folders hand out `file://` addresses with encoded characters; offline copies come as plain
    /// paths, in which a `%20` really belongs to the name.
    #[test]
    fn local_files_are_served_under_their_real_name() {
        #[cfg(not(windows))]
        let (path, plain) = ("/music/My Album, 1/01 J\u{fc}rgen #1 100%.flac", "/music/a%20b.flac");
        #[cfg(windows)]
        let (path, plain) = ("C:\\music\\My Album, 1\\01 J\u{fc}rgen #1 100%.flac", r"C:\music\a%20b.flac");
        let url = url::Url::from_file_path(path).unwrap();
        assert!(url.as_str().contains("%20"), "{url}");
        assert_eq!(delivery(url.as_str(), &[]), Delivery::File(path.into()));
        assert_eq!(delivery(plain, &[]), Delivery::File(plain.into()));
    }

    #[test]
    fn mime_comes_from_the_url_then_the_suffix_then_the_extension() {
        let url = "https://rr1.googlevideo.com/videoplayback?mime=audio%2Fwebm&id=1";
        assert_eq!(mime_of(&song(None), url), "audio/webm");
        assert_eq!(mime_of(&song(Some("flac")), "http://nas/stream?id=1"), "audio/flac");
        assert_eq!(mime_of(&song(None), "/music/a.m4a"), "audio/mp4");
        assert_eq!(mime_of(&song(None), "http://nas/stream?id=1"), "audio/mpeg");
    }
}
