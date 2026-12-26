//! Runs one mpv per [`PlayerConfig`] (deck 0, deck 1, the AI DJ's voice) and forwards its events as
//! messages. After `Crashed` (or a failed start) the stream parks instead of restarting mpv in a loop:
//! the deck stays dead until a new `generation` (Reload mpv, `AudioMsg::ReloadMpv`) restarts it.

use crate::app::Message;
use iced::Subscription;
use iced::futures::{SinkExt, Stream};
use listen_player::{MpvOptions, Player, PlayerEvent};
use std::hash::Hash;

/// What the mpv process is started with; changing it restarts the player.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PlayerConfig {
    pub binary: String,
    pub extra_args: Vec<String>,
    /// Where the messages of mpv go (see [`crate::logging`]).
    pub log_file: Option<std::path::PathBuf>,
    pub role: Role,
    /// Bumped to restart mpv with the same settings ("Reload mpv").
    pub generation: u32,
}

/// Which mpv this is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// A music deck: 0 plays normally, 1 joins for DJ transitions.
    Deck(u8),
    /// The AI DJ's voice player (talks over the music).
    Voice,
}

impl PlayerConfig {
    pub fn from_settings(s: &listen_core::settings::Playback) -> Self {
        let configured = s.mpv_path.trim();
        let binary = std::env::var("LISTEN_MPV").unwrap_or_else(|_| {
            if configured.is_empty() {
                listen_core::platform::tool("mpv").to_string_lossy().into_owned()
            } else {
                configured.to_string()
            }
        });
        // `--cover-art-auto` etc. from Feishin presets are harmless; keep them.
        let mut extra_args = s.mpv_extra_args.clone();
        // Developer/testing hook, e.g. LISTEN_MPV_ARGS="--ao=null".
        if let Ok(more) = std::env::var("LISTEN_MPV_ARGS") {
            extra_args.extend(more.split_whitespace().map(String::from));
        }
        Self { binary, extra_args, log_file: crate::logging::mpv_log(), role: Role::Deck(0), generation: 0 }
    }

    /// The same mpv, as the AI DJ's voice player.
    pub fn voice(&self) -> Self {
        // No extra args (audio filters etc. are for the music) and no log file (the music player
        // owns it); the testing hook still applies (e.g. `--speed` in headless runs).
        let extra_args = std::env::var("LISTEN_MPV_ARGS")
            .map(|a| a.split_whitespace().filter(|a| *a != "--ao=null").map(String::from).collect())
            .unwrap_or_default();
        Self {
            binary: self.binary.clone(),
            extra_args,
            log_file: None,
            role: Role::Voice,
            generation: self.generation,
        }
    }

    /// The same mpv as the second music deck (DJ transitions).
    pub fn deck_b(&self) -> Self {
        // Its lines would mix with deck 0's.
        Self { log_file: None, role: Role::Deck(1), ..self.clone() }
    }
}

#[derive(Debug, Clone)]
pub enum PlayerMsg {
    Ready(Player),
    Failed(String),
    Event(PlayerEvent),
}

pub fn subscription(config: PlayerConfig) -> Subscription<Message> {
    Subscription::run_with(config, worker)
}

/// Writes mpv's lines to `path` while this mpv runs.
fn player_log(path: &std::path::Path) -> Option<tokio::sync::mpsc::UnboundedSender<String>> {
    let mut log = crate::logging::PlayerLog::open(path)?;
    let (lines, mut said) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(line) = said.recv().await {
            log.line(&line);
        }
    });
    Some(lines)
}

fn worker(config: &PlayerConfig) -> impl Stream<Item = Message> + use<> {
    let config = config.clone();
    iced::stream::channel(64, async move |mut out: iced::futures::channel::mpsc::Sender<Message>| {
        let voice = config.role == Role::Voice;
        let wrap = move |msg| match config.role {
            Role::Deck(n) => Message::Deck(n, msg),
            Role::Voice => Message::Voice(msg),
        };
        // Tests and headless runs pass `--ao=null` for the music; the voice follows.
        let null_audio = voice && std::env::var("LISTEN_MPV_ARGS").is_ok_and(|a| a.contains("--ao=null"));
        let opts = MpvOptions {
            binary: config.binary.into(),
            extra_args: config.extra_args,
            null_audio,
            log_file: None,
            log: config.log_file.as_deref().and_then(player_log),
            // The visualizer captures the decks by these names (never the voice).
            client_name: match config.role {
                Role::Deck(0) => "Listen".into(),
                Role::Deck(_) => "Listen B".into(),
                Role::Voice => "Listen DJ".into(),
            },
            audio_buffer: None,
            video: false,
        };
        match Player::spawn(&opts).await {
            Ok((player, mut events)) => {
                let _ = out.send(wrap(PlayerMsg::Ready(player))).await;
                while let Some(event) = events.recv().await {
                    let crashed = event == PlayerEvent::Crashed;
                    // The voice player's clock isn't needed.
                    if voice && matches!(event, PlayerEvent::Position(_)) {
                        continue;
                    }
                    if out.send(wrap(PlayerMsg::Event(event))).await.is_err() || crashed {
                        break;
                    }
                }
            }
            Err(e) => {
                let _ = out.send(wrap(PlayerMsg::Failed(e.to_string()))).await;
            }
        }
        // Keep the stream alive so iced doesn't restart the worker in a loop.
        std::future::pending::<()>().await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::StreamExt;

    /// `mpv.log` keeps what mpv says about a stream, for every kind of source, but no login.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_player_log_has_no_address_with_a_login() {
        let binary = std::env::var("LISTEN_MPV").unwrap_or_else(|_| "mpv".into());
        if std::process::Command::new(&binary).arg("--version").output().is_err() {
            return;
        }
        let log = std::env::temp_dir().join(format!("listen-player-log-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&log);
        let config = PlayerConfig {
            binary,
            extra_args: vec!["--ao=null".into()],
            log_file: Some(log.clone()),
            role: Role::Deck(0),
            generation: 0,
        };
        let mut messages = Box::pin(worker(&config));
        let Some(Message::Deck(0, PlayerMsg::Ready(player))) = messages.next().await else {
            panic!("mpv did not start")
        };
        let streams = [
            "http://127.0.0.1:1/rest/stream?u=alex&t=SECRET&s=SALT&id=1",
            "http://127.0.0.1:1/Audio/2/universal?ApiKey=SECRET",
            "http://alex:SECRET@127.0.0.1:1/radio3",
            "http://127.0.0.1:1/videoplayback4?ip=198.51.100.7&sig=SECRET&lsig=SECRET",
        ];
        for url in streams {
            player.play(&listen_player::Track::url(url), None).await.unwrap();
            loop {
                let said = tokio::time::timeout(std::time::Duration::from_secs(20), messages.next()).await;
                if let Some(Message::Deck(0, PlayerMsg::Event(PlayerEvent::Error(_)))) = said.unwrap() {
                    break;
                }
            }
        }
        // mpv crashes: what it said before is kept.
        player.mpv().command(serde_json::json!(["quit"])).await.ok();
        for _ in 0..100 {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            if text.matches("Failed to open").count() == streams.len() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let text = std::fs::read_to_string(&log).unwrap();
        for said in ["mpv-version: mpv", "stream?u=", "universal", "radio3", "videoplayback4"] {
            assert!(text.contains(said), "{said}: {text}");
        }
        crate::logging::assert_log_without_secrets(&log, "127.0.0.1:1/rest/stream");
    }
}
