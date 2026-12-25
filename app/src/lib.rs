//! Listen, a Feishin-style music player. `main.rs` parses arguments, runs a `--check-*` tool instead of
//! the window when one is the first argument (each must be listed in [`USAGE`]), takes the
//! single-instance lock and starts iced; everything else lives here so tests can render views headlessly.

pub mod app;
pub mod appearance;
pub mod check;
pub mod check_ai_dj_pool;
pub mod check_bridges;
pub mod check_mix;
pub mod check_tempo;
pub mod check_ytm;
pub mod demo;
pub mod desktop_theme;
pub mod dialog;
pub mod discord;
#[cfg(any(windows, test))]
pub mod displays_win;
#[cfg(target_os = "linux")]
pub mod global_shortcuts;
pub mod heart_rate;
pub mod hotkeys;
pub mod i18n;
pub mod icons;
pub mod images;
pub mod inhibit;
pub mod logging;
pub mod mcp;
pub mod media_types;
pub mod milkdrop;
#[cfg(target_os = "linux")]
pub mod mpris;
/// The System Media Transport Controls, under the name the app code uses.
#[cfg(windows)]
#[path = "smtc.rs"]
pub mod mpris;
pub mod notify;
pub mod playback;
pub mod remote;
pub mod secrets;
pub mod shutdown;
pub mod single_instance;
pub mod style;
#[cfg(target_os = "linux")]
pub mod tray;
#[cfg(windows)]
#[path = "tray_win.rs"]
pub mod tray;
#[cfg(any(target_os = "linux", windows))]
pub mod tray_menu;
pub mod ui;
pub mod visualizer;

#[cfg(test)]
mod source_rules;

use std::path::PathBuf;

pub const FONTS: [&[u8]; 8] = [
    include_bytes!("../../assets/fonts/Inter-Regular.ttf"),
    include_bytes!("../../assets/fonts/Inter-Medium.ttf"),
    include_bytes!("../../assets/fonts/Inter-SemiBold.ttf"),
    include_bytes!("../../assets/fonts/Inter-Bold.ttf"),
    include_bytes!("../../assets/fonts/Poppins-Regular.ttf"),
    include_bytes!("../../assets/fonts/Poppins-Medium.ttf"),
    include_bytes!("../../assets/fonts/Poppins-SemiBold.ttf"),
    include_bytes!("../../assets/fonts/Poppins-Bold.ttf"),
];

pub const USAGE: &str = "\
Usage: listen [OPTIONS]

Options:
  --demo                 Use the built-in demo library (no server needed)
  --queue                Open the queue sidebar on start (with --demo)
  --video                Start with the video switch on (with --demo)
  --fullscreen           Open the full-screen player on start (with --demo)
  --theme <ID>           Force a Feishin theme id (e.g. tokyoNight, defaultLight)
  --size <WxH>           Initial window size (default 1600x950)
  --screenshot <PATH>    Save a PNG of the window after start-up, then exit
  --screenshot-delay <MS>  Wait before the screenshot (default 2500)
  --login <URL> <USER>   Sign in for this run only (password from $LISTEN_PASSWORD;
                         nothing is saved)
  --route <PAGE>         Start on home, albums, artists, tracks, favorites, recent, stats, mixes, radio,
                         rips (the rip window) or settings
  --autoplay             Start playing the first home album (with --login)
  --ephemeral            Don't save settings or credentials (tests, demos)
  --onboarding           Show the first-start wizard (with --ephemeral: screenshots)
  --check-youtube-music  Sign in with the browser's YouTube session and print what
                         Listen sees of the library (counts only), then exit
  --check-ai-dj [--no-voice] [--rounds N] [--no-judge] [--dump-prompt] [--request R] [--offline]
                         Run AI DJ rounds (default 2) against Gemini with a sample
                         song pool, grade every break with a judge call and save
                         the first two spoken breaks as WAV, then exit; --request
                         (calmer, more_energy, no_ballads, … or free text) is told
                         to the DJ before round 2
  --song-card <TITLE> <ARTIST> [--album A] [--year Y] [--lang de|en]
                         Build the full-screen About card (Gemini with Google
                         Search, MusicBrainz credits), print it as JSON, then exit
  --known-words <TITLE> <ARTIST> [--lrc FILE] [--hub URL]
                         Print the song's Korean words with their Lute status
                         (vocab-hub) and the share of known words as JSON, then exit
  --weekly-stats [--history PATH] [--now UNIX]
                         Print the Statistics page's Last 4 weeks numbers as
                         JSON (default: this computer's history), then exit
  --memory [--history PATH] [--now UNIX] [--limit N]
                         Print the memory model as JSON: the top forgotten
                         favourites and the worn-out songs rested from DJ picks
  --check-cd             CD ripping check without ripping: tools, drive and read
                         offset, the disc's TOC and MusicBrainz match, the music
                         folder and Navidrome, then exit
  -h, --help             Show this help
  -V, --version          Show the version

Developer checks (each must be the first argument, then exits; see the command-line
reference in the docs):
  --check-ytm-session [--write]   Like, playlist and library round trips on the
                         YouTube Music account (dry run without --write)
  --check-analysis [N | FILE | URL | ytm:<id> | ytm [N]]
                         Analyse songs into the shared store and compare tempo
  --analyze-library [--jobs N]    Analyse every not yet analysed Navidrome song
  --check-mix <A> <B> [--render out.wav] [--lyrics-a a.lrc] [--lyrics-b b.lrc] [--levels out.jsonl]
                         Plan (and render) the DJ transition from A into B
  --check-bridges <analysis dir> <embeddings dir> <history.jsonl> [--pairs N] [--all] [--gain X]
  --check-ai-dj-pool <analysis dir> <embeddings dir> <history.jsonl> [--at TITLE]…
  --check-tempo <analysis dir> <embeddings dir> <history.jsonl> [--bpm N] [--want N]
                         [--current HINT] [--before HINT]… [--probe HINT]…
                         Replay bridges, the AI DJ pool or heart-rate tempo fills
                         over a copy of the analysis folder (the one holding v1/)
  --flow-weights [--history FILE] [--store DIR] [--simulate N [--seed S]]
                         Print the flow weights learnt from the history
  --focus [--history PATH] [--store DIR] [--fills N] [--per-fill N] [--pool N] [--seed N]
                         Compare focus-mode fills with ordinary ones as JSON";

/// The first window's size without `--size` or a saved window state (also in the `--help` text).
pub const DEFAULT_WINDOW_SIZE: (f32, f32) = (1600.0, 950.0);

#[derive(Debug, Clone)]
pub struct Args {
    pub demo: bool,
    /// Demo songs play generated audio through mpv (off for screenshots and tests).
    pub demo_audio: bool,
    pub show_queue: bool,
    /// Start with the song/video switch on (for headless demo tests).
    pub video: bool,
    /// Open the full-screen player on start (for headless demo screenshots).
    pub fullscreen: bool,
    pub theme: Option<String>,
    /// `--size`; `None` = not given (the saved window state, else [`DEFAULT_WINDOW_SIZE`]).
    pub size: Option<(f32, f32)>,
    pub screenshot: Option<PathBuf>,
    pub screenshot_delay_ms: u64,
    /// Ephemeral sign-in: (url, user); password from `LISTEN_PASSWORD`.
    pub login: Option<(String, String)>,
    pub route: Option<String>,
    pub autoplay: bool,
    /// Start from default settings (unless `--login`) and never write config or credentials.
    pub ephemeral: bool,
    /// Show the first-start wizard even though this run is a demo or ephemeral.
    pub onboarding: bool,
}

impl Args {
    pub fn parse(mut it: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut args = Args {
            demo: false,
            demo_audio: false,
            show_queue: false,
            video: false,
            fullscreen: false,
            theme: None,
            size: None,
            screenshot: None,
            screenshot_delay_ms: 2500,
            login: None,
            route: None,
            autoplay: false,
            ephemeral: false,
            onboarding: false,
        };
        while let Some(arg) = it.next() {
            let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
            match arg.as_str() {
                "--demo" => {
                    args.demo = true;
                    args.demo_audio = true;
                }
                "--queue" => args.show_queue = true,
                "--video" => args.video = true,
                "--fullscreen" => args.fullscreen = true,
                "--theme" => args.theme = Some(value("--theme")?),
                "--size" => {
                    let v = value("--size")?;
                    let (w, h) = v.split_once('x').ok_or("--size expects WxH")?;
                    args.size =
                        Some((w.parse().map_err(|_| "bad width")?, h.parse().map_err(|_| "bad height")?));
                }
                "--screenshot" => args.screenshot = Some(value("--screenshot")?.into()),
                "--screenshot-delay" => {
                    args.screenshot_delay_ms =
                        value("--screenshot-delay")?.parse().map_err(|_| "bad delay")?
                }
                "--login" => {
                    let url = value("--login")?;
                    let user = it.next().ok_or("--login needs <URL> <USER>")?;
                    args.login = Some((url, user));
                }
                "--route" => args.route = Some(value("--route")?),
                "--autoplay" => args.autoplay = true,
                "--ephemeral" => args.ephemeral = true,
                "--onboarding" => args.onboarding = true,
                "-h" | "--help" => {
                    println!("{USAGE}");
                    std::process::exit(0);
                }
                "-V" | "--version" => {
                    println!("listen {}", env!("CARGO_PKG_VERSION"));
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument: {other}\n\n{USAGE}")),
            }
        }
        Ok(args)
    }
}

impl Default for Args {
    fn default() -> Self {
        Self::parse(std::iter::empty()).expect("no arguments parse")
    }
}

#[cfg(test)]
mod usage_tests {
    /// Every mode `main.rs` dispatches is in `--help` (the internal `--analysis-worker` aside).
    #[test]
    fn usage_lists_every_dispatched_mode() {
        let main = include_str!("main.rs");
        for part in main.split("Some(\"--").skip(1) {
            let mode = format!("--{}", part.split('"').next().unwrap_or(""));
            if mode != "--analysis-worker" {
                assert!(
                    super::USAGE.contains(&mode),
                    "{mode} is dispatched in main.rs but missing from USAGE"
                );
            }
        }
    }

    /// `--help` names every page `--route` accepts (`parse_route`).
    #[test]
    fn usage_lists_every_route() {
        let app = include_str!("app.rs");
        let body = app.split("pub fn parse_route").nth(1).expect("parse_route in app.rs");
        let body = body.split("_ => None").next().unwrap_or_default();
        let start = super::USAGE.find("--route").expect("--route in USAGE");
        let help = &super::USAGE[start..start + super::USAGE[start..].find("\n  --").unwrap_or(0)];
        let words: Vec<&str> = help.split(|c: char| !c.is_ascii_alphanumeric()).collect();
        for page in body.split('"').skip(1).step_by(2) {
            assert!(super::app::parse_route(page).is_some(), "{page} is no route");
            assert!(words.contains(&page), "--route {page} works but is missing from USAGE");
        }
    }
}

#[cfg(test)]
mod doc_tests {
    /// The crate table of the architecture page names every crate under `crates/`.
    #[test]
    fn architecture_page_lists_every_crate() {
        let page = include_str!("../../docs/book/src/development/architecture.md");
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates");
        for entry in std::fs::read_dir(crates).expect("crates/") {
            let entry = entry.expect("a directory entry");
            if entry.path().is_dir() {
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(page.contains(&format!("| `{name}` |")), "{name} is missing from architecture.md");
            }
        }
    }
}
