//! The app side of the MCP server (`crate::mcp`): starts/stops it with the settings and
//! carries out tool calls. Tools that ask a server run as tasks and come back as
//! [`McpMsg::Answer`], so their items are remembered before the client sees the refs.

use super::menu::{MenuAction, MenuTarget};
use super::play_mode::PlayMode;
use super::{Listen, Message};
use crate::mcp::{self, Call, Reply};
use iced::{Subscription, Task};
use listen_core::model::{Album, Artist, Playlist, ServerId, Song, SourceKind};
use listen_core::queue::Repeat;
use listen_source::{Capabilities, ItemKind, MusicSource};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

/// The keyring entry of the access token.
const TOKEN_SECRET: &str = "mcp-token";

/// Something a tool returned, kept so later calls can use its ref. A snapshot: state that changes
/// later (likes, ratings, names) may be stale, so tools must not decide from it.
#[derive(Debug, Clone)]
pub enum Item {
    Song(Song),
    Album(Album),
    Artist(Artist),
    Playlist(Playlist),
}

impl Item {
    pub fn reference(&self) -> String {
        match self {
            Item::Song(s) => song_ref(s),
            Item::Album(a) => format!("album:{}|{}", a.server_id.0, a.id),
            Item::Artist(a) => format!("artist:{}|{}", a.server_id.0, a.id),
            Item::Playlist(p) => format!("playlist:{}|{}", p.server_id.0, p.id),
        }
    }
}

fn song_ref(s: &Song) -> String {
    format!("song:{}|{}", s.server_id.0, s.id)
}

/// What a song tells of its album, enough to play it, like it or add it.
fn song_album(s: &Song) -> Option<Item> {
    Some(Item::Album(Album {
        id: s.album_id.clone()?,
        server_id: s.server_id.clone(),
        source: s.source,
        name: s.album.clone().unwrap_or_default(),
        album_artists: s.album_artists.clone(),
        image: s.image.clone(),
        year: s.year,
        release_type: None,
        release_types: vec![],
        genres: s.genres.clone(),
        song_count: None,
        duration: Duration::ZERO,
        favorite: false,
        rating: None,
        play_count: None,
        songs: vec![],
        info: Default::default(),
    }))
}

fn song_artists(s: &Song) -> impl Iterator<Item = Item> {
    s.artists.iter().filter_map(|a| {
        Some(Item::Artist(Artist {
            id: a.id.clone()?,
            server_id: s.server_id.clone(),
            source: s.source,
            name: a.name.clone(),
            image: None,
            album_count: None,
            song_count: None,
            favorite: false,
            rating: None,
            biography: None,
            similar: vec![],
        }))
    })
}

fn secs(d: Duration) -> f64 {
    (d.as_secs_f64() * 10.0).round() / 10.0
}

pub fn song_json(s: &Song) -> Value {
    json!({
        "ref": song_ref(s),
        "title": s.title,
        "artist": s.artist_line(),
        "album": s.album,
        "album_ref": s.album_id.as_ref().map(|id| format!("album:{}|{id}", s.server_id.0)),
        "artist_refs": s.artists.iter().filter_map(|a| a.id.as_ref().map(|id| format!("artist:{}|{id}", s.server_id.0))).collect::<Vec<_>>(),
        "duration": secs(s.duration),
        "year": s.year,
        "favorite": s.favorite,
        "rating": s.rating,
    })
}

fn album_json(a: &Album) -> Value {
    json!({
        "ref": Item::Album(a.clone()).reference(),
        "name": a.name,
        "artist": a.artist_line(),
        "year": a.year,
        "songs": a.song_count,
        "favorite": a.favorite,
    })
}

fn artist_json(a: &Artist) -> Value {
    json!({
        "ref": Item::Artist(a.clone()).reference(),
        "name": a.name,
        "albums": a.album_count,
        "favorite": a.favorite,
    })
}

fn playlist_json(p: &Playlist) -> Value {
    json!({
        "ref": Item::Playlist(p.clone()).reference(),
        "name": p.name,
        "songs": p.song_count,
        "owner": p.owner,
        "editable": p.editable,
    })
}

#[derive(Debug, Clone)]
pub enum McpMsg {
    Call(Call),
    Started(u64, Result<Arc<mcp::Running>, String>),
    /// A task's result: remember `items`, then answer.
    Answer {
        reply: Reply,
        items: Vec<Item>,
        result: Result<Value, String>,
        playlists_changed: bool,
    },
    Enabled(bool),
    AllowLan(bool),
    PortInput(String),
    PortSave,
    CopyToken,
    CopySetup,
    Regenerate,
}

struct Runtime {
    calls_tx: tokio::sync::mpsc::UnboundedSender<Call>,
    calls_rx: Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Call>>>,
    running: Option<(mcp::Config, Arc<mcp::Running>)>,
    starting: Option<(u64, mcp::Config)>,
    generation: u64,
}

pub struct McpState {
    runtime: Runtime,
    /// Why the server is not running (shown in the settings).
    pub error: Option<String>,
    token: String,
    /// The port being typed.
    pub port_input: Option<String>,
    /// Items returned by tools, by ref.
    items: HashMap<String, Item>,
}

#[cfg(test)]
impl McpState {
    /// The server runs or starts.
    pub(super) fn on(&self) -> bool {
        self.runtime.running.is_some() || self.runtime.starting.is_some()
    }
}

impl std::fmt::Debug for McpState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("mcp::State")
    }
}

impl Default for McpState {
    fn default() -> Self {
        let (calls_tx, calls_rx) = tokio::sync::mpsc::unbounded_channel();
        Self {
            runtime: Runtime {
                calls_tx,
                calls_rx: Arc::new(tokio::sync::Mutex::new(calls_rx)),
                running: None,
                starting: None,
                generation: 0,
            },
            error: None,
            token: String::new(),
            port_input: None,
            items: HashMap::new(),
        }
    }
}

impl McpState {
    /// Where the server listens, when it runs.
    pub fn addr(&self) -> Option<std::net::SocketAddr> {
        self.runtime.running.as_ref().map(|(_, r)| r.addr)
    }

    pub fn has_token(&self) -> bool {
        !self.token.is_empty()
    }

    /// A sender for calls, as the server uses (tests drive the app with it).
    pub fn sender(&self) -> tokio::sync::mpsc::UnboundedSender<Call> {
        self.runtime.calls_tx.clone()
    }

    /// The next call the app has not handled yet (tests; the running app gets
    /// them through the subscription).
    pub fn poll_call(&self) -> Option<Call> {
        self.runtime.calls_rx.try_lock().ok()?.try_recv().ok()
    }
}

#[derive(Clone)]
struct CallSource(Arc<tokio::sync::Mutex<tokio::sync::mpsc::UnboundedReceiver<Call>>>);

impl Hash for CallSource {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Arc::as_ptr(&self.0) as usize).hash(state);
    }
}

/// A random token of 32 hex digits.
fn new_token() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    (0..16).map(|_| format!("{:02x}", rng.random::<u8>())).collect()
}

fn answer(reply: Reply, items: Vec<Item>, result: Result<Value, String>, playlists_changed: bool) -> Message {
    Message::Mcp(McpMsg::Answer { reply, items, result, playlists_changed })
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn arg_refs(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|v| v.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

fn arg_u64s(args: &Value, key: &str) -> Vec<u64> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|v| v.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default()
}

/// `kind:server|id` → (kind, server, id).
fn split_ref(r: &str) -> Option<(&str, ServerId, &str)> {
    let (kind, rest) = r.split_once(':')?;
    let (server, id) = rest.split_once('|')?;
    Some((kind, ServerId(server.to_string()), id))
}

impl Listen {
    // ---- the server ------------------------------------------------------------

    pub(super) fn mcp_boot(&mut self) -> Task<Message> {
        if self.demo {
            return Task::none();
        }
        self.mcp.token =
            self.secrets.as_ref().and_then(|s| s.get(&ServerId(TOKEN_SECRET.into()))).unwrap_or_default();
        self.mcp_apply()
    }

    /// The token, made and stored on first use.
    fn mcp_token(&mut self) -> String {
        if self.mcp.token.is_empty() {
            self.mcp.token = new_token();
            if let Some(s) = self.secrets.as_ref().filter(|_| !self.ephemeral) {
                s.set(&ServerId(TOKEN_SECRET.into()), &self.mcp.token);
            }
        }
        self.mcp.token.clone()
    }

    fn mcp_config(&mut self) -> Option<mcp::Config> {
        let m = self.config.settings.integrations.mcp.clone();
        if !m.enabled || self.demo {
            return None;
        }
        let token = self.mcp_token();
        Some(mcp::Config {
            bind: if m.allow_lan { "0.0.0.0" } else { "127.0.0.1" }.into(),
            port: m.port,
            token,
        })
    }

    /// Starts, restarts or stops the server to match the settings.
    pub(super) fn mcp_apply(&mut self) -> Task<Message> {
        let want = self.mcp_config();
        let r = &mut self.mcp.runtime;
        let have = r.starting.as_ref().map(|(_, c)| c).or(r.running.as_ref().map(|(c, _)| c));
        if have == want.as_ref() {
            return Task::none();
        }
        let restarting = r.running.take().is_some();
        r.starting = None;
        self.mcp.error = None;
        let Some(cfg) = want else { return Task::none() };
        r.generation += 1;
        let generation = r.generation;
        r.starting = Some((generation, cfg.clone()));
        let calls = r.calls_tx.clone();
        Task::perform(
            async move {
                if restarting {
                    tokio::time::sleep(Duration::from_millis(150)).await; // the old listener lets go of the port
                }
                mcp::start(cfg, calls).await.map(Arc::new)
            },
            move |result| Message::Mcp(McpMsg::Started(generation, result)),
        )
    }

    pub(super) fn mcp_subscription(&self) -> Subscription<Message> {
        if self.mcp.runtime.running.is_none() {
            return Subscription::none();
        }
        Subscription::run_with(CallSource(self.mcp.runtime.calls_rx.clone()), |source| {
            let rx = source.0.clone();
            iced::stream::channel(32, async move |mut out: iced::futures::channel::mpsc::Sender<Message>| {
                use iced::futures::SinkExt;
                while let Some(call) = rx.lock().await.recv().await {
                    if out.send(Message::Mcp(McpMsg::Call(call))).await.is_err() {
                        break;
                    }
                }
                std::future::pending::<()>().await;
            })
        })
    }

    /// The command a client runs to add Listen (Claude Code's syntax; other
    /// clients take the same URL and header).
    pub fn mcp_setup_command(&self) -> String {
        let port = self.config.settings.integrations.mcp.port;
        let token = if self.mcp.token.is_empty() { "<token>" } else { self.mcp.token.as_str() };
        format!(
            "claude mcp add --transport http listen http://127.0.0.1:{port}/mcp --header \"Authorization: Bearer {token}\""
        )
    }

    pub(super) fn on_mcp(&mut self, msg: McpMsg) -> Task<Message> {
        match msg {
            McpMsg::Call(call) => return self.mcp_call(call),
            McpMsg::Started(generation, result) => {
                let r = &mut self.mcp.runtime;
                if r.starting.as_ref().map(|(g, _)| *g) != Some(generation) {
                    return Task::none();
                }
                let (_, cfg) = r.starting.take().expect("checked above");
                match result {
                    Ok(running) => r.running = Some((cfg, running)),
                    Err(e) => {
                        let port = cfg.port;
                        self.mcp.error = Some(format!("The MCP server could not start on port {port}: {e}"));
                    }
                }
            }
            McpMsg::Answer { reply, items, result, playlists_changed } => {
                for item in items {
                    self.mcp.items.insert(item.reference(), item);
                }
                reply.send(result);
                if playlists_changed {
                    return self.load_playlists();
                }
            }
            McpMsg::Enabled(on) => {
                self.config.settings.integrations.mcp.enabled = on;
                self.save_config();
                return self.mcp_apply();
            }
            McpMsg::AllowLan(on) => {
                self.config.settings.integrations.mcp.allow_lan = on;
                self.save_config();
                return self.mcp_apply();
            }
            McpMsg::PortInput(text) => self.mcp.port_input = Some(text),
            McpMsg::PortSave => {
                let Some(text) = self.mcp.port_input.take() else { return Task::none() };
                match text.trim().parse::<u16>() {
                    Ok(port) if port >= 1024 => {
                        self.config.settings.integrations.mcp.port = port;
                        self.save_config();
                        return self.mcp_apply();
                    }
                    _ => self.toast_error("Choose a port from 1024 to 65535.".into()),
                }
            }
            McpMsg::CopyToken => {
                let token = self.mcp_token();
                self.toast_success("Token copied.".into());
                return iced::clipboard::write(token);
            }
            McpMsg::CopySetup => {
                self.mcp_token();
                self.toast_success("Command copied.".into());
                return iced::clipboard::write(self.mcp_setup_command());
            }
            McpMsg::Regenerate => {
                self.mcp.token.clear();
                self.mcp_token();
                self.toast_info("New token made. Update it in your MCP client.".into());
                return self.mcp_apply();
            }
        }
        Task::none()
    }

    // ---- tools ----------------------------------------------------------------------

    fn remember(&mut self, items: impl IntoIterator<Item = Item>) {
        for item in items {
            // A song comes with the refs of its album and artists: those work, too.
            if let Item::Song(s) = &item {
                for of in [song_album(s)].into_iter().flatten().chain(song_artists(s)) {
                    self.mcp.items.entry(of.reference()).or_insert(of);
                }
            }
            self.mcp.items.insert(item.reference(), item);
        }
    }

    fn source_for(&self, server: Option<&str>) -> Result<(ServerId, Arc<dyn MusicSource>), String> {
        let id = match server {
            Some(s) if !s.is_empty() => ServerId(s.to_string()),
            _ => self.config.active_server.clone().ok_or("No server is active.")?,
        };
        let source =
            self.sources.get(&id).cloned().ok_or_else(|| format!("Server {} is not connected.", id.0))?;
        Ok((id, source))
    }

    fn item(&self, r: &str) -> Result<Item, String> {
        self.mcp.items.get(r).cloned().ok_or_else(|| {
            format!("Unknown ref “{r}”. Use a ref a tool returned (search, get_album, get_artist, get_playlist, list_playlists, get_queue, get_now_playing).")
        })
    }

    /// One ref as a menu target.
    fn target(&self, r: &str) -> Result<MenuTarget, String> {
        Ok(self.targets(&[r.to_string()])?.remove(0))
    }

    /// The refs as menu targets, one per kind, in the order the kinds first appear (the order
    /// of the refs themselves is lost; use [`Self::target`] per ref where it matters).
    fn targets(&self, refs: &[String]) -> Result<Vec<MenuTarget>, String> {
        let mut songs = Vec::new();
        let (mut albums, mut artists, mut playlists) = (Vec::new(), Vec::new(), Vec::new());
        let mut order: Vec<u8> = Vec::new();
        for r in refs {
            let kind = match self.item(r)? {
                Item::Song(s) => {
                    songs.push(s);
                    0
                }
                Item::Album(a) => {
                    albums.push(a);
                    1
                }
                Item::Artist(a) => {
                    artists.push(a);
                    2
                }
                Item::Playlist(p) => {
                    playlists.push(p);
                    3
                }
            };
            if !order.contains(&kind) {
                order.push(kind);
            }
        }
        Ok(order
            .into_iter()
            .map(|k| match k {
                0 => MenuTarget::songs(&songs),
                1 => MenuTarget::Albums(albums.clone()),
                2 => MenuTarget::Artists(artists.clone()),
                _ => MenuTarget::Playlists(playlists.clone()),
            })
            .collect())
    }

    /// Why there is no song to skip or seek in, if there is none.
    fn mcp_has_songs(&self) -> Result<(), String> {
        if self.radio_active() {
            return Err("A radio station is playing.".into());
        }
        if self.queue.is_empty() {
            return Err("The queue is empty.".into());
        }
        Ok(())
    }

    fn now_playing_json(&self) -> Value {
        let station = self.radio.active.as_ref();
        // The song that waits while a station plays is not the playing one.
        let current = self.queue.current().filter(|_| station.is_none()).map(|i| i.song.clone());
        let server = current.as_ref().and_then(|s| self.config.servers.iter().find(|c| c.id == s.server_id));
        json!({
            "song": current.as_ref().map(song_json),
            "station": station.map(|r| json!({ "name": r.station.name, "title": r.title })),
            "playing": self.playback.playing,
            "position": station.is_none().then(|| secs(self.song_position())),
            "duration": current.as_ref().map(|s| secs(self.playback.duration.unwrap_or(s.duration))),
            "volume": self.playback.volume,
            "muted": self.playback.muted,
            "play_mode": match self.play_mode() {
                PlayMode::Off => "off",
                PlayMode::Shuffle => "shuffle",
                PlayMode::AutoDj => "auto_dj",
                PlayMode::AiDj => "ai_dj",
            },
            "focus": self.focus_on(),
            "heart_rate": self.hr_json(),
            "repeat": match self.queue.repeat {
                Repeat::Off => "off",
                Repeat::All => "all",
                Repeat::One => "one",
            },
            "speed": self.audio.speed,
            "server": server.map(|c| json!({ "id": c.id.0, "name": c.name, "kind": format!("{:?}", c.kind) })),
        })
    }

    fn ai_dj_json(&self) -> Value {
        let d = &self.config.settings.ai_dj;
        let persona = self.dj_persona();
        json!({
            "enabled": d.enabled,
            "key_stored": self.dj.has_key(),
            "persona": persona.id,
            "voice": persona.voice,
            "cohost_voice": persona.cohost.map(|c| c.voice),
            "tts_model": d.tts_model,
            "text_model": d.text_model,
            "language": d.language,
            "language_spoken": crate::i18n::english_name(crate::i18n::dj_language(&d.language)),
            "location": d.location,
            "pronunciation": d.location_pronunciation,
            "details": d.notes,
            "set_min": d.set_min,
            "set_max": d.set_max,
            "talk_every": d.talk_every,
            // Keyless check of the next plan: whether it would be a voiced break (never with Focus on).
            "voice_next": self.dj_voice_next(),
            "focus_quiet": self.focus_on(),
            "voice_gain_db": d.voice_gain_db,
            "requests": self.dj.requests.items.iter().map(|r| match r {
                listen_dj::Steer::Chip(c) => json!({ "chip": c.id(), "label": c.label() }),
                listen_dj::Steer::Text(t) => json!({ "text": t }),
            }).collect::<Vec<_>>(),
        })
    }

    /// Runs one tool call; the answer goes to `call.reply` now or from a task.
    fn mcp_call(&mut self, call: Call) -> Task<Message> {
        let Call { tool, args, reply } = call;
        match self.mcp_tool(&tool, &args, reply.clone()) {
            Ok(Some(task)) => task,
            Ok(None) => Task::none(),
            Err(e) => {
                reply.err(e);
                Task::none()
            }
        }
    }

    /// `Ok(None)`: answered already; `Ok(Some(task))`: the task answers.
    fn mcp_tool(&mut self, tool: &str, args: &Value, reply: Reply) -> Result<Option<Task<Message>>, String> {
        let done = |reply: &Reply, task: Task<Message>, value: Value| {
            reply.ok(value);
            Ok(Some(task))
        };
        let msg = |s: &mut Self, m: Message| s.update(m);
        match tool {
            // ---- playback
            "get_now_playing" => {
                let now = self.now_playing_json();
                if let Some(song) = self.queue.current().map(|i| i.song.clone()) {
                    self.remember([Item::Song(song)]);
                }
                reply.ok(now);
                Ok(None)
            }
            "play" | "pause" | "toggle_play" => {
                let want = match tool {
                    "play" => Some(true),
                    "pause" => Some(false),
                    _ => None,
                };
                if self.queue.is_empty() {
                    return Err("The queue is empty.".into());
                }
                // Read before the toggle: `TogglePlay` flips `playback.playing` at once.
                let was = self.playback.playing;
                if want == Some(false) {
                    self.stay_quiet();
                }
                let task =
                    if want.is_none_or(|w| w != was) { msg(self, Message::TogglePlay) } else { Task::none() };
                done(&reply, task, json!({ "playing": want.unwrap_or(!was) }))
            }
            "next" => {
                self.mcp_has_songs()?;
                let t = msg(self, Message::Next);
                done(&reply, t, json!({ "ok": true }))
            }
            "previous" => {
                self.mcp_has_songs()?;
                let t = msg(self, Message::Previous);
                done(&reply, t, json!({ "ok": true }))
            }
            "seek" => {
                let s = args
                    .get("seconds")
                    .and_then(Value::as_f64)
                    .filter(|s| s.is_finite())
                    .ok_or("seconds is missing or not a finite number")?
                    .max(0.0);
                self.mcp_has_songs()?;
                let t = msg(self, Message::Seek(s as f32));
                done(&reply, t, json!({ "position": s }))
            }
            "set_volume" => {
                let v =
                    args.get("volume").and_then(Value::as_f64).ok_or("volume is missing")?.clamp(0.0, 100.0);
                let t = msg(self, Message::Volume(v as f32));
                done(&reply, t, json!({ "volume": v.round() }))
            }
            "set_play_mode" => {
                let mode = match arg_str(args, "mode").unwrap_or("") {
                    "off" => PlayMode::Off,
                    "shuffle" => PlayMode::Shuffle,
                    "auto_dj" => PlayMode::AutoDj,
                    "ai_dj" if self.dj.has_key() => PlayMode::AiDj,
                    "ai_dj" => return Err("The AI DJ needs a Gemini key first (set_gemini_key).".into()),
                    other => return Err(format!("unknown mode “{other}”")),
                };
                let t = msg(self, Message::SetPlayMode(mode));
                done(&reply, t, json!({ "mode": arg_str(args, "mode") }))
            }
            "set_focus" => {
                let on = args.get("on").and_then(Value::as_bool).ok_or("on is missing")?;
                let t = msg(self, Message::Focus(crate::app::focus::FocusMsg::Set(on)));
                done(&reply, t, json!({ "focus": on }))
            }
            "set_heart_rate" => {
                use crate::app::heart_rate::HeartRateMsg;
                let mut tasks = Vec::new();
                if let Some(on) = args.get("on").and_then(Value::as_bool) {
                    tasks.push(msg(self, Message::HeartRate(HeartRateMsg::Set(on))));
                }
                if let Some(bpm) = args.get("sample_bpm").and_then(Value::as_f64) {
                    let bpm = bpm.round().clamp(0.0, 300.0) as u16;
                    let ev = crate::heart_rate::HrEvent::Sample(bpm);
                    tasks.push(msg(self, Message::HeartRate(HeartRateMsg::Source(ev))));
                }
                done(&reply, Task::batch(tasks), self.hr_json())
            }
            "find_instrumental" => {
                let uids: Vec<u64> = match args.get("uid").and_then(Value::as_u64) {
                    Some(uid) => vec![uid],
                    None => {
                        let current = self.queue.current_position().unwrap_or(0);
                        self.queue.iter().skip(current + 1).filter(|i| i.auto).map(|i| i.uid).collect()
                    }
                };
                let (searched, t) = self.instrumental_lookups(&uids, 10);
                let searched: Vec<Value> =
                    searched.into_iter().map(|(uid, q)| json!({ "uid": uid, "query": q })).collect();
                done(&reply, t, json!({ "focus": self.focus_on(), "searched": searched }))
            }
            "set_repeat" => {
                self.queue.repeat = match arg_str(args, "repeat").unwrap_or("") {
                    "off" => Repeat::Off,
                    "all" => Repeat::All,
                    "one" => Repeat::One,
                    other => return Err(format!("unknown repeat mode “{other}”")),
                };
                let t = self.refresh_next();
                done(&reply, t, json!({ "repeat": arg_str(args, "repeat") }))
            }
            "set_speed" => {
                let v = args.get("speed").and_then(Value::as_f64).ok_or("speed is missing")?;
                let t = msg(self, Message::Audio(super::audio::AudioMsg::SetSpeed(v as f32)));
                done(&reply, t, json!({ "speed": self.audio.speed }))
            }
            "sleep_timer" => {
                use super::sleep_timer::SleepMsg;
                let m = match (args.get("minutes").and_then(Value::as_u64), arg_str(args, "at")) {
                    (_, Some("cancel")) => SleepMsg::Cancel,
                    (_, Some("end_of_song")) => SleepMsg::EndOfSong,
                    (_, Some("end_of_album")) => SleepMsg::EndOfAlbum,
                    (Some(m), _) if m > 0 => SleepMsg::Minutes(m.min(24 * 60) as u32),
                    _ => return Err("give minutes, or at = end_of_song, end_of_album or cancel".into()),
                };
                let t = msg(self, Message::Fullscreen(super::fullscreen_state::FullscreenMsg::Sleep(m)));
                done(&reply, t, json!({ "ok": true }))
            }
            // ---- queue
            "get_queue" => {
                let current = self.queue.current().map(|i| i.uid);
                let items: Vec<Value> = self
                    .queue
                    .iter()
                    .map(|i| {
                        let mut v = song_json(&i.song);
                        v["uid"] = json!(i.uid);
                        v["current"] = json!(Some(i.uid) == current);
                        v["auto"] = json!(i.auto);
                        if let Some(why) = &i.why {
                            v["why"] = json!(why);
                            v["why_text"] = json!(crate::i18n::why(why));
                        }
                        v
                    })
                    .collect();
                let songs: Vec<Item> = self.queue.iter().map(|i| Item::Song(i.song.clone())).collect();
                self.remember(songs);
                let chip = json!({
                    "shown": self.focus_chip_shown(),
                    "on": self.focus_on(),
                    "label": crate::i18n::tr("Focus"),
                });
                reply.ok(json!({ "entries": items, "focus_chip": chip }));
                Ok(None)
            }
            "play_songs" | "add_to_queue" => {
                let refs = arg_refs(args, "refs");
                if refs.is_empty() {
                    return Err("refs is empty".into());
                }
                let targets = refs.iter().map(|r| self.target(r)).collect::<Result<Vec<_>, _>>()?;
                let shuffle = args.get("shuffle").and_then(Value::as_bool).unwrap_or(false);
                let how = if tool == "add_to_queue" {
                    if args.get("next").and_then(Value::as_bool).unwrap_or(false) { "next" } else { "last" }
                } else {
                    arg_str(args, "how").unwrap_or("now")
                };
                let action = match (how, shuffle) {
                    ("now", false) => MenuAction::Play,
                    ("now", true) => MenuAction::Shuffle,
                    ("next", false) => MenuAction::PlayNext,
                    ("next", true) => MenuAction::PlayNextShuffled,
                    (_, true) => MenuAction::AddToQueueShuffled,
                    _ => MenuAction::AddToQueue,
                };
                // Every ref's songs in ref order, applied as one batch: applying the refs one by one
                // let a fetched album replace the songs queued before it and reordered the rest.
                let parts = targets.into_iter().map(|t| self.target_songs(&action, t)).collect();
                let songs = super::menu::TargetSongs::concat(parts);
                let task = self.without_queue_confirm(|s| s.apply_to_target_songs(action, songs));
                done(&reply, task, json!({ "ok": true, "how": how, "items": refs.len() }))
            }
            "play_queue_entry" => {
                let uid = args.get("uid").and_then(Value::as_u64).ok_or("uid is missing")?;
                if !self.queue.iter().any(|i| i.uid == uid) {
                    return Err(format!("no queue entry {uid}"));
                }
                let t = msg(self, Message::PlayQueueItem(uid));
                done(&reply, t, json!({ "ok": true }))
            }
            "remove_from_queue" => {
                let playing = self.queue.current().map(|i| i.uid);
                let before = self.queue.len();
                for uid in arg_u64s(args, "uids").into_iter().filter(|u| Some(*u) != playing) {
                    self.queue.remove(uid);
                }
                let removed = before - self.queue.len();
                let t = self.refresh_next();
                done(&reply, t, json!({ "removed": removed }))
            }
            "move_in_queue" => {
                let uids = arg_u64s(args, "uids");
                let at = args.get("position").and_then(Value::as_u64).ok_or("position is missing")? as usize;
                if uids.is_empty() {
                    return Err("uids is empty".into());
                }
                if let Some(uid) = uids.iter().find(|u| !self.queue.iter().any(|i| i.uid == **u)) {
                    return Err(format!("no queue entry {uid}"));
                }
                // `move_uids` counts the rows with the moved ones still in place.
                let stay = |i: &usize| self.queue.item_at(*i).is_some_and(|it| !uids.contains(&it.uid));
                let gap = (0..self.queue.len()).filter(stay).nth(at).unwrap_or(self.queue.len());
                self.queue.move_uids(&uids, gap);
                let t = self.refresh_next();
                done(&reply, t, json!({ "ok": true }))
            }
            "shuffle_queue" => {
                if self.queue.is_empty() {
                    return Err("The queue is empty.".into());
                }
                self.queue.shuffle_all();
                let t = self.refresh_next();
                done(&reply, t, json!({ "ok": true }))
            }
            "clear_queue" => {
                let t = msg(self, Message::Queue(super::queue_ui::QueueMsg::ClearConfirmed));
                done(&reply, t, json!({ "ok": true }))
            }
            // ---- library
            "list_servers" => {
                let active = self.config.active_server.clone();
                let servers: Vec<Value> = self
                    .config
                    .servers
                    .iter()
                    .map(|c| {
                        json!({
                            "id": c.id.0, "name": c.name, "kind": format!("{:?}", c.kind),
                            "active": Some(&c.id) == active.as_ref(),
                            "connected": self.sources.contains_key(&c.id),
                        })
                    })
                    .collect();
                reply.ok(json!({ "servers": servers }));
                Ok(None)
            }
            "switch_server" => {
                let id = ServerId(arg_str(args, "server").ok_or("server is missing")?.to_string());
                if !self.config.servers.iter().any(|c| c.id == id) {
                    return Err(format!("no server {}", id.0));
                }
                let t = msg(self, Message::SwitchServer(id.clone()));
                let active = self.config.active_server.as_ref().filter(|_| self.source.is_some());
                let mut answer = json!({ "active": active.map(|a| &a.0) });
                if active != Some(&id) {
                    if !self.still_connecting(&id) {
                        // It needs a new sign-in: the app asks for it.
                        reply.err(format!("Server {} is not connected.", id.0));
                        return Ok(Some(t));
                    }
                    answer["connecting"] = json!(id.0);
                }
                done(&reply, t, answer)
            }
            "search" => {
                let query = arg_str(args, "query").ok_or("query is missing")?.to_string();
                let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20).clamp(1, 100) as usize;
                let (_, source) = self.source_for(arg_str(args, "server"))?;
                Ok(Some(Task::perform(
                    async move { source.search(&query, limit).await.map_err(|e| e.to_string()) },
                    move |r| {
                        let mut items = Vec::new();
                        let result = r.map(|res| {
                            let v = json!({
                                "songs": res.songs.iter().map(song_json).collect::<Vec<_>>(),
                                "albums": res.albums.iter().map(album_json).collect::<Vec<_>>(),
                                "artists": res.artists.iter().map(artist_json).collect::<Vec<_>>(),
                                "playlists": res.playlists.iter().map(playlist_json).collect::<Vec<_>>(),
                            });
                            items.extend(res.songs.into_iter().map(Item::Song));
                            items.extend(res.albums.into_iter().map(Item::Album));
                            items.extend(res.artists.into_iter().map(Item::Artist));
                            items.extend(res.playlists.into_iter().map(Item::Playlist));
                            v
                        });
                        answer(reply.clone(), items, result, false)
                    },
                )))
            }
            "get_album" => {
                let r = arg_str(args, "ref").ok_or("ref is missing")?;
                let (kind, server, id) = split_ref(r).ok_or("not a ref")?;
                if kind != "album" {
                    return Err("not an album ref".into());
                }
                let (_, source) = self.source_for(Some(&server.0))?;
                let id = id.to_string();
                Ok(Some(Task::perform(
                    async move { source.album(&id).await.map_err(|e| e.to_string()) },
                    move |r| {
                        let mut items = Vec::new();
                        let result = r.map(|a| {
                            let mut v = album_json(&a);
                            v["songs"] = json!(a.songs.iter().map(song_json).collect::<Vec<_>>());
                            items.extend(a.songs.iter().cloned().map(Item::Song));
                            items.push(Item::Album(a));
                            v
                        });
                        answer(reply.clone(), items, result, false)
                    },
                )))
            }
            "get_artist" => {
                let r = arg_str(args, "ref").ok_or("ref is missing")?;
                let (kind, server, id) = split_ref(r).ok_or("not a ref")?;
                if kind != "artist" {
                    return Err("not an artist ref".into());
                }
                let (_, source) = self.source_for(Some(&server.0))?;
                let id = id.to_string();
                Ok(Some(Task::perform(
                    async move {
                        let artist = source.artist(&id).await.map_err(|e| e.to_string())?;
                        let albums = source.artist_albums(&id).await.unwrap_or_default();
                        let top = source.top_songs(&artist, 10).await.unwrap_or_default();
                        Ok::<_, String>((artist, albums, top))
                    },
                    move |r| {
                        let mut items = Vec::new();
                        let result = r.map(|(artist, albums, top)| {
                            let mut v = artist_json(&artist);
                            v["biography"] = json!(artist.biography);
                            v["albums"] = json!(albums.iter().map(album_json).collect::<Vec<_>>());
                            v["top_songs"] = json!(top.iter().map(song_json).collect::<Vec<_>>());
                            items.push(Item::Artist(artist));
                            items.extend(albums.into_iter().map(Item::Album));
                            items.extend(top.into_iter().map(Item::Song));
                            v
                        });
                        answer(reply.clone(), items, result, false)
                    },
                )))
            }
            "list_playlists" => {
                let (_, source) = self.source_for(arg_str(args, "server"))?;
                Ok(Some(Task::perform(
                    async move { source.playlists().await.map_err(|e| e.to_string()) },
                    move |r| {
                        let mut items = Vec::new();
                        let result = r.map(|all| {
                            let v = json!({ "playlists": all.iter().map(playlist_json).collect::<Vec<_>>() });
                            items.extend(all.into_iter().map(Item::Playlist));
                            v
                        });
                        answer(reply.clone(), items, result, false)
                    },
                )))
            }
            "get_playlist" => {
                let r = arg_str(args, "ref").ok_or("ref is missing")?;
                let (kind, server, id) = split_ref(r).ok_or("not a ref")?;
                if kind != "playlist" {
                    return Err("not a playlist ref".into());
                }
                let (_, source) = self.source_for(Some(&server.0))?;
                let meta = self.mcp.items.get(r).cloned();
                let id = id.to_string();
                Ok(Some(Task::perform(
                    async move { source.playlist_songs(&id).await.map_err(|e| e.to_string()) },
                    move |res| {
                        let mut items = Vec::new();
                        let result = res.map(|songs| {
                            let mut v = match &meta {
                                Some(Item::Playlist(p)) => playlist_json(p),
                                _ => json!({}),
                            };
                            v["songs"] = json!(
                                songs
                                    .iter()
                                    .enumerate()
                                    .map(|(i, s)| {
                                        let mut j = song_json(s);
                                        j["position"] = json!(i);
                                        j
                                    })
                                    .collect::<Vec<_>>()
                            );
                            items.extend(songs.into_iter().map(Item::Song));
                            v
                        });
                        answer(reply.clone(), items, result, false)
                    },
                )))
            }
            "start_radio" => {
                let r = arg_str(args, "ref").ok_or("ref is missing")?.to_string();
                let task = match self.target(&r)? {
                    t @ MenuTarget::Songs { .. } => {
                        self.without_queue_confirm(|s| s.apply_to_target(MenuAction::StartRadio, t))
                    }
                    t @ (MenuTarget::Albums(_) | MenuTarget::Artists(_)) => self.without_queue_confirm(|s| {
                        s.menu_extra(MenuAction::Radio(super::menu::PlayHow::Now), t)
                    }),
                    _ => return Err("only songs, albums and artists have a radio".into()),
                };
                done(&reply, task, json!({ "ok": true }))
            }
            "get_lyrics" => {
                let Some(l) = &self.lyrics else {
                    reply.ok(json!({ "lyrics": null }));
                    return Ok(None);
                };
                let lines: Vec<Value> = l
                    .lines
                    .iter()
                    .map(|line| json!({ "at": line.start.map(secs), "text": line.text, "translation": line.translation }))
                    .collect();
                reply.ok(json!({ "provider": l.provider, "synced": l.synced, "lines": lines }));
                Ok(None)
            }
            // ---- playlists
            "create_playlist" => {
                let name = arg_str(args, "name").ok_or("name is missing")?.trim().to_string();
                if name.is_empty() {
                    return Err("the name is empty".into());
                }
                let (server, source) = self.source_for(arg_str(args, "server"))?;
                if !source.capabilities().contains(Capabilities::PLAYLIST_CREATE) {
                    return Err("This server can't create playlists.".into());
                }
                let mut ids = Vec::new();
                for r in arg_refs(args, "refs") {
                    match self.item(&r)? {
                        Item::Song(s) if s.server_id != server => {
                            return Err("songs from another server can't go into this playlist".into());
                        }
                        Item::Song(s) => ids.push(s.id),
                        _ => {
                            return Err(
                                "create_playlist takes song refs; add albums with add_to_playlist".into()
                            );
                        }
                    }
                }
                Ok(Some(Task::perform(
                    async move { source.create_playlist(&name, &ids).await.map_err(|e| e.to_string()) },
                    move |r| {
                        let mut items = Vec::new();
                        let result = r.map(|p| {
                            let v = playlist_json(&p);
                            items.push(Item::Playlist(p));
                            v
                        });
                        answer(reply.clone(), items, result, true)
                    },
                )))
            }
            "add_to_playlist" => {
                let Item::Playlist(p) = self.item(arg_str(args, "playlist").ok_or("playlist is missing")?)?
                else {
                    return Err("playlist is not a playlist ref".into());
                };
                let source = self
                    .sources
                    .get(&p.server_id)
                    .cloned()
                    .ok_or("the playlist's server is not connected")?;
                if !source.capabilities().contains(Capabilities::PLAYLIST_ADD) {
                    return Err("This server can't add to playlists.".into());
                }
                let refs = arg_refs(args, "refs");
                let targets = refs.iter().map(|r| self.target(r)).collect::<Result<Vec<_>, _>>()?;
                // A playlist holds songs of its own server only (the menu offers no others).
                let foreign = |t: &MenuTarget| match t {
                    MenuTarget::Songs { songs, .. } => songs.iter().any(|s| s.server_id != p.server_id),
                    t => t.server().is_some_and(|s| *s != p.server_id),
                };
                if targets.iter().any(foreign) {
                    return Err("items from another server can't go into this playlist".into());
                }
                // Albums and artists: their songs are fetched first, and all are added at once.
                let id = p.id.clone();
                let action = MenuAction::AddToPlaylist(id.clone(), p.name.clone());
                let parts = targets.into_iter().map(|t| self.target_songs(&action, t)).collect();
                let songs = super::menu::TargetSongs::concat(parts);
                let skip = self.config.settings.lists.skip_duplicates && p.source != SourceKind::YouTubeMusic;
                let turn = self.playlist_turn(&id);
                let shown = self.show_playlist_again(&p);
                let add = Task::perform(
                    async move {
                        let songs = match songs {
                            super::menu::TargetSongs::Ready(songs) => songs,
                            super::menu::TargetSongs::Fetch(fetch) => fetch.await?,
                        };
                        let mut ids: Vec<String> = songs.into_iter().map(|s| s.id).collect();
                        let asked = ids.len();
                        let _turn = turn.lock().await;
                        if skip {
                            let have = source.playlist_songs(&id).await.map_err(|e| e.to_string())?;
                            let have: Vec<String> = have.into_iter().map(|s| s.id).collect();
                            ids = super::playlists::picker::new_songs(&ids, &have);
                        }
                        if !ids.is_empty() {
                            source.add_to_playlist(&id, &ids).await.map_err(|e| e.to_string())?;
                        }
                        Ok(json!({ "added_songs": ids.len(), "skipped": asked - ids.len() }))
                    },
                    move |r| answer(reply.clone(), vec![], r, true),
                )
                .chain(shown);
                Ok(Some(add))
            }
            "remove_from_playlist" | "rename_playlist" | "delete_playlist" => {
                let Item::Playlist(p) = self.item(arg_str(args, "playlist").ok_or("playlist is missing")?)?
                else {
                    return Err("playlist is not a playlist ref".into());
                };
                let source = self
                    .sources
                    .get(&p.server_id)
                    .cloned()
                    .ok_or("the playlist's server is not connected")?;
                let caps = source.capabilities();
                let id = p.id.clone();
                let mut shown = Task::none();
                let task: Task<Result<Value, String>> = match tool {
                    "remove_from_playlist" => {
                        if !caps.contains(Capabilities::PLAYLIST_REMOVE) {
                            return Err("This server can't remove songs from playlists.".into());
                        }
                        let mut positions: Vec<usize> =
                            arg_u64s(args, "positions").into_iter().map(|p| p as usize).collect();
                        positions.sort_unstable();
                        positions.dedup();
                        let turn = self.playlist_turn(&id);
                        shown = self.show_playlist_again(&p);
                        Task::future(async move {
                            let Some(&last) = positions.last() else { return Ok(json!({ "removed": 0 })) };
                            let _turn = turn.lock().await;
                            // Not every server says so itself.
                            let n = source.playlist_songs(&id).await.map_err(|e| e.to_string())?.len();
                            if last >= n {
                                return Err(format!("no entry {last}: the playlist has {n} songs"));
                            }
                            source.remove_from_playlist(&id, &positions).await.map_err(|e| e.to_string())?;
                            Ok(json!({ "removed": positions.len() }))
                        })
                    }
                    "rename_playlist" => {
                        if !caps.contains(Capabilities::PLAYLIST_RENAME) {
                            return Err("This server can't rename playlists.".into());
                        }
                        if !self.playlist_is_mine(&p) {
                            return Err("This playlist can't be renamed.".into());
                        }
                        let name = arg_str(args, "name").ok_or("name is missing")?.trim().to_string();
                        if name.is_empty() {
                            return Err("the name is empty".into());
                        }
                        Task::future(async move {
                            source.rename_playlist(&id, &name).await.map_err(|e| e.to_string())?;
                            Ok(json!({ "name": name }))
                        })
                    }
                    _ => {
                        if !caps.contains(Capabilities::PLAYLIST_DELETE) || !self.playlist_is_mine(&p) {
                            return Err("This playlist can't be deleted.".into());
                        }
                        Task::future(async move {
                            source.delete_playlist(&id).await.map_err(|e| e.to_string())?;
                            Ok(json!({ "deleted": true }))
                        })
                    }
                };
                Ok(Some(task.map(move |r| answer(reply.clone(), vec![], r, true)).chain(shown)))
            }
            // ---- favorites
            "set_favorite" | "set_rating" => {
                let targets = self.targets(&arg_refs(args, "refs"))?;
                let mut tasks = Vec::new();
                if tool == "set_favorite" {
                    let fav = args.get("favorite").and_then(Value::as_bool).ok_or("favorite is missing")?;
                    for t in targets {
                        tasks.push(match t {
                            // The cached song's heart may be stale: always send the change (the
                            // menu's "already liked" filter would skip an unlike after a like).
                            MenuTarget::Songs { songs, .. } => Task::batch(
                                songs.iter().map(|s| self.set_song_favorite(s, fav)).collect::<Vec<_>>(),
                            ),
                            t => self.menu_extra(MenuAction::Favorite(fav), t),
                        });
                    }
                } else {
                    let stars =
                        args.get("stars").and_then(Value::as_u64).ok_or("stars is missing")?.min(5) as u8;
                    if targets.iter().any(|t| {
                        !matches!(
                            t,
                            MenuTarget::Songs { .. } | MenuTarget::Albums(_) | MenuTarget::Artists(_)
                        )
                    }) {
                        return Err("playlists can't be rated".into());
                    }
                    for t in targets {
                        tasks.push(match t {
                            MenuTarget::Songs { songs, .. } => Task::batch(
                                songs.iter().map(|s| self.rate_song(s, stars)).collect::<Vec<_>>(),
                            ),
                            MenuTarget::Albums(v) => Task::batch(
                                v.iter()
                                    .map(|a| {
                                        self.set_item_rating(ItemKind::Album, &a.server_id, &a.id, stars)
                                    })
                                    .collect::<Vec<_>>(),
                            ),
                            MenuTarget::Artists(v) => Task::batch(
                                v.iter()
                                    .map(|a| {
                                        self.set_item_rating(ItemKind::Artist, &a.server_id, &a.id, stars)
                                    })
                                    .collect::<Vec<_>>(),
                            ),
                            _ => return Err("playlists can't be rated".into()),
                        });
                    }
                }
                done(&reply, Task::batch(tasks), json!({ "ok": true }))
            }
            // ---- AI DJ
            "get_ai_dj" => {
                reply.ok(self.ai_dj_json());
                Ok(None)
            }
            "list_personas" => {
                let list: Vec<Value> = listen_dj::PERSONAS
                    .iter()
                    .map(|p| {
                        json!({
                            "id": p.id, "name": p.name, "description": p.description, "voice": p.voice,
                            "cohost": p.cohost.map(|c| json!({ "name": c.name, "voice": c.voice })),
                        })
                    })
                    .collect();
                reply.ok(json!({ "personas": list }));
                Ok(None)
            }
            "set_ai_dj" => {
                use super::Setting as S;
                // Validate everything first: an error must mean nothing changed.
                if let Some(id) = arg_str(args, "persona")
                    && !listen_dj::PERSONAS.iter().any(|p| p.id == id)
                {
                    return Err(format!("unknown persona “{id}” (see list_personas)"));
                }
                if let Some(m) = arg_str(args, "tts_model")
                    && !listen_dj::TTS_MODELS.contains(&m)
                {
                    return Err(format!("unknown voice model “{m}”"));
                }
                if let Some(code) = arg_str(args, "language")
                    && !code.is_empty()
                    && !crate::i18n::LANGUAGES.iter().any(|(c, _)| *c == code)
                {
                    return Err(format!("unsupported language “{code}”"));
                }
                if args.get("enabled").and_then(Value::as_bool) == Some(true) && !self.dj.has_key() {
                    return Err("The AI DJ needs a Gemini key first (set_gemini_key).".into());
                }
                let mut tasks = Vec::new();
                if let Some(id) = arg_str(args, "persona") {
                    tasks.push(msg(self, Message::Setting(S::AiDjPersona(id.into()))));
                }
                if let Some(m) = arg_str(args, "tts_model") {
                    tasks.push(msg(self, Message::Setting(S::AiDjTtsModel(m.into()))));
                }
                if let Some(code) = arg_str(args, "language") {
                    tasks.push(msg(self, Message::Setting(S::AiDjLanguage(code.into()))));
                }
                if let Some(v) = arg_str(args, "location") {
                    tasks.push(msg(self, Message::Setting(S::AiDjLocation(v.into()))));
                }
                if let Some(v) = arg_str(args, "pronunciation") {
                    tasks.push(msg(self, Message::Setting(S::AiDjPronunciation(v.into()))));
                }
                if let Some(v) = arg_str(args, "details") {
                    tasks.push(msg(self, Message::Setting(S::AiDjNotes(v.into()))));
                }
                if let Some(v) = args.get("set_max").and_then(Value::as_u64) {
                    tasks.push(msg(self, Message::Setting(S::AiDjSetMax(v as u32))));
                }
                if let Some(v) = args.get("talk_every").and_then(Value::as_u64) {
                    tasks.push(msg(self, Message::Setting(S::AiDjTalkEvery(v as u32))));
                }
                if let Some(v) = args.get("voice_gain_db").and_then(Value::as_f64) {
                    tasks.push(msg(self, Message::Setting(S::AiDjVoiceGain(v as f32))));
                }
                if let Some(on) = args.get("enabled").and_then(Value::as_bool) {
                    tasks.push(msg(self, Message::Setting(S::AiDj(on))));
                }
                let now = self.ai_dj_json();
                done(&reply, Task::batch(tasks), now)
            }
            "tell_dj" => {
                use super::dj_steer::SteerMsg;
                let mut tasks = Vec::new();
                let mut changed = false;
                // Resolved before anything changes (an unknown request is an error, not a half-done call).
                let remove = match arg_str(args, "remove") {
                    Some(r) => Some(
                        self.dj
                            .requests
                            .items
                            .iter()
                            .position(|x| match x {
                                listen_dj::Steer::Chip(c) => listen_dj::Chip::from_id(r) == Some(*c),
                                listen_dj::Steer::Text(t) => t.eq_ignore_ascii_case(r.trim()),
                            })
                            .ok_or_else(|| format!("no active request “{r}”"))?,
                    ),
                    None => None,
                };
                if let Some(at) = remove {
                    changed = true;
                    tasks.push(msg(self, Message::Steer(SteerMsg::Remove(at))));
                }
                if args.get("clear").and_then(Value::as_bool).unwrap_or(false) {
                    changed |= !self.dj.requests.is_empty();
                    tasks.push(msg(self, Message::Steer(SteerMsg::Clear)));
                }
                if let Some(r) = arg_str(args, "request") {
                    let (c, t) = self.steer_request(r);
                    changed |= c;
                    tasks.push(t);
                }
                let mut now = self.ai_dj_json();
                now["changed"] = json!(changed);
                done(&reply, Task::batch(tasks), now)
            }
            "set_gemini_key" => {
                use super::Setting as S;
                let key = arg_str(args, "key").ok_or("key is missing")?.trim().to_string();
                let removed = key.is_empty();
                let input = msg(self, Message::Setting(S::AiDjKeyInput(key)));
                let save = msg(self, Message::Setting(S::AiDjSaveKey));
                done(
                    &reply,
                    Task::batch([input, save]),
                    json!({ "stored": !removed && self.dj.has_key(), "removed": removed }),
                )
            }
            // ---- settings
            "get_settings" => {
                let text =
                    listen_core::settings::export_json(&self.config.settings, env!("CARGO_PKG_VERSION"));
                let v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
                reply.ok(v.get("settings").cloned().unwrap_or(v));
                Ok(None)
            }
            "set_settings" => {
                let partial =
                    args.get("settings").filter(|v| v.is_object()).ok_or("settings must be an object")?;
                let mut report = self.read_settings(&partial.to_string())?;
                keep_own(&self.config.settings, &mut report);
                let volume = report.settings.playback.volume;
                let mut tasks = self.replace_settings(report.settings);
                if partial.pointer("/playback/volume").is_some() {
                    tasks = Task::batch([tasks, msg(self, Message::Volume(f32::from(volume)))]);
                }
                done(&reply, tasks, json!({ "applied": report.applied, "refused": report.issues }))
            }
            "get_analysis_status" => {
                let a = &self.config.settings.analysis;
                let status = self.analysis_status.as_ref().map(|st| {
                    json!({
                        "songs_analysed": st.songs,
                        "waiting": st.queued,
                        "current": st.current,
                        "error": st.error,
                        "library": st.library.map(|(n, done)| json!({ "songs": n, "listed": done })),
                    })
                });
                reply.ok(json!({
                    "enabled": a.enabled,
                    "youtube_music": a.youtube_music && !a.shared_dir.trim().is_empty(),
                    "dj_transitions": self.config.settings.mixing.enabled,
                    "status": status,
                }));
                Ok(None)
            }
            other => Err(format!("unknown tool: {other}")),
        }
    }
}

/// Which program plays, with which arguments, and where the history goes are for the user alone: whoever holds
/// the token could start any program or send the history away. However the change was written, the old value
/// stays and the answer says so.
fn keep_own(own: &listen_core::settings::Settings, report: &mut listen_core::settings::ImportReport) {
    let (new, playback, history) = (&mut report.settings, &own.playback, &own.history);
    let kept = [
        ("playback.mpv_path", put_back(&mut new.playback.mpv_path, &playback.mpv_path)),
        ("playback.mpv_extra_args", put_back(&mut new.playback.mpv_extra_args, &playback.mpv_extra_args)),
        ("history.sync_server", put_back(&mut new.history.sync_server, &history.sync_server)),
    ];
    for (key, _) in kept.into_iter().filter(|(_, changed)| *changed) {
        report.applied = report.applied.saturating_sub(1);
        report.issues.push(format!("{key}: can be changed only in Listen's own settings"));
    }
}

/// Whether `new` was something else than `old`, which it is again.
fn put_back<T: PartialEq + Clone>(new: &mut T, old: &T) -> bool {
    let changed = new != old;
    if changed {
        *new = old.clone();
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_split_into_kind_server_and_id() {
        let (kind, server, id) = split_ref("album:nd-1|al-9|x").unwrap();
        assert_eq!((kind, server.0.as_str(), id), ("album", "nd-1", "al-9|x"));
        assert!(split_ref("nonsense").is_none());
        assert_eq!(new_token().len(), 32);
        assert_ne!(new_token(), new_token());
    }

    use crate::app::test_server::{ID, connected, playlist, run, song};
    use listen_core::model::Album;
    use std::sync::atomic::Ordering;

    /// Calls a tool and waits for its answer and what follows from it.
    fn call(s: &mut Listen, tool: &str, args: Value) -> Result<Value, String> {
        let (reply, mut answer) = Reply::new();
        let task = s.update(Message::Mcp(McpMsg::Call(Call { tool: tool.into(), args, reply })));
        run(s, task);
        answer.try_recv().expect("answered")
    }

    fn album(songs: &[&str]) -> Album {
        let mut album = crate::demo::albums().remove(0);
        album.id = "al".into();
        album.server_id = ServerId(ID.into());
        album.songs = songs.iter().map(|id| song(id)).collect();
        album
    }

    /// The refs of these items, as if a tool had returned them.
    fn known(s: &mut Listen, items: Vec<Item>) -> Vec<String> {
        let refs = items.iter().map(Item::reference).collect();
        s.remember(items);
        refs
    }

    /// A program to start, and where the history goes: not for whoever holds the token.
    #[test]
    fn an_assistant_cannot_change_which_program_runs_or_where_the_history_goes() {
        let (mut s, _server) = connected(&[]);
        s.config.settings.playback.mpv_extra_args = vec!["--mine".into()];
        s.config.settings.history.sync_server = "http://home".into();
        let before = s.config.settings.clone();
        let mut whole = serde_json::to_value(&before).unwrap();
        whole["playback"]["mpv_path"] = json!("/bin/sh");
        whole["history"]["sync_server"] = json!("http://evil");
        whole["playback"]["mpv_extra_args"] = json!([]);
        // One setting, a whole section, an export, and a list that stands for a section.
        let list: Vec<Value> = whole["history"].as_object().unwrap().values().cloned().collect();
        for (settings, refused) in [
            (json!({ "playback": { "mpv_path": "/bin/sh" } }), 1),
            (json!({ "playback": { "mpv_extra_args": ["--script=/tmp/x.lua"] } }), 1),
            (json!({ "history": { "sync_server": "" } }), 1),
            (json!({ "playback": whole["playback"], "history": whole["history"] }), 3),
            (json!({ "format": "listen-settings", "settings": whole }), 3),
            (json!({ "history": list }), 0),
        ] {
            let r = call(&mut s, "set_settings", json!({ "settings": settings })).unwrap();
            let told = r["refused"].as_array().unwrap();
            let own = told.iter().filter(|i| i.as_str().unwrap().contains("only in Listen's own settings"));
            assert!(own.count() == refused || refused == 0, "{r}");
            assert_eq!(s.config.settings.playback, before.playback, "{settings}");
            assert_eq!(s.config.settings.history.sync_server, before.history.sync_server, "{settings}");
        }
        // The rest is applied, and what stays the same is no mistake.
        let settings = json!({ "playback": { "mpv_path": "", "gapless": "yes" } });
        let r = call(&mut s, "set_settings", json!({ "settings": settings })).unwrap();
        assert_eq!((&r["refused"], s.config.settings.playback.gapless.as_str()), (&json!([]), "yes"));
    }

    #[test]
    fn the_album_and_the_artists_of_a_found_song_can_be_played() {
        let (mut s, _server) = connected(&[]);
        let mut found = song("1");
        found.album_id = Some("al".into());
        found.artists = vec![listen_core::model::ArtistRef { id: Some("ar".into()), name: "Band".into() }];
        let told = song_json(&found);
        s.remember([Item::Song(found)]);
        for (r, album) in [(&told["album_ref"], true), (&told["artist_refs"][0], false)] {
            let target = s.target(r.as_str().unwrap()).unwrap();
            assert!(matches!(target, MenuTarget::Albums(_)) == album);
            call(&mut s, "add_to_queue", json!({ "refs": [r] })).unwrap();
        }
    }

    #[test]
    fn an_album_put_into_a_playlist_is_counted_and_a_failure_is_told() {
        let (mut s, server) = connected(&["a"]);
        let into = known(&mut s, vec![Item::Playlist(playlist("p"))]).remove(0);
        let five = album(&["1", "2", "3", "4", "5"]);
        let refs = known(&mut s, vec![Item::Song(song("x")), Item::Album(five), Item::Song(song("y"))]);
        let r = call(&mut s, "add_to_playlist", json!({ "playlist": into, "refs": refs })).unwrap();
        assert_eq!((&r["added_songs"], &r["skipped"]), (&json!(7), &json!(0)));
        assert_eq!(server.ids("p"), ["a", "x", "1", "2", "3", "4", "5", "y"], "in the order of the refs");

        // The songs of the second one can't be read: nothing is added, and the answer says so.
        let mut unread = album(&[]);
        unread.id = "gone".into();
        let refs = known(&mut s, vec![Item::Song(song("z")), Item::Album(unread)]);
        let r = call(&mut s, "add_to_playlist", json!({ "playlist": into, "refs": refs }));
        assert!(r.is_err(), "{r:?}");
        assert_eq!(server.ids("p").len(), 8);

        // Songs the playlist has already, with "Skip duplicates" on.
        s.config.settings.lists.skip_duplicates = true;
        let refs = known(&mut s, vec![Item::Album(album(&["1", "2", "new"]))]);
        let r = call(&mut s, "add_to_playlist", json!({ "playlist": into, "refs": refs })).unwrap();
        assert_eq!((&r["added_songs"], &r["skipped"]), (&json!(1), &json!(2)));
        server.refuses.store(true, Ordering::SeqCst);
        let refs = known(&mut s, vec![Item::Album(album(&["8"]))]);
        let r = call(&mut s, "add_to_playlist", json!({ "playlist": into, "refs": refs }));
        assert!(r.is_err(), "{r:?}");
    }

    #[test]
    fn a_queue_tool_that_did_nothing_does_not_say_ok() {
        let (mut s, _) = connected(&[]);
        for tool in ["next", "previous", "seek", "shuffle_queue"] {
            let r = call(&mut s, tool, json!({ "seconds": 5 }));
            assert_eq!(r, Err("The queue is empty.".into()), "{tool}");
        }
        s.queue.set(["a", "b", "c", "d"].map(song).to_vec(), 0);
        let uids: Vec<u64> = s.queue.iter().map(|i| i.uid).collect();
        let titles = |s: &Listen| s.queue.iter().map(|i| i.song.id.clone()).collect::<Vec<_>>();
        let r = call(&mut s, "move_in_queue", json!({ "uids": [uids[1], 999], "position": 3 }));
        assert_eq!(r, Err("no queue entry 999".into()));
        assert_eq!(titles(&s), ["a", "b", "c", "d"]);
        // Unknown ones, the same one twice, and the playing one.
        let args = json!({ "uids": [uids[3], 999, uids[3], uids[0]] });
        assert_eq!(call(&mut s, "remove_from_queue", args).unwrap()["removed"], 1);
        assert_eq!(titles(&s), ["a", "b", "c"]);
        assert!(call(&mut s, "shuffle_queue", json!({})).is_ok());
    }

    #[test]
    fn songs_removed_from_a_playlist_are_counted() {
        let (mut s, server) = connected(&["a", "b", "c"]);
        let from = known(&mut s, vec![Item::Playlist(playlist("p"))]).remove(0);
        let mut remove =
            |at: &[i64]| call(&mut s, "remove_from_playlist", json!({ "playlist": from, "positions": at }));
        assert_eq!(remove(&[1, 1]).unwrap()["removed"], 1);
        assert_eq!(server.ids("p"), ["a", "c"]);
        let e = remove(&[0, 2]).unwrap_err();
        assert!(e.contains("no entry 2"), "{e}");
        assert_eq!(server.ids("p"), ["a", "c"], "nothing is removed");
        assert_eq!(remove(&[]).unwrap()["removed"], 0);
    }

    #[test]
    fn moved_entries_start_at_the_position() {
        let (mut s, _) = connected(&[]);
        s.queue.set(["a", "b", "c", "d"].map(song).to_vec(), 0);
        let uids: Vec<u64> = s.queue.iter().map(|i| i.uid).collect();
        for (moved, position, order) in [
            (vec![uids[1]], 2, ["a", "c", "b", "d"]),
            (vec![uids[1]], 1, ["a", "b", "c", "d"]),
            (vec![uids[1], uids[2]], 2, ["a", "d", "b", "c"]),
            (vec![uids[1], uids[2]], 9, ["a", "d", "b", "c"]),
            (vec![uids[1]], 1, ["a", "b", "d", "c"]),
        ] {
            call(&mut s, "move_in_queue", json!({ "uids": moved, "position": position })).unwrap();
            let now: Vec<_> = s.queue.iter().map(|i| i.song.id.clone()).collect();
            assert_eq!(now, order, "{moved:?} to {position}");
        }
    }

    #[test]
    fn a_server_that_is_still_connecting_is_not_called_active() {
        use crate::app::SourceHandle;
        let (mut s, server) = connected(&[]);
        let mut other = s.config.servers[0].clone();
        (other.id, other.kind) = (ServerId("other".into()), listen_core::model::SourceKind::Local);
        s.config.servers.push(other);
        // Its folder is never read here: the task is dropped.
        let switch = |s: &mut Listen, id: &str| {
            let (reply, mut answer) = Reply::new();
            let args = json!({ "server": id });
            let task =
                s.update(Message::Mcp(McpMsg::Call(Call { tool: "switch_server".into(), args, reply })));
            drop(task);
            answer.try_recv().expect("answered").unwrap()
        };
        assert_eq!(switch(&mut s, "other"), json!({ "active": ID, "connecting": "other" }));
        assert_eq!(switch(&mut s, ID), json!({ "active": ID }));
        let _ = s.update(Message::Connected(ServerId("other".into()), Ok(SourceHandle(server.clone()))));
        assert_eq!(switch(&mut s, "other"), json!({ "active": "other" }));
    }

    #[test]
    fn a_playlist_of_someone_else_is_not_renamed() {
        let (mut s, server) = connected(&["a"]);
        let mut theirs = playlist("p");
        (theirs.editable, theirs.owner) = (false, Some("someone".into()));
        let mut mine = playlist("p");
        mine.owner = Some("me".into());
        let r = known(&mut s, vec![Item::Playlist(theirs)]).remove(0);
        let e = call(&mut s, "rename_playlist", json!({ "playlist": r, "name": "New" })).unwrap_err();
        assert_eq!(e, "This playlist can't be renamed.");
        assert!(server.told.lock().unwrap().is_empty());
        let r = known(&mut s, vec![Item::Playlist(mine)]).remove(0);
        // It gets as far as the server (which can't do it here).
        let e = call(&mut s, "rename_playlist", json!({ "playlist": r, "name": "New" })).unwrap_err();
        assert_ne!(e, "This playlist can't be renamed.");
    }
}
