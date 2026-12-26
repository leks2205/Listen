//! Log files for diagnosing problems (e.g. a track that doesn't play):
//! `listen.log` from the app and `mpv.log` from the player, in the data
//! directory's `logs/` (`~/.local/share/listen/logs` on Linux). The previous
//! run is kept as `*.log.1`. Cookies and the logins in stream URLs are never logged: mpv does not write its
//! files itself, its messages go through [`PlayerLog`].

use crate::app::advanced::redact_text;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tracing_subscriber::{EnvFilter, Layer, fmt, prelude::*};

/// Every workspace crate that logs, with what `listen.log` records of it at the "Debug" log level (at
/// "Info" all of them record info). A crate missing here only reaches the file with warnings: a new
/// crate must be added (`every_workspace_crate_reaches_the_log_file` checks it). The chatty per-request
/// or per-song crates stay at info even at "Debug".
const CRATES: &[(&str, &str)] = &[
    ("listen", "debug"),
    ("listen_analysis", "info"),
    ("listen_core", "debug"),
    ("listen_dj", "debug"),
    ("listen_dlna", "debug"),
    ("listen_jellyfin", "info"),
    ("listen_lastfm", "debug"),
    ("listen_local", "info"),
    ("listen_lyrics", "info"),
    ("listen_mix", "debug"),
    ("listen_offline", "debug"),
    ("listen_player", "debug"),
    ("listen_rip", "debug"),
    ("listen_source", "debug"),
    ("listen_subsonic", "info"),
    ("listen_visualizer", "info"),
    ("listen_ytmusic", "debug"),
];

fn directives(debug: bool) -> String {
    let crates = CRATES.iter().map(|(name, level)| format!("{name}={}", if debug { level } else { &"info" }));
    std::iter::once("warn".to_string()).chain(crates).collect::<Vec<_>>().join(",")
}

/// Detail written to `listen.log` (the terminal keeps `RUST_LOG` / info).
static FILE_FILTER: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| directives(true));

/// What "Info" writes to `listen.log`.
static FILE_FILTER_INFO: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| directives(false));

type FileHandle = tracing_subscriber::reload::Handle<EnvFilter, tracing_subscriber::Registry>;

static FILE_LEVEL: std::sync::OnceLock<FileHandle> = std::sync::OnceLock::new();

/// The filter directives `listen.log` uses at `level`.
pub fn file_filter(level: listen_core::settings::LogLevel) -> &'static str {
    match level {
        listen_core::settings::LogLevel::Info => FILE_FILTER_INFO.as_str(),
        listen_core::settings::LogLevel::Debug => FILE_FILTER.as_str(),
    }
}

/// Changes how much `listen.log` records, effective immediately.
pub fn set_level(level: listen_core::settings::LogLevel) {
    if let Some(handle) = FILE_LEVEL.get() {
        let _ = handle.reload(EnvFilter::new(file_filter(level)));
    }
}

pub fn dir() -> Option<PathBuf> {
    listen_core::config::Paths::discover().ok().map(|p| p.log_dir())
}

pub fn mpv_log() -> Option<PathBuf> {
    dir().map(|d| d.join(MPV_LOGS[0]))
}

/// The log of the mpv that shows music videos.
pub fn video_mpv_log() -> Option<PathBuf> {
    dir().map(|d| d.join(MPV_LOGS[1]))
}

const MPV_LOGS: [&str; 2] = ["mpv.log", "video-mpv.log"];

/// What an mpv says, without the logins in stream addresses and readable by its owner only.
pub struct PlayerLog {
    file: std::fs::File,
    began: std::time::Instant,
}

impl PlayerLog {
    /// Adds to the file at `path`.
    pub fn open(path: &Path) -> Option<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok()?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let mut file = opts.open(path).inspect_err(|e| tracing::warn!("{}: {e}", path.display())).ok()?;
        if file.metadata().is_ok_and(|m| m.len() == 0) {
            let _ = file.write_all(HEAD.as_bytes());
        }
        Some(Self { file, began: std::time::Instant::now() })
    }

    pub fn line(&mut self, line: &str) {
        let line = format!("[{:>8.3}]{}\n", self.began.elapsed().as_secs_f64(), redact_text(line));
        let _ = self.file.write_all(line.as_bytes());
    }
}

/// The first line of a [`PlayerLog`].
const HEAD: &str = "What mpv says, without logins\n";
/// An old log of more bytes than this is not worth the minute it takes to read.
const LONGEST_OLD_LOG: u64 = 4_000_000;

/// Up to 0.49 mpv wrote its logs itself, with the logins of the servers: takes those out of an old log, or
/// deletes a very long one.
fn redact_file(path: &Path) {
    let Ok(mut file) = std::fs::File::open(path) else { return };
    let mut head = [0; HEAD.len()];
    if file.read_exact(&mut head).is_ok() && head == *HEAD.as_bytes() {
        return;
    }
    if file.metadata().is_ok_and(|m| m.len() > LONGEST_OLD_LOG) {
        tracing::info!("{} of an older version is deleted", path.display());
        let _ = std::fs::remove_file(path);
        return;
    }
    let Ok(old) = std::fs::read(path) else { return };
    let new = redact_text(&String::from_utf8_lossy(&old));
    if new.as_bytes() != old
        && let Err(e) = listen_core::files::write_atomic_private(path, new.as_bytes())
    {
        tracing::warn!("{} is deleted, its addresses could not be taken out: {e}", path.display());
        let _ = std::fs::remove_file(path);
    }
}

/// Keeps the previous run's log as `<name>.1`.
fn rotate(path: &Path) {
    if path.exists() {
        let _ = std::fs::rename(path, previous(path));
    }
}

fn previous(path: &Path) -> PathBuf {
    let mut old = path.as_os_str().to_owned();
    old.push(".1");
    old.into()
}

/// Writes every panic into the log: a crash of Listen, or a background task that ended without a word.
fn log_panics() {
    let then = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        let place = panic.location().map(ToString::to_string).unwrap_or_default();
        let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
        let why = redact_text(panic.payload_as_str().unwrap_or("unknown"));
        tracing::error!("panic at {place} in thread {thread}: {why}");
        then(panic);
    }));
}

/// Sets up logging to the terminal and to `listen.log`. `running`: this start owns the logs; without
/// the single-instance lock (a demo, a screenshot) it only adds to the file, which another Listen may use.
pub fn init(running: bool) {
    let terminal = fmt::layer().with_filter(
        EnvFilter::try_from_default_env().unwrap_or_else(|_| "listen=info,listen_core=info,warn".into()),
    );
    let file = dir().and_then(|dir| {
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join("listen.log");
        if running {
            rotate(&path);
            let mpv = MPV_LOGS.map(|name| dir.join(name));
            mpv.iter().for_each(|log| rotate(log));
            // Not waited for: a long session leaves a long log.
            std::thread::spawn(move || mpv.iter().for_each(|log| redact_file(&previous(log))));
        }
        std::fs::OpenOptions::new().create(true).append(true).open(&path).ok()
    });
    let (filter, handle) = tracing_subscriber::reload::Layer::new(EnvFilter::new(FILE_FILTER.as_str()));
    let _ = FILE_LEVEL.set(handle);
    let file_layer =
        file.map(|f| fmt::layer().with_ansi(false).with_writer(Mutex::new(f)).with_filter(filter));
    tracing_subscriber::registry().with(file_layer).with(terminal).init();
    log_panics();
    if let Some(dir) = dir() {
        tracing::info!("Listen {} — logs in {}", env!("CARGO_PKG_VERSION"), dir.display());
    }
}

/// The player's log at `path` says what failed, without the login of the address, for its owner only.
#[cfg(test)]
pub(crate) fn assert_log_without_secrets(path: &Path, address: &str) {
    let text = std::fs::read_to_string(path).unwrap();
    for secret in ["SECRET", "SALT", "alex", "198.51.100.7"] {
        assert!(!text.contains(secret), "{secret}: {text}");
    }
    for said in ["Connection refused", "Failed to open", address] {
        assert!(text.contains(said), "{said}: {text}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    std::fs::remove_file(path).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Without a console (Windows) the reason of a crash was gone, and that of a background task was nowhere.
    #[test]
    fn a_panic_is_in_the_log() {
        #[derive(Clone, Default)]
        struct Lines(std::sync::Arc<Mutex<Vec<u8>>>);
        impl Write for Lines {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().write(buf)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        log_panics();
        let lines = Lines::default();
        let writer = lines.clone();
        let log = tracing_subscriber::fmt().with_ansi(false).with_writer(move || writer.clone()).finish();
        tracing::subscriber::with_default(log, || {
            let _ = std::panic::catch_unwind(|| panic!("no song at http://x/stream?t=SECRET"));
        });
        let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
        for said in ["ERROR", "no song at http://x/stream?t=***", "logging.rs:", "a_panic_is_in_the_log"] {
            assert!(text.contains(said), "{said}: {text}");
        }
    }

    /// The log an older version left is cleaned at the start; what it says otherwise stays.
    #[test]
    fn an_old_player_log_loses_the_logins() {
        let dir = std::env::temp_dir().join(format!("listen-old-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (log, clean) = (dir.join("mpv.log"), dir.join("clean.log"));
        let said = "tcp: Connection refused\nFailed to open http://127.0.0.1:1/rest/stream?u=alex&t=SECRET&s=SALT.\n";
        std::fs::write(&log, said).unwrap();
        rotate(&log);
        assert!(!log.exists());
        redact_file(&previous(&log));
        assert_log_without_secrets(&previous(&log), "http://127.0.0.1:1/rest/stream?u=***");
        std::fs::write(&clean, "[   0.1][v][cplayer] caf\u{e9}\n").unwrap();
        redact_file(&clean);
        assert_eq!(std::fs::read_to_string(&clean).unwrap(), "[   0.1][v][cplayer] caf\u{e9}\n");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Two old logs of 86 MB kept a processor busy for a minute.
    #[test]
    fn only_logs_of_older_versions_are_worked_on() {
        let dir = std::env::temp_dir().join(format!("listen-long-log-{}", std::process::id()));
        let (old, new) = (dir.join("mpv.log.1"), dir.join("video-mpv.log.1"));
        PlayerLog::open(&new).unwrap().line("a");
        PlayerLog::open(&new).unwrap().line("b");
        for path in [&old, &new] {
            let file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
            for _ in 0..5 {
                (&file).write_all("[   0.1][v][cplayer] nothing\n".repeat(40_000).as_bytes()).unwrap();
            }
        }
        let size = std::fs::metadata(&new).unwrap().len();
        let began = std::time::Instant::now();
        redact_file(&old);
        redact_file(&new);
        assert!(began.elapsed() < std::time::Duration::from_secs(1), "{:?}", began.elapsed());
        assert!(!old.exists());
        assert_eq!(std::fs::metadata(&new).unwrap().len(), size, "a log of this version is kept");
        assert_eq!(std::fs::read_to_string(&new).unwrap().matches(HEAD).count(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn every_workspace_crate_reaches_the_log_file() {
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates");
        for entry in std::fs::read_dir(crates).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().replace('-', "_");
            if name.starts_with("listen_") {
                assert!(CRATES.iter().any(|(c, _)| *c == name), "{name} is missing from logging::CRATES");
            }
        }
        assert!(file_filter(listen_core::settings::LogLevel::Debug).contains("listen_rip=debug"));
        assert!(!file_filter(listen_core::settings::LogLevel::Info).contains("=debug"));
    }
}
