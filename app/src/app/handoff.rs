//! Handoff between devices: each device tells listen-server what it plays (`/v1/now`), shows what the
//! others play, and takes the music over — song, position and queue — when Play is pressed here or a
//! new audio output turns up here (headphones connected) while another device plays or just stopped.
//! The device that lost the music pauses. Wire format and rules: `docs/handoff.md`.

use super::history_sync;
use super::play_mode::PlayMode;
use super::{Listen, Message};
use iced::Task;
use listen_core::config::ServerConfig;
use listen_core::model::Song;
use listen_core::queue::Repeat;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::{Duration, Instant};

/// How often the state is checked (and sent when it changed).
pub const TICK: Duration = Duration::from_secs(2);
/// While playing, the state goes out at least this often, so the others know it still plays.
const HEARTBEAT: Duration = Duration::from_secs(20);
/// A playing device not heard from for this long is taken as gone (app closed, no network).
const LIVE_MS: u64 = 75_000;
/// Play pressed here continues another device that stopped at most this long ago.
const PLAY_WINDOW_MS: u64 = 10 * 60_000;
/// A new audio output here takes over a device that stopped at most this long ago (its headphones
/// went away, so it paused).
const DEVICE_WINDOW_MS: u64 = 3 * 60_000;
/// Songs before and after the current one that go along with the queue.
const QUEUE_BEFORE: usize = 20;
const QUEUE_AFTER: usize = 150;
/// The long poll's wait (the server holds at most 30 s).
const WAIT_S: u64 = 25;
/// Whole-request limit of every handoff request: a poll is held up to [`WAIT_S`] by the server.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(WAIT_S + 15);

/// Where in the sent queue (the queue `positions` without DJ bridge stretches) the song at queue
/// position `at` is. During a bridge that is the song after it, or the last one sent when none follows.
fn sent_index(positions: &[usize], at: usize) -> usize {
    positions.iter().position(|&p| p >= at).unwrap_or(positions.len().saturating_sub(1))
}

/// The play-mode settings that travel with the music (`"modes"` in the record, `docs/handoff.md`). Every
/// field is optional on the way in: a record from an older app has none, a newer app may send fields this
/// one does not know, and an unknown value leaves that setting as it is here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Modes {
    pub play_mode: Option<PlayMode>,
    pub repeat: Option<Repeat>,
    pub album_play: Option<bool>,
    pub skip_singles: Option<bool>,
    pub focus: Option<bool>,
    /// Heart-rate tempo: sent so the others can show it, never applied (it needs this device's own
    /// heart-rate sensor).
    pub heart_rate: Option<bool>,
}

impl PlayMode {
    /// The mode's name on the wire.
    pub fn wire(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shuffle => "shuffle",
            Self::AutoDj => "auto_dj",
            Self::AiDj => "ai_dj",
        }
    }

    pub fn from_wire(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.wire() == name)
    }
}

fn repeat_wire(r: Repeat) -> &'static str {
    match r {
        Repeat::Off => "off",
        Repeat::One => "one",
        Repeat::All => "all",
    }
}

fn repeat_from_wire(name: &str) -> Option<Repeat> {
    [Repeat::Off, Repeat::One, Repeat::All].into_iter().find(|r| repeat_wire(*r) == name)
}

impl Modes {
    pub fn to_json(&self) -> Value {
        let mut out = serde_json::Map::new();
        if let Some(m) = self.play_mode {
            out.insert("play_mode".into(), json!(m.wire()));
        }
        if let Some(r) = self.repeat {
            out.insert("repeat".into(), json!(repeat_wire(r)));
        }
        for (key, v) in [
            ("album_play", self.album_play),
            ("skip_singles", self.skip_singles),
            ("focus", self.focus),
            ("heart_rate", self.heart_rate),
        ] {
            if let Some(v) = v {
                out.insert(key.into(), json!(v));
            }
        }
        Value::Object(out)
    }

    /// The modes of a record, or `None` when it has none (an app from before modes travelled).
    pub fn of_record(record: &Value) -> Option<Self> {
        let m = record.get("modes")?.as_object()?;
        let flag = |k: &str| m.get(k).and_then(Value::as_bool);
        Some(Self {
            play_mode: m.get("play_mode").and_then(Value::as_str).and_then(PlayMode::from_wire),
            repeat: m.get("repeat").and_then(Value::as_str).and_then(repeat_from_wire),
            album_play: flag("album_play"),
            skip_singles: flag("skip_singles"),
            focus: flag("focus"),
            heart_rate: flag("heart_rate"),
        })
    }
}

/// Another device as listen-server reports it.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Remote {
    pub device: String,
    pub name: String,
    pub kind: String,
    pub playing: bool,
    pub position_s: f64,
    /// `{"server_key", "song"}`.
    pub song: Option<Value>,
    pub seq: u64,
    pub at_ms: u64,
    pub played_ms: u64,
    pub took_from: Option<String>,
    pub took_seq: u64,
    pub started_seq: u64,
    pub queue_len: usize,
}

impl Remote {
    /// The song's title and artists, for the strip over the player bar.
    pub fn title(&self) -> Option<(String, String)> {
        let song = self.song.as_ref()?.get("song")?;
        let title = song.get("title")?.as_str()?.to_string();
        let artists = song
            .get("artists")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|x| x.get("name")?.as_str()).collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        Some((title, artists))
    }

    pub fn label(&self) -> &str {
        if self.name.is_empty() { &self.device } else { &self.name }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Listing {
    pub seq: u64,
    pub now_ms: u64,
    pub devices: Vec<Remote>,
}

/// What made this device take over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Play was pressed here.
    Play,
    /// A new audio output appeared here.
    Output,
    /// "Play here" on the strip.
    Button,
}

#[derive(Debug, Clone)]
pub enum HandoffMsg {
    Tick,
    Polled(Result<Listing, String>),
    Published(Result<(), String>),
    Outputs(Vec<String>),
    /// The device's full record (with the queue) for a takeover.
    Fetched(Trigger, Result<Value, String>),
    PlayHere(String),
}

/// What was last sent: playing, the song (uid), the queue fingerprint, the modes.
type Sig = (bool, Option<u64>, u64, Modes);

/// A queue's fingerprint and how many of its songs went out.
type SentQueue = (u64, usize);

/// A state on its way; what it carries counts as sent once it has arrived.
#[derive(Debug)]
struct Publishing {
    queue: Option<SentQueue>,
    took_from: Option<String>,
}

#[derive(Debug, Default)]
pub struct Handoff {
    /// The last answer and when it came (to place the server clock).
    pub listing: Option<(Listing, Instant)>,
    polling: bool,
    retry_at: Option<Instant>,
    publishing: Option<Publishing>,
    sent: Option<(Sig, Instant, f64)>,
    /// The queue listen-server has from this device.
    queue_sent: Option<SentQueue>,
    /// Set by a takeover; goes out with the next state.
    took_from: Option<String>,
    /// The newest takeover from this device already acted on.
    handled_took: u64,
    outputs: Option<HashSet<String>>,
    checking_outputs: bool,
    fetching: bool,
    /// When the takeover on its way was asked for (see `asks`).
    asked: Option<u64>,
    /// The next Play is a plain play (a takeover that could not happen).
    bypass: bool,
    ticks: u32,
}

/// This computer's name for the others: the host name up to its first dot.
pub fn device_name() -> String {
    let name = |h: String| h.trim().split('.').next().map(str::to_string).filter(|h| !h.is_empty());
    let read = |p: &str| std::fs::read_to_string(p).ok().and_then(name);
    std::env::var("COMPUTERNAME")
        .ok()
        .and_then(name)
        .or_else(|| read("/etc/hostname"))
        .or_else(|| read("/proc/sys/kernel/hostname"))
        .or_else(|| std::env::var("HOSTNAME").ok().and_then(name))
        .unwrap_or_else(|| "Computer".into())
}

/// The server's clock now, from the last answer.
fn server_now(listing: &Listing, got: Instant) -> u64 {
    listing.now_ms + got.elapsed().as_millis() as u64
}

fn live(d: &Remote, now_ms: u64) -> bool {
    d.playing && now_ms.saturating_sub(d.at_ms) < LIVE_MS
}

/// The other devices that play right now, the most recent first.
pub fn playing_elsewhere<'a>(listing: &'a Listing, now_ms: u64, me: &str) -> Vec<&'a Remote> {
    listing.devices.iter().filter(|d| d.device != me && d.song.is_some() && live(d, now_ms)).collect()
}

/// The device to take the music from: one that plays now, else one that played more recently than
/// this device and stopped within the trigger's window.
pub fn candidate<'a>(listing: &'a Listing, now_ms: u64, me: &str, trigger: Trigger) -> Option<&'a Remote> {
    let mine = listing.devices.iter().find(|d| d.device == me).map_or(0, |d| d.played_ms);
    let window = match trigger {
        Trigger::Play | Trigger::Button => PLAY_WINDOW_MS,
        Trigger::Output => DEVICE_WINDOW_MS,
    };
    let others = || listing.devices.iter().filter(|d| d.device != me && d.song.is_some());
    if let Some(d) = others().filter(|d| live(d, now_ms)).max_by_key(|d| d.at_ms) {
        return Some(d);
    }
    others()
        .filter(|d| d.played_ms > mine && now_ms.saturating_sub(d.played_ms) < window)
        .max_by_key(|d| d.played_ms)
}

/// A song as it travels: the server named the same way on every device (`docs/history-sync.md`).
pub fn wire_song(song: &Song, servers: &[ServerConfig]) -> Value {
    let key = match servers.iter().find(|s| s.id == song.server_id) {
        Some(s) if s.kind == song.source => history_sync::key_of(s),
        _ if song.source == listen_core::model::SourceKind::YouTubeMusic => {
            history_sync::source_name(song.source)
        }
        _ => format!("{}:{}", history_sync::source_name(song.source), song.server_id.0),
    };
    json!({ "server_key": key, "song": song })
}

/// A song from another device with this computer's server, or `None` when it has no such server.
pub fn local_song(item: &Value, servers: &[ServerConfig]) -> Option<Song> {
    let mut song: Song = serde_json::from_value(item.get("song")?.clone()).ok()?;
    let key = item.get("server_key").and_then(Value::as_str).unwrap_or_default();
    let server = history_sync::local_server(key, song.source, servers)?;
    song.server_id = server.id.clone();
    Some(song)
}

/// The queue to play from a device's record: the songs this computer can play and where to start.
pub fn queue_of(record: &Value, servers: &[ServerConfig]) -> Option<(Vec<Song>, usize)> {
    let mut songs = Vec::new();
    let mut start = None;
    if let Some(q) = record.get("queue") {
        let index = q.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        for (i, item) in q.get("items").and_then(Value::as_array).into_iter().flatten().enumerate() {
            if let Some(song) = local_song(item, servers) {
                if i == index {
                    start = Some(songs.len());
                }
                songs.push(song);
            }
        }
    }
    if start.is_none() {
        // No queue sent, or its current song does not play here: the song alone.
        let song = local_song(record.get("song")?, servers)?;
        songs = vec![song];
        start = Some(0);
    }
    Some((songs, start?))
}

/// Where the other device is in its song now.
pub fn position_of(record: &Value) -> f64 {
    let pos = record.get("position_s").and_then(Value::as_f64).unwrap_or(0.0);
    let playing = record.get("playing").and_then(Value::as_bool).unwrap_or(false);
    let now = record.get("now_ms").and_then(Value::as_u64).unwrap_or(0);
    let at = record.get("at_ms").and_then(Value::as_u64).unwrap_or(0);
    if playing && now > at { pos + (now - at) as f64 / 1000.0 } else { pos }
}

fn failed(e: reqwest::Error) -> String {
    e.without_url().to_string()
}

async fn get_json<T: serde::de::DeserializeOwned>(
    http: reqwest::Client,
    url: String,
    token: String,
) -> Result<T, String> {
    let response = http.get(url).timeout(REQUEST_TIMEOUT).bearer_auth(token).send().await.map_err(failed)?;
    let text = response.error_for_status().map_err(failed)?.text().await.map_err(failed)?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

impl Listen {
    fn handoff_base(&self) -> Option<(String, String)> {
        if !self.config.settings.history.handoff || self.ephemeral || self.demo || self.mock_playback() {
            return None;
        }
        let server = self.listen_server()?;
        Some((format!("{}/", server.base), server.token))
    }

    /// A song plays here. (A fresh mpv reports "not paused" while idle with an empty queue.)
    pub(super) fn playing_here(&self) -> bool {
        self.playback.playing && self.radio.active.is_none() && self.queue.current().is_some()
    }

    pub(super) fn handoff_on(&self) -> bool {
        self.handoff_base().is_some()
    }

    /// The play-mode settings as they go out with every state.
    pub(super) fn handoff_modes(&self) -> Modes {
        let playback = &self.config.settings.playback;
        Modes {
            play_mode: Some(self.play_mode()),
            repeat: Some(self.queue.repeat),
            album_play: Some(playback.album_play),
            skip_singles: Some(playback.skip_singles),
            focus: Some(self.focus_on()),
            heart_rate: Some(self.hr_on()),
        }
    }

    /// Takes over another device's modes, each through the setter the user's own switch uses (saved
    /// like a switch), after the taken-over queue was set and before it starts. Nothing here edits that
    /// queue: it arrives expanded and shuffled the way it played there.
    pub(super) fn handoff_apply_modes(&mut self, modes: &Modes) -> Task<Message> {
        use super::settings_msg::Setting;
        let mut tasks = Vec::new();
        // The play mode through the play-mode button's setter: the Auto-DJ and the AI DJ start (and
        // reseed from the song taken over) as if switched here; the AI DJ without a key here warns and
        // leaves the mode as it is.
        // (Always through the setter: the shuffle flag already came with the queue, so `play_mode` may
        // read Shuffle while the Auto-DJ switch is still on; the setter changes only what differs.)
        match modes.play_mode {
            // Already the AI DJ here: it goes on from the song taken over, as after a list started with Play.
            Some(PlayMode::AiDj) if self.ai_dj_on() => self.dj_reseed(),
            Some(mode) => tasks.push(self.set_play_mode(mode)),
            None => {}
        }
        if let Some(r) = modes.repeat {
            self.queue.repeat = r;
        }
        if let Some(v) = modes.skip_singles
            && v != self.config.settings.playback.skip_singles
        {
            tasks.push(self.change_setting(Setting::SkipSingles(v)));
        }
        if let Some(v) = modes.album_play
            && v != self.album_play_on()
        {
            // The Album Play switch's setter: the queue taken over has no DJ picks to swap and no album
            // tracks of its own marked to take out, so it only sets the switch (and shuffle in albums).
            tasks.push(self.change_setting(Setting::AlbumPlay(v)));
        }
        if let Some(v) = modes.focus {
            tasks.push(self.on_focus(super::focus::FocusMsg::Set(v)));
        }
        Task::batch(tasks)
    }

    pub(super) fn on_handoff(&mut self, msg: HandoffMsg) -> Task<Message> {
        match msg {
            HandoffMsg::Tick => self.handoff_tick(),
            HandoffMsg::Polled(result) => self.handoff_polled(result),
            HandoffMsg::Published(result) => {
                let sent = self.handoff.publishing.take();
                match result {
                    Ok(()) => {
                        if let Some(sent) = sent {
                            self.handoff.queue_sent = sent.queue.or(self.handoff.queue_sent);
                            if sent.took_from == self.handoff.took_from {
                                self.handoff.took_from = None;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::debug!("handoff: sending the state failed: {e}");
                        self.handoff.sent = None;
                    }
                }
                Task::none()
            }
            HandoffMsg::Outputs(names) => self.handoff_outputs(names),
            HandoffMsg::Fetched(trigger, result) => self.handoff_take(trigger, result),
            HandoffMsg::PlayHere(device) => self.handoff_fetch(Trigger::Button, device),
        }
    }

    fn handoff_tick(&mut self) -> Task<Message> {
        if !self.handoff_on() {
            return Task::none();
        }
        self.handoff.ticks = self.handoff.ticks.wrapping_add(1);
        let mut tasks = vec![self.handoff_poll(), self.handoff_publish(false)];
        if self.handoff.ticks.is_multiple_of(2)
            && !self.handoff.checking_outputs
            && let Some(player) = self.decks.active_player()
        {
            self.handoff.checking_outputs = true;
            tasks.push(Task::perform(
                async move { player.audio_devices().await.map(|l| l.into_iter().map(|(n, _)| n).collect()) },
                |r: Result<Vec<String>, _>| Message::Handoff(HandoffMsg::Outputs(r.unwrap_or_default())),
            ));
        }
        Task::batch(tasks)
    }

    fn handoff_poll(&mut self) -> Task<Message> {
        if self.handoff.polling || self.handoff.retry_at.is_some_and(|t| Instant::now() < t) {
            return Task::none();
        }
        let Some((base, token)) = self.handoff_base() else { return Task::none() };
        let after = self.handoff.listing.as_ref().map_or(0, |(l, _)| l.seq);
        self.handoff.polling = true;
        let url = format!("{base}v1/now?after={after}&wait={WAIT_S}");
        let http = self.http.clone();
        Task::perform(get_json::<Listing>(http, url, token), |r| Message::Handoff(HandoffMsg::Polled(r)))
    }

    fn handoff_polled(&mut self, result: Result<Listing, String>) -> Task<Message> {
        self.handoff.polling = false;
        let listing = match result {
            Ok(l) => l,
            Err(e) => {
                tracing::debug!("handoff: {e}");
                self.handoff.retry_at = Some(Instant::now() + Duration::from_secs(15));
                return Task::none();
            }
        };
        self.handoff.retry_at = None;
        let me = listen_analysis::store::machine_id();
        let own = listing.devices.iter().find(|d| d.device == me);
        let started = own.map_or(0, |d| d.started_seq);
        // A listen-server that was started again no longer knows this device's queue.
        if self.handoff.queue_sent.is_some_and(|(_, len)| own.map_or(0, |d| d.queue_len) < len) {
            self.handoff.queue_sent = None;
            self.handoff.sent = None;
        }
        // Another device took the music from this one: stop here.
        let taken = listing
            .devices
            .iter()
            .filter(|d| d.took_from.as_deref() == Some(me.as_str()) && d.took_seq > started)
            .filter(|d| d.took_seq > self.handoff.handled_took)
            .max_by_key(|d| d.took_seq)
            .map(|d| (d.took_seq, d.label().to_string()));
        self.handoff.listing = Some((listing, Instant::now()));
        let mut tasks = vec![self.handoff_poll()];
        if let Some((seq, name)) = taken {
            self.handoff.handled_took = seq;
            // Neither a song that waits for its server nor one being fetched may start beside it.
            self.stay_quiet();
            if self.playing_here() {
                tracing::info!("handoff: {name} took over; pausing here");
                self.toast_info(crate::i18n::trf("Now playing on {}.", &[&name]));
                tasks.push(Task::done(Message::TogglePlay));
            }
        }
        Task::batch(tasks)
    }

    /// Sends this device's state when it changed (or as a heartbeat while playing).
    fn handoff_publish(&mut self, force: bool) -> Task<Message> {
        if self.handoff.publishing.is_some() {
            return Task::none();
        }
        let Some((base, token)) = self.handoff_base() else { return Task::none() };
        let Some(body) = self.handoff_state(force) else { return Task::none() };
        let url = format!("{base}v1/now/{}", listen_analysis::store::machine_id());
        let http = self.http.clone();
        Task::perform(
            async move {
                let r = http
                    .put(url)
                    .timeout(REQUEST_TIMEOUT)
                    .bearer_auth(token)
                    .json(&body)
                    .send()
                    .await
                    .map_err(failed)?;
                r.error_for_status().map(|_| ()).map_err(failed)
            },
            |r| Message::Handoff(HandoffMsg::Published(r)),
        )
    }

    /// The state to send now, if one is due; it is on its way from here on.
    fn handoff_state(&mut self, force: bool) -> Option<Value> {
        let current = if self.radio.active.is_some() { None } else { self.queue.current() };
        let playing = self.playing_here();
        let pos = self.song_position().as_secs_f64();
        let queue_sig = self.queue.signature();
        let modes = self.handoff_modes();
        let sig: Sig = (playing, current.map(|i| i.uid), queue_sig, modes.clone());
        let due = match &self.handoff.sent {
            None => true,
            Some((s, at, sent_pos)) => {
                let expected = if playing { sent_pos + at.elapsed().as_secs_f64() } else { *sent_pos };
                *s != sig
                    || (playing && at.elapsed() >= HEARTBEAT)
                    || (pos - expected).abs() > 3.0
                    || self.handoff.took_from.is_some()
            }
        };
        if !due && !force {
            return None;
        }
        let servers = &self.config.servers;
        let mut body = json!({
            "name": device_name(),
            "kind": "desktop",
            "playing": playing,
            "position_s": pos,
            "song": current.filter(|i| i.bridge.is_none()).map(|i| wire_song(&i.song, servers)),
            "modes": modes.to_json(),
        });
        let mut queue = None;
        if self.handoff.queue_sent.is_none_or(|(sig, _)| sig != queue_sig) && self.radio.active.is_none() {
            let at = self.queue.current_position().unwrap_or(0);
            let from = at.saturating_sub(QUEUE_BEFORE);
            let items: Vec<(usize, Value)> = (from..(at + QUEUE_AFTER + 1).min(self.queue.len()))
                .filter_map(|p| self.queue.item_at(p).map(|i| (p, i)))
                .filter(|(_, i)| i.bridge.is_none())
                .map(|(p, i)| (p, wire_song(&i.song, servers)))
                .collect();
            let index = sent_index(&items.iter().map(|(p, _)| *p).collect::<Vec<_>>(), at);
            queue = Some((queue_sig, items.len()));
            body["queue"] =
                json!({ "index": index, "items": items.into_iter().map(|(_, v)| v).collect::<Vec<_>>() });
        }
        let took_from = self.handoff.took_from.clone();
        if let Some(from) = &took_from {
            body["took_from"] = json!(from);
        }
        self.handoff.sent = Some((sig, Instant::now(), pos));
        self.handoff.publishing = Some(Publishing { queue, took_from });
        Some(body)
    }

    /// Play pressed while nothing plays here: take over another device when one qualifies.
    pub(super) fn handoff_on_play(&mut self) -> Option<Task<Message>> {
        if std::mem::take(&mut self.handoff.bypass) || self.playing_here() || !self.handoff_on() {
            return None;
        }
        let device = self.handoff_candidate(Trigger::Play)?;
        Some(self.handoff_fetch(Trigger::Play, device))
    }

    fn handoff_candidate(&self, trigger: Trigger) -> Option<String> {
        let (listing, got) = self.handoff.listing.as_ref()?;
        // An answer older than a minute (no connection) is not trusted.
        if got.elapsed() > Duration::from_secs(WAIT_S + 35) {
            return None;
        }
        let me = listen_analysis::store::machine_id();
        candidate(listing, server_now(listing, *got), &me, trigger).map(|d| d.device.clone())
    }

    fn handoff_outputs(&mut self, names: Vec<String>) -> Task<Message> {
        self.handoff.checking_outputs = false;
        if names.is_empty() {
            return Task::none();
        }
        let now: HashSet<String> = names.into_iter().filter(|n| n != "auto").collect();
        let added: Vec<String> = match &self.handoff.outputs {
            Some(before) => now.difference(before).cloned().collect(),
            None => Vec::new(),
        };
        self.handoff.outputs = Some(now);
        if added.is_empty() || self.playing_here() || self.asks.play_coming() {
            return Task::none();
        }
        let Some(device) = self.handoff_candidate(Trigger::Output) else { return Task::none() };
        tracing::info!("handoff: new audio output {added:?}; taking over from {device}");
        self.handoff_fetch(Trigger::Output, device)
    }

    fn handoff_fetch(&mut self, trigger: Trigger, device: String) -> Task<Message> {
        self.handoff.asked = Some(match trigger {
            Trigger::Play | Trigger::Button => self.asks.player(),
            Trigger::Output => self.asks.number(),
        });
        if self.handoff.fetching {
            return Task::none();
        }
        let Some((base, token)) = self.handoff_base() else { return Task::none() };
        self.handoff.fetching = true;
        let http = self.http.clone();
        let url = format!("{base}v1/now/{device}");
        Task::perform(get_json::<Value>(http, url, token), move |r| {
            Message::Handoff(HandoffMsg::Fetched(trigger, r))
        })
    }

    fn handoff_take(&mut self, trigger: Trigger, result: Result<Value, String>) -> Task<Message> {
        self.handoff.fetching = false;
        if self.handoff.asked.take().is_some_and(|n| self.asks.called_off(super::asks::Ask::Play, n)) {
            return Task::none();
        }
        let fallback = |s: &mut Self| {
            if trigger == Trigger::Play {
                s.handoff.bypass = true;
                Task::done(Message::TogglePlay)
            } else {
                Task::none()
            }
        };
        let record = match result {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("handoff: fetching the other device failed: {e}");
                return fallback(self);
            }
        };
        let name = record.get("name").and_then(Value::as_str).unwrap_or("another device").to_string();
        let device = record.get("device").and_then(Value::as_str).unwrap_or_default().to_string();
        let Some((songs, start)) = queue_of(&record, &self.config.servers) else {
            let title = record.pointer("/song/song/title").and_then(Value::as_str).unwrap_or("?");
            self.toast_error(crate::i18n::trf("“{}” from {} can't play here.", &[&title, &name]));
            return fallback(self);
        };
        let duration = songs[start].duration.as_secs_f64();
        let mut at = position_of(&record);
        if duration > 0.0 {
            at = at.min(duration - 2.0).max(0.0);
        }
        tracing::info!("handoff ({trigger:?}): continuing “{}” from {name} at {at:.1} s", songs[start].title);
        self.toast_info(crate::i18n::trf("Continuing from {}.", &[&name]));
        // The queue comes as it played there: Album Play's albums already expanded, a shuffle already
        // done. It is never expanded or shuffled again here, and an expansion of a list started here
        // before (still on its way) is dropped.
        self.queue_replaced();
        let modes = Modes::of_record(&record);
        // Shuffle comes as a flag on the queue (the order is the other device's shuffled one already).
        let shuffle = match modes.as_ref().and_then(|m| m.play_mode) {
            Some(PlayMode::AiDj) if !self.ai_dj_available() => self.queue.shuffle(),
            Some(mode) => mode == PlayMode::Shuffle,
            None => self.queue.shuffle(),
        };
        self.queue.set_in_order(songs, start, shuffle);
        // A record from an older app has no modes: the ones here stay.
        let modes_task = modes.map_or_else(Task::none, |m| self.handoff_apply_modes(&m));
        let task = self.start_current();
        if at > 1.0
            && let Ok(at) = Duration::try_from_secs_f64(at)
        {
            self.resume_from(at);
        }
        if !device.is_empty() {
            self.handoff.took_from = Some(device);
        }
        // Playing from here on; the state goes out with the takeover mark.
        self.playback.playing = true;
        self.handoff.sent = None;
        Task::batch([modes_task, task, self.handoff_publish(true)])
    }

    /// The other devices playing now (for the strip over the player bar).
    pub fn handoff_elsewhere(&self) -> Vec<&Remote> {
        if !self.handoff_on() {
            return Vec::new();
        }
        let Some((listing, got)) = &self.handoff.listing else { return Vec::new() };
        if got.elapsed() > Duration::from_secs(WAIT_S + 35) {
            return Vec::new();
        }
        playing_elsewhere(listing, server_now(listing, *got), &listen_analysis::store::machine_id())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use listen_core::model::{ServerId, SourceKind};

    fn remote(device: &str, playing: bool, at_ms: u64, played_ms: u64) -> Remote {
        Remote {
            device: device.into(),
            playing,
            at_ms,
            played_ms,
            song: Some(json!({"server_key": "youtubemusic", "song": {"title": "T"}})),
            ..Default::default()
        }
    }

    fn listing(devices: Vec<Remote>) -> Listing {
        Listing { seq: 1, now_ms: 0, devices }
    }

    #[test]
    fn the_queue_index_points_at_the_song_after_a_bridge() {
        // Positions 3 and 4 are a bridge stretch, which is not sent; position 4 plays.
        assert_eq!(sent_index(&[0, 1, 2, 5, 6], 4), 3, "the song after the bridge");
        assert_eq!(sent_index(&[0, 1, 2, 5, 6], 2), 2, "a normal song is itself");
        assert_eq!(sent_index(&[0, 1, 2], 4), 2, "a bridge at the end: the last song sent");
        assert_eq!(sent_index(&[], 0), 0);
    }

    #[test]
    fn a_playing_device_is_taken_over_by_any_trigger() {
        let now = 1_000_000;
        let l = listing(vec![
            remote("me", false, now - 5000, now - 5000),
            remote("phone", true, now - 10_000, now - 10_000),
        ]);
        for t in [Trigger::Play, Trigger::Output] {
            assert_eq!(candidate(&l, now, "me", t).unwrap().device, "phone");
        }
    }

    #[test]
    fn a_silent_playing_device_counts_as_gone() {
        let now = 10_000_000;
        let l = listing(vec![remote("phone", true, now - LIVE_MS - 1, now - LIVE_MS - 1)]);
        // It still played recently enough for Play, not for a new output.
        assert!(candidate(&l, now, "me", Trigger::Play).is_some());
        let old = listing(vec![remote("phone", true, now - PLAY_WINDOW_MS - 1, now - PLAY_WINDOW_MS - 1)]);
        assert!(candidate(&old, now, "me", Trigger::Play).is_none());
        assert!(playing_elsewhere(&l, now, "me").is_empty());
    }

    #[test]
    fn a_stopped_device_counts_only_when_newer_than_this_one_and_within_the_window() {
        let now = 10_000_000;
        let paused = remote("phone", false, now - 60_000, now - 120_000);
        let l = listing(vec![paused.clone(), remote("me", false, now - 300_000, now - 300_000)]);
        assert_eq!(candidate(&l, now, "me", Trigger::Play).unwrap().device, "phone");
        assert_eq!(candidate(&l, now, "me", Trigger::Output).unwrap().device, "phone");
        // This device played after the phone stopped: Play continues here instead.
        let l = listing(vec![paused.clone(), remote("me", false, now - 30_000, now - 30_000)]);
        assert!(candidate(&l, now, "me", Trigger::Play).is_none());
        // Stopped five minutes ago: Play still continues it, a new output no longer does.
        let five = remote("phone", false, now - 300_000, now - 300_000);
        let l = listing(vec![five]);
        assert!(candidate(&l, now, "me", Trigger::Play).is_some());
        assert!(candidate(&l, now, "me", Trigger::Output).is_none());
    }

    #[test]
    fn this_device_and_songless_devices_never_count() {
        let now = 1_000_000;
        let mut radio = remote("radio", true, now, now);
        radio.song = None;
        let l = listing(vec![remote("me", true, now, now), radio]);
        assert!(candidate(&l, now, "me", Trigger::Play).is_none());
    }

    fn server(id: &str, kind: SourceKind, url: &str) -> ServerConfig {
        ServerConfig { id: ServerId(id.into()), name: id.into(), kind, url: url.into(), username: "u".into() }
    }

    fn song(id: &str, server: &str, source: SourceKind) -> Value {
        let mut s = crate::demo::album_songs(0)[0].clone();
        s.id = id.into();
        s.server_id = ServerId(server.into());
        s.source = source;
        s.title = id.into();
        serde_json::to_value(s).unwrap()
    }

    #[test]
    fn a_queue_comes_over_with_this_computers_servers() {
        let here = [
            server("nav-here", SourceKind::Subsonic, "https://music.example.org"),
            server("yt-here", SourceKind::YouTubeMusic, ""),
        ];
        let record = json!({
            "queue": {"index": 2, "items": [
                {"server_key": "local:phone-folder", "song": song("a", "phone-folder", SourceKind::Local)},
                {"server_key": "subsonic:music.example.org", "song": song("b", "nav-phone", SourceKind::Subsonic)},
                {"server_key": "youtubemusic", "song": song("c", "yt-phone", SourceKind::YouTubeMusic)},
                {"server_key": "subsonic:music.example.org", "song": song("d", "nav-phone", SourceKind::Subsonic)},
            ]},
            "song": {"server_key": "youtubemusic", "song": song("c", "yt-phone", SourceKind::YouTubeMusic)},
        });
        let (songs, start) = queue_of(&record, &here).unwrap();
        assert_eq!(songs.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["b", "c", "d"]);
        assert_eq!(start, 1);
        assert_eq!(songs[0].server_id.0, "nav-here");
        assert_eq!(songs[1].server_id.0, "yt-here");
        // Sent back out, the same key arrives.
        assert_eq!(wire_song(&songs[0], &here)["server_key"], "subsonic:music.example.org");
    }

    #[test]
    fn a_current_song_that_cannot_play_here_gives_nothing() {
        let here = [server("nav-here", SourceKind::Subsonic, "https://music.example.org")];
        let record = json!({
            "queue": {"index": 0, "items": [{"server_key": "local:x", "song": song("a", "x", SourceKind::Local)}]},
            "song": {"server_key": "local:x", "song": song("a", "x", SourceKind::Local)},
        });
        assert!(queue_of(&record, &here).is_none());
    }

    #[test]
    fn modes_round_trip_through_the_record() {
        let all = Modes {
            play_mode: Some(PlayMode::AutoDj),
            repeat: Some(Repeat::One),
            album_play: Some(true),
            skip_singles: Some(false),
            focus: Some(true),
            heart_rate: Some(false),
        };
        let json = all.to_json();
        assert_eq!(
            json,
            json!({"play_mode": "auto_dj", "repeat": "one", "album_play": true, "skip_singles": false,
                   "focus": true, "heart_rate": false})
        );
        assert_eq!(Modes::of_record(&json!({ "modes": json })), Some(all));
        for m in PlayMode::ALL {
            assert_eq!(PlayMode::from_wire(m.wire()), Some(m));
        }
        // An older app sends none; a newer one may send what this one does not know.
        assert_eq!(Modes::of_record(&json!({"playing": true})), None);
        let newer = json!({"modes": {"play_mode": "party", "repeat": "all", "crossfade": 3}});
        assert_eq!(
            Modes::of_record(&newer),
            Some(Modes { repeat: Some(Repeat::All), ..Modes::default() }),
            "unknown values and fields are left out"
        );
    }

    /// The demo app (no listen-server: nothing is sent) with one server the demo songs map to, in Off.
    fn app() -> Listen {
        let mut s = Listen::boot(&crate::Args { demo: true, ..crate::Args::default() }).0;
        s.config.servers = vec![server("demo", SourceKind::Subsonic, "https://music.example.org")];
        s.config.settings.auto_dj.enabled = false;
        s.config.settings.ai_dj.enabled = false;
        s.config.settings.queue.confirm_queue_changes = false;
        s
    }

    /// A record of a device that plays `songs` from `index`, with `modes` when given.
    fn record_of(songs: &[Song], index: usize, modes: Option<Value>) -> Value {
        let servers = [server("nav-phone", SourceKind::Subsonic, "https://music.example.org")];
        let wire: Vec<Value> = songs.iter().map(|s| wire_song(s, &servers)).collect();
        let mut r = json!({
            "device": "phone", "name": "Phone", "playing": true, "position_s": 0.0,
            "song": wire[index].clone(),
            "queue": {"index": index, "items": wire},
        });
        if let Some(m) = modes {
            r["modes"] = m;
        }
        r
    }

    fn take(s: &mut Listen, record: Value) {
        let _ = s.update(Message::Handoff(HandoffMsg::Fetched(Trigger::Button, Ok(record))));
    }

    fn queue_ids(s: &Listen) -> Vec<String> {
        s.queue.iter().map(|i| i.song.id.clone()).collect()
    }

    /// Songs from three demo albums, interleaved the way a shuffled, expanded queue arrives.
    fn mixed() -> Vec<Song> {
        let (a, b, c) =
            (crate::demo::album_songs(1), crate::demo::album_songs(2), crate::demo::album_songs(3));
        vec![b[0].clone(), a[2].clone(), c[1].clone(), a[0].clone(), b[2].clone(), c[0].clone()]
    }

    #[test]
    fn the_published_modes_follow_every_switch() {
        let mut s = app();
        let before = s.handoff_modes();
        assert_eq!(before.play_mode, Some(PlayMode::Off));
        assert_eq!(before.album_play, Some(false));
        let _ = s.update(Message::ToggleAlbumPlay);
        let _ = s.update(Message::CycleRepeat);
        let _ = s.update(Message::SetPlayMode(PlayMode::Shuffle));
        let after = s.handoff_modes();
        assert_ne!(before, after, "a mode change is a change of what was sent");
        assert_eq!(after.album_play, Some(true));
        assert_eq!(after.repeat, Some(Repeat::One));
        assert_eq!(after.play_mode, Some(PlayMode::Shuffle));
    }

    #[test]
    fn the_queue_and_the_takeover_count_as_sent_once_they_arrived() {
        let mut s = app();
        s.queue.set(mixed(), 0);
        s.handoff.took_from = Some("phone".into());
        let answer = |s: &mut Listen, r: Result<(), String>| {
            let _ = s.update(Message::Handoff(HandoffMsg::Published(r)));
        };
        let has = |b: &Value| (b.get("queue").is_some(), b.get("took_from").is_some());
        let first = s.handoff_state(false).expect("the first state");
        assert_eq!(has(&first), (true, true));
        answer(&mut s, Err("no connection".into()));
        let again = s.handoff_state(false).expect("sent again");
        assert_eq!(has(&again), (true, true), "nothing of it arrived");
        answer(&mut s, Ok(()));
        assert_eq!(s.handoff_state(false), None);
        let beat = s.handoff_state(true).expect("forced");
        assert_eq!(has(&beat), (false, false), "listen-server has both");
        answer(&mut s, Ok(()));

        // A queue changed while a station plays goes out after the station.
        s.radio.active = Some(crate::app::radio::ActiveStation {
            station: listen_source::InternetRadio {
                id: "r".into(),
                name: "Radio".into(),
                stream_url: "http://radio.example/live".into(),
                home_page_url: None,
                image_id: None,
            },
            title: None,
        });
        s.queue.set(mixed(), 3);
        assert_eq!(has(&s.handoff_state(false).unwrap()), (false, false));
        answer(&mut s, Ok(()));
        s.radio.active = None;
        assert_eq!(has(&s.handoff_state(false).unwrap()), (true, false));
        answer(&mut s, Ok(()));

        // listen-server knows the queue; then it was started again and does not.
        let mut own = remote(&listen_analysis::store::machine_id(), false, 0, 0);
        own.queue_len = 6;
        let _ = s.handoff_polled(Ok(listing(vec![own.clone()])));
        assert_eq!(s.handoff_state(false), None);
        own.queue_len = 0;
        for devices in [vec![own], vec![]] {
            let _ = s.handoff_polled(Ok(listing(devices)));
            assert_eq!(has(&s.handoff_state(false).expect("sent again")), (true, false));
            answer(&mut s, Ok(()));
        }
    }

    #[test]
    fn a_takeover_applies_the_other_devices_modes() {
        let mut s = app();
        s.queue.set(crate::demo::album_songs(0), 0);
        let songs = mixed();
        let modes = json!({"play_mode": "shuffle", "repeat": "all", "album_play": true,
                           "skip_singles": true, "focus": false});
        take(&mut s, record_of(&songs, 2, Some(modes)));
        assert_eq!(s.play_mode(), PlayMode::Shuffle);
        assert_eq!(s.queue.repeat, Repeat::All);
        assert!(s.album_play_on() && s.config.settings.playback.album_play);
        assert!(s.config.settings.playback.skip_singles);
        assert!(!s.focus_on());
        // The shuffled queue plays in the order it came in, from the song that played there.
        assert_eq!(queue_ids(&s), songs.iter().map(|x| x.id.clone()).collect::<Vec<_>>());
        assert_eq!(s.queue.current().unwrap().song.id, songs[2].id);
        // Then Auto-DJ with Focus, from another device.
        take(&mut s, record_of(&songs, 0, Some(json!({"play_mode": "auto_dj", "focus": true}))));
        assert_eq!(s.play_mode(), PlayMode::AutoDj);
        assert!(s.config.settings.auto_dj.enabled && !s.queue.shuffle());
        assert!(s.focus_on());
        assert!(s.album_play_on(), "a field left out stays as it is");
    }

    #[test]
    fn shuffle_taken_over_switches_the_auto_dj_off_here() {
        let mut s = app();
        let _ = s.update(Message::SetPlayMode(PlayMode::AutoDj));
        let songs = mixed();
        take(&mut s, record_of(&songs, 0, Some(json!({"play_mode": "shuffle"}))));
        assert_eq!(s.play_mode(), PlayMode::Shuffle);
        assert!(!s.config.settings.auto_dj.enabled, "Shuffle is Shuffle alone, as from the button");
        assert_eq!(queue_ids(&s), songs.iter().map(|x| x.id.clone()).collect::<Vec<_>>());
        // And back: Off from another device un-shuffles without reordering.
        take(&mut s, record_of(&songs, 0, Some(json!({"play_mode": "off"}))));
        assert_eq!(s.play_mode(), PlayMode::Off);
        assert_eq!(queue_ids(&s), songs.iter().map(|x| x.id.clone()).collect::<Vec<_>>());
    }

    #[test]
    fn stop_or_another_song_calls_a_takeover_on_its_way_off() {
        let mut s = app();
        let songs = mixed();
        s.queue.set(songs[..1].to_vec(), 0);
        s.handoff.fetching = true;
        let _ = s.handoff_fetch(Trigger::Play, "phone".into());
        let _ = s.update(Message::Stop);
        take(&mut s, record_of(&songs, 2, None));
        assert_eq!((s.queue.len(), s.playback.playing), (1, false));
        // Play pressed again while the first request still runs: its answer counts after all.
        let _ = s.handoff_fetch(Trigger::Play, "phone".into());
        let _ = s.update(Message::Stop);
        let _ = s.handoff_fetch(Trigger::Play, "phone".into());
        take(&mut s, record_of(&songs, 2, None));
        assert_eq!(queue_ids(&s), songs.iter().map(|x| x.id.clone()).collect::<Vec<_>>());
    }

    #[test]
    fn a_record_without_modes_keeps_the_ones_here() {
        let mut s = app();
        let _ = s.update(Message::SetPlayMode(PlayMode::AutoDj));
        let _ = s.update(Message::ToggleAlbumPlay);
        s.queue.repeat = Repeat::One;
        let before = s.handoff_modes();
        let songs = mixed();
        take(&mut s, record_of(&songs, 1, None));
        assert_eq!(s.handoff_modes(), before);
        assert_eq!(queue_ids(&s), songs.iter().map(|x| x.id.clone()).collect::<Vec<_>>());
    }

    #[test]
    fn the_ai_dj_without_a_key_here_leaves_the_mode_as_it_is() {
        let mut s = app();
        let _ = s.update(Message::SetPlayMode(PlayMode::Shuffle));
        let songs = mixed();
        take(&mut s, record_of(&songs, 0, Some(json!({"play_mode": "ai_dj", "repeat": "all"}))));
        assert_eq!(s.play_mode(), PlayMode::Shuffle, "like the play-mode button without a key");
        assert!(!s.config.settings.ai_dj.enabled);
        assert_eq!(s.queue.repeat, Repeat::All, "the other modes still come");
        assert_eq!(queue_ids(&s), songs.iter().map(|x| x.id.clone()).collect::<Vec<_>>());
        // With a key the AI DJ takes over from the song taken over.
        s.dj.key = Some("k".into());
        take(&mut s, record_of(&songs, 3, Some(json!({"play_mode": "ai_dj"}))));
        assert_eq!(s.play_mode(), PlayMode::AiDj);
        assert_eq!(s.dj.seed.as_ref().map(|x| x.id.clone()), Some(songs[3].id.clone()));
    }

    #[test]
    fn a_queue_taken_over_with_album_play_on_is_not_expanded_again() {
        let mut s = app();
        let _ = s.update(Message::ToggleAlbumPlay);
        // A playlist started with Play here: its album expansion is still on its way.
        let list = vec![crate::demo::album_songs(4)[1].clone(), crate::demo::album_songs(5)[0].clone()];
        let _ = s.play_songs(list.clone(), 0);
        let pending = s.album_list_gen;
        let songs = mixed();
        take(&mut s, record_of(&songs, 4, Some(json!({"play_mode": "off", "album_play": true}))));
        let want: Vec<String> = songs.iter().map(|x| x.id.clone()).collect();
        assert_eq!(queue_ids(&s), want, "songs from different albums stay as they came, nothing added");
        assert!(s.album_play_pending.is_none());
        // The earlier expansion arrives now and is dropped.
        let album: Vec<(Song, listen_core::queue::Why)> = crate::demo::album_songs(4)
            .into_iter()
            .map(|x| {
                (
                    x,
                    listen_core::queue::Why::new(
                        listen_core::history::Picker::Album,
                        listen_core::queue::WhyCode::NewToYou,
                    ),
                )
            })
            .collect();
        let _ = s.update(Message::AlbumPlayExpanded(
            super::super::album_play::AlbumPlayFor::ListFirst {
                generation: pending,
                list,
                reseed: false,
                source: None,
            },
            album,
        ));
        assert_eq!(queue_ids(&s), want);
        // And Album Play turned on by a takeover adds nothing either.
        let _ = s.update(Message::ToggleAlbumPlay);
        assert!(!s.album_play_on());
        take(&mut s, record_of(&songs, 0, Some(json!({"album_play": true}))));
        assert!(s.album_play_on());
        assert_eq!(queue_ids(&s), want);
    }

    #[test]
    fn the_position_runs_on_while_the_other_device_plays() {
        let r = json!({"position_s": 30.0, "playing": true, "at_ms": 1000, "now_ms": 6000});
        assert!((position_of(&r) - 35.0).abs() < 1e-9);
        let paused = json!({"position_s": 30.0, "playing": false, "at_ms": 1000, "now_ms": 6000});
        assert!((position_of(&paused) - 30.0).abs() < 1e-9);
    }
}
