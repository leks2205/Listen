//! A child `mpv` process controlled through its JSON IPC socket
//! (<https://mpv.io/manual/stable/#json-ipc>), the same approach Feishin uses.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, Command};
use tokio::sync::{Mutex, mpsc, oneshot};

#[derive(Debug, thiserror::Error)]
pub enum MpvError {
    #[cfg(not(windows))]
    #[error("could not start mpv ({0}); is the `mpv` package installed?")]
    Spawn(std::io::Error),
    // Windows has no package manager the user relies on: Listen installs mpv itself.
    #[cfg(windows)]
    #[error("could not start mpv ({0}); install it under Settings → Advanced → Helper programs")]
    Spawn(std::io::Error),
    #[error("could not connect to mpv's IPC socket: {0}")]
    Connect(std::io::Error),
    #[error("mpv IPC error: {0}")]
    Io(#[from] std::io::Error),
    #[error("mpv command failed: {0}")]
    Command(String),
    #[error("mpv exited")]
    Closed,
}

/// Raw events from mpv (property changes and player events).
#[derive(Debug, Clone, PartialEq)]
pub enum MpvEvent {
    Property {
        name: String,
        value: Value,
    },
    /// `end-file` with its reason (`eof`, `stop`, `quit`, `error`, `redirect`).
    EndFile {
        reason: String,
        error: Option<String>,
        playlist_entry_id: Option<i64>,
    },
    StartFile {
        playlist_entry_id: Option<i64>,
    },
    FileLoaded,
    /// `playback-restart`: a load or seek finished; audio runs (or is ready, when paused).
    PlaybackRestart,
    Idle,
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct MpvOptions {
    /// Path or name of the mpv binary.
    pub binary: PathBuf,
    /// Extra `--key=value` arguments (Feishin's "mpv extra parameters").
    pub extra_args: Vec<String>,
    /// Use `--ao=null` (tests, headless CI).
    pub null_audio: bool,
    /// mpv's own detailed log (`--log-file`). It holds the stream addresses with their logins as they are:
    /// use `log` for a file that stays on the user's disk.
    pub log_file: Option<PathBuf>,
    /// Gets what mpv says, line by line (`[level][module] text`), for diagnosing failed streams. The lines
    /// carry stream addresses with their logins.
    pub log: Option<mpsc::UnboundedSender<String>>,
    /// Name of the audio stream (PipeWire node); the visualizer looks for `Listen`.
    pub client_name: String,
    /// mpv `--audio-buffer` in seconds (mpv's default is 0.2). Decks that must line up use the same value so
    /// their output and unpause latencies match.
    pub audio_buffer: Option<f64>,
    /// Decode video (off by default: Listen's decks are audio only).
    pub video: bool,
}

impl Default for MpvOptions {
    fn default() -> Self {
        Self {
            binary: "mpv".into(),
            extra_args: Vec::new(),
            null_audio: false,
            log_file: None,
            log: None,
            client_name: "Listen".into(),
            audio_buffer: None,
            video: false,
        }
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, MpvError>>>>>;

/// The commands an inert handle got ([`Mpv::recording`]).
#[doc(hidden)]
pub type Recorded = Arc<std::sync::Mutex<Vec<Value>>>;

/// The playlist mpv would have after the commands an inert handle got: the position of the entry that plays
/// and the addresses. A test notes mpv's own move to the next entry as `["playlist-next"]`.
#[doc(hidden)]
pub fn recorded_playlist(commands: &[Value]) -> (usize, Vec<String>) {
    let (mut pos, mut list) = (0, Vec::new());
    for c in commands {
        let name = c[0].as_str().or_else(|| c["name"].as_str());
        let arg = |at: usize, key: &str| c[at].as_str().or_else(|| c[key].as_str()).map(String::from);
        match name {
            Some("loadfile") => {
                if arg(2, "flags").as_deref() == Some("replace") {
                    (pos, list) = (0, Vec::new());
                }
                list.extend(arg(1, "url"));
            }
            Some("playlist-remove") => {
                let at = c[1].as_u64().unwrap_or(0) as usize;
                if at < list.len() {
                    list.remove(at);
                    pos -= usize::from(at < pos);
                }
            }
            Some("playlist-next") => pos += 1,
            Some("stop") => (pos, list) = (0, Vec::new()),
            _ => {}
        }
    }
    (pos, list)
}

/// Handle to a running mpv. Dropping it kills the process.
pub struct Mpv {
    /// `None` for an inert handle (tests): no process, every command fails.
    child: Option<Child>,
    /// Tests: what an inert handle was told; it answers every command then.
    recorded: Option<Recorded>,
    writer: Arc<Mutex<Box<dyn tokio::io::AsyncWrite + Send + Unpin>>>,
    pending: Pending,
    next_id: AtomicU64,
    /// The IPC socket file, removed when the handle is dropped.
    socket: Option<PathBuf>,
}

/// Properties observed right after start-up.
pub const OBSERVED: &[&str] = &[
    "time-pos",
    "duration",
    "file-size",
    "pause",
    "playlist-pos",
    "idle-active",
    "volume",
    "mute",
    "audio-codec-name",
    "metadata",
];

/// Read buffer of mpv's stream layer (default 128 KiB). A FLAC file without a seek table is seeked by a
/// binary search whose probes land a few hundred KiB apart; with the small buffer every probe is a new
/// HTTPS request (0.2–2 s each on a remote server, 4–7 probes per seek: 1.5–2.7 s of silence after a
/// seek into the not yet buffered part of a 24-bit Navidrome file). 2 MiB keeps the late, close probes
/// inside the buffer: 2–3 requests instead of 5, about a second faster. A partial network read still
/// returns at once, so playback does not wait for the buffer to fill.
const STREAM_BUFFER_ARG: &str = "--stream-buffer-size=2MiB";

impl Mpv {
    pub async fn spawn(opts: &MpvOptions) -> Result<(Self, mpsc::UnboundedReceiver<MpvEvent>), MpvError> {
        #[cfg(unix)]
        {
            // Once per start, and before the first player plays.
            static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !DONE.swap(true, Ordering::Relaxed) {
                end_leftover_players(&socket_dir()).await;
            }
        }
        let socket = ipc_path();
        let mut args = vec![
            "--idle=yes".to_string(),
            "--no-config".into(),
            "--load-scripts=no".into(),
            "--audio-display=no".into(),
            "--terminal=no".into(),
            // Names the PipeWire/Pulse stream so the visualizer can capture exactly this app.
            format!("--audio-client-name={}", opts.client_name),
            "--prefetch-playlist=yes".into(),
            // Listen resolves streams itself; mpv's yt-dlp hook would only retry failed URLs slowly.
            "--ytdl=no".into(),
            "--network-timeout=10".into(),
            // Not `reconnect_streamed`: it takes the end of every answer without a length for a broken connection
            // and asks again from the first byte, hundreds of times a second when little or nothing comes.
            "--stream-lavf-o=reconnect=1,reconnect_delay_max=5".into(),
            STREAM_BUFFER_ARG.into(),
            format!("--input-ipc-server={}", socket.display()),
        ];
        args.push(if opts.video { "--vid=auto" } else { "--no-video" }.into());
        // Windows mpv registers its own media session (SMTC) with the stream's file
        // name; Discord and the volume flyout then show "mpv" instead of Listen's.
        if cfg!(windows) {
            args.push("--media-controls=no".into());
        }
        if opts.null_audio {
            args.push("--ao=null".into());
        }
        if let Some(buffer) = opts.audio_buffer {
            args.push(format!("--audio-buffer={buffer}"));
        }
        if let Some(log) = &opts.log_file {
            args.push(format!("--log-file={}", log.display()));
        }
        if cfg!(windows) && !opts.video {
            args.extend(windows_audio_defaults(&opts.extra_args));
        }
        args.extend(opts.extra_args.iter().cloned());

        let mut cmd = Command::new(&opts.binary);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Piped only because it is drained below: an unread pipe fills up and blocks mpv.
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(MpvError::Spawn)?;
        #[cfg(windows)]
        job::end_with_this_process(&child);

        let (stderr_tail, stderr_closed) = drain_stderr(child.stderr.take().expect("stderr is piped"));
        let (reader, writer) = match connect(&socket, &mut child).await {
            Ok(io) => io,
            Err(MpvError::Connect(e)) => {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    // mpv is gone, so its stderr ends too: wait for the last lines.
                    let _ = tokio::time::timeout(Duration::from_secs(1), stderr_closed).await;
                }
                let said = lock_tail(&stderr_tail).iter().cloned().collect::<Vec<_>>().join(" | ");
                let e =
                    if said.is_empty() { e } else { std::io::Error::other(format!("{e}; mpv said: {said}")) };
                return Err(MpvError::Connect(e));
            }
            Err(e) => return Err(e),
        };
        let pending: Pending = Arc::default();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        tokio::spawn(read_loop(reader, pending.clone(), events_tx, opts.log.clone()));

        let mpv = Self {
            child: Some(child),
            recorded: None,
            writer: Arc::new(Mutex::new(writer)),
            pending,
            next_id: AtomicU64::new(1),
            socket: Some(socket),
        };
        if let Some(log) = &opts.log {
            for version in ["mpv-version", "ffmpeg-version"] {
                if let Ok(Value::String(v)) = mpv.get_property(version).await {
                    let _ = log.send(format!("[v][cplayer] {version}: {v}"));
                }
            }
            mpv.command(json!(["request_log_messages", LOG_LEVEL])).await?;
        }
        for (i, name) in OBSERVED.iter().enumerate() {
            mpv.command(json!(["observe_property", i + 1, name])).await?;
        }
        Ok((mpv, events_rx))
    }

    /// A handle without a process: lets app tests put "running" decks in
    /// place without mpv. Every command fails with [`MpvError::Closed`].
    #[doc(hidden)]
    pub fn inert() -> Self {
        Self {
            child: None,
            recorded: None,
            writer: Arc::new(Mutex::new(Box::new(tokio::io::sink()))),
            pending: Pending::default(),
            next_id: AtomicU64::new(1),
            socket: None,
        }
    }

    /// [`Mpv::inert`], but every command succeeds and is written down, and the playlist is answered.
    #[doc(hidden)]
    pub fn recording() -> (Self, Recorded) {
        let recorded = Recorded::default();
        let mut mpv = Self::inert();
        mpv.recorded = Some(recorded.clone());
        (mpv, recorded)
    }

    /// Whether mpv would have nothing loaded after the commands written down.
    pub(crate) fn recorded_idle(&self) -> Option<bool> {
        let recorded = self.recorded.as_ref()?.lock().expect("recorded commands");
        Some(recorded_playlist(&recorded).1.is_empty())
    }

    /// Sends a command array and waits for mpv's reply.
    pub async fn command(&self, command: Value) -> Result<Value, MpvError> {
        if let Some(recorded) = &self.recorded {
            let mut recorded = recorded.lock().expect("recorded commands");
            let (pos, list) = recorded_playlist(&recorded);
            let answer = match command[1].as_str() {
                Some("playlist-pos") => json!(pos),
                Some("playlist-count") => json!(list.len()),
                _ => Value::Null,
            };
            recorded.push(command);
            return Ok(answer);
        }
        if self.child.is_none() {
            return Err(MpvError::Closed);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let mut line =
            serde_json::to_vec(&json!({ "command": command, "request_id": id })).expect("json serializes");
        line.push(b'\n');
        {
            let mut w = self.writer.lock().await;
            w.write_all(&line).await?;
            w.flush().await?;
        }
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(MpvError::Closed),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(MpvError::Command("timed out".into()))
            }
        }
    }

    pub async fn set_property(&self, name: &str, value: Value) -> Result<(), MpvError> {
        self.command(json!(["set_property", name, value])).await.map(|_| ())
    }

    pub async fn get_property(&self, name: &str) -> Result<Value, MpvError> {
        self.command(json!(["get_property", name])).await
    }

    /// `loadfile` in `replace` or `append` mode; `options` become per-file options.
    pub async fn loadfile(
        &self,
        url: &str,
        append: bool,
        options: &[(String, String)],
    ) -> Result<(), MpvError> {
        let mode = if append { "append" } else { "replace" };
        let cmd = if options.is_empty() {
            json!(["loadfile", url, mode])
        } else {
            let opts: serde_json::Map<String, Value> =
                options.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect();
            // Named arguments, so it works whether or not mpv knows the `index`
            // parameter (added in 0.38; 0.37 rejects it as "invalid parameter").
            json!({ "name": "loadfile", "url": url, "flags": mode, "options": opts })
        };
        self.command(cmd).await.map(|_| ())
    }

    /// Whether the process is still alive.
    pub fn is_running(&mut self) -> bool {
        self.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    pub async fn quit(mut self) {
        let _ = self.command(json!(["quit"])).await;
        if let Some(child) = self.child.as_mut() {
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        // mpv is killed with the handle and does not get to remove its socket.
        if let Some(socket) = &self.socket {
            let _ = std::fs::remove_file(socket);
        }
    }
}

/// Arguments that keep the audio-only mpv from opening a video window or output
/// on Windows; the ones the user's extra arguments already carry are left out.
fn windows_audio_defaults(extra: &[String]) -> Vec<String> {
    let has = |key: &str| {
        extra.iter().any(|a| {
            let a = a.trim().trim_start_matches('-');
            a == key || a.strip_prefix(key).is_some_and(|rest| rest.starts_with('='))
        })
    };
    let mut out = Vec::new();
    if !has("no-video") && !has("video") && !has("vid") {
        out.push("--no-video".to_string());
    }
    if !has("force-window") {
        out.push("--force-window=no".into());
    }
    if !has("vo") {
        out.push("--vo=null".into());
    }
    out
}

/// `CREATE_NO_WINDOW`: spawned helpers must not flash a console window on Windows.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(unix)]
fn socket_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

/// The process id in `listen-mpv-<pid>-<n>.sock`.
#[cfg(unix)]
fn socket_pid(name: &str) -> Option<u32> {
    name.strip_prefix("listen-mpv-")?.strip_suffix(".sock")?.split('-').next()?.parse().ok()
}

/// Ends the players of a Listen that is gone (crashed or killed: they would play on with no window to stop
/// them) and deletes its sockets. Only a player that answers on the socket of a process that no longer runs
/// and that was started with the same home and folders as this one: never an mpv of the user's own, nor one
/// of another running Listen. (Windows ends them itself, see `job`.)
#[cfg(unix)]
async fn end_leftover_players(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(socket_pid) else { continue };
        if pid == std::process::id() || std::path::Path::new(&format!("/proc/{pid}")).exists() {
            continue;
        }
        if let Ok(mut player) = tokio::net::UnixStream::connect(entry.path()).await
            && let Ok(Some(player_pid)) = player.peer_cred().map(|c| c.pid())
        {
            let environ = |of: &str| std::fs::read(format!("/proc/{of}/environ")).unwrap_or_default();
            if !same_profile(&environ(&player_pid.to_string()), &environ("self")) {
                continue;
            }
            tracing::info!("ending mpv {player_pid}, left over from a Listen that is gone ({pid})");
            let ended = async {
                player.write_all(b"{\"command\":[\"quit\"]}\n").await?;
                // Its end closes the connection: the audio device is free then.
                tokio::io::copy(&mut player, &mut tokio::io::sink()).await
            };
            let _ = tokio::time::timeout(Duration::from_secs(1), ended).await;
        }
        let _ = std::fs::remove_file(entry.path());
    }
}

/// Whether two `/proc/<pid>/environ` belong to the same user's Listen folders.
#[cfg(unix)]
fn same_profile(a: &[u8], b: &[u8]) -> bool {
    let folders = |environ: &[u8]| {
        ["HOME=", "XDG_CONFIG_HOME=", "XDG_DATA_HOME="].map(|key| {
            environ.split(|b| *b == 0).find_map(|var| var.strip_prefix(key.as_bytes())).map(<[u8]>::to_vec)
        })
    };
    // An unreadable environment (another user's process) is empty.
    !a.is_empty() && folders(a) == folders(b)
}

/// Windows does not end a process with the one that started it. The players go into a job that ends them when
/// its last handle closes, and Windows closes that however Listen ends: quit, crash or Task Manager. Only the
/// players: a relaunched Listen and the installer are started by Listen too and must outlive it.
#[cfg(windows)]
mod job {
    use std::io::{Error, Result};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::sync::OnceLock;
    use tokio::process::Child;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    pub(super) fn end_with_this_process(child: &Child) {
        static JOB: OnceLock<Option<OwnedHandle>> = OnceLock::new();
        let job = JOB.get_or_init(|| {
            create().inspect_err(|e| tracing::warn!("mpv may outlive a crash of Listen: {e}")).ok()
        });
        if let Some(job) = job
            && let Err(e) = assign(job, child)
        {
            tracing::warn!("mpv may outlive a crash of Listen: {e}");
        }
    }

    /// The handle is not inherited, so this process holds the only one.
    fn create() -> Result<OwnedHandle> {
        // SAFETY: plain Win32 calls; the handle is checked before it is owned, `info` is the struct this
        // information class takes, with its size.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(Error::last_os_error());
            }
            let job = OwnedHandle::from_raw_handle(job);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            );
            if set == 0 { Err(Error::last_os_error()) } else { Ok(job) }
        }
    }

    fn assign(job: &OwnedHandle, child: &Child) -> Result<()> {
        // Already ended: nothing to tie.
        let Some(process) = child.raw_handle() else { return Ok(()) };
        // SAFETY: both handles are open while they are borrowed.
        let done = unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) };
        if done == 0 { Err(Error::last_os_error()) } else { Ok(()) }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Closing the job is what Windows does when Listen ends, however it ends.
        #[tokio::test]
        async fn a_player_ends_with_the_job() {
            let mut child = tokio::process::Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let job = create().unwrap();
            assign(&job, &child).unwrap();
            assert!(child.try_wait().unwrap().is_none());
            drop(job);
            let ended = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
            assert!(ended.is_ok(), "the player outlived its job");
        }
    }
}

fn ipc_path() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    #[cfg(unix)]
    {
        socket_dir().join(format!("listen-mpv-{}-{n}.sock", std::process::id()))
    }
    #[cfg(windows)]
    {
        PathBuf::from(format!(r"\\.\pipe\listen-mpv-{}-{n}", std::process::id()))
    }
}

type Reader = Box<dyn tokio::io::AsyncRead + Send + Unpin>;
type Writer = Box<dyn tokio::io::AsyncWrite + Send + Unpin>;

/// The last lines mpv (or a library it loaded) wrote to stderr; they explain a failed start.
type StderrTail = Arc<std::sync::Mutex<std::collections::VecDeque<String>>>;

/// Lines kept in a [`StderrTail`], and the most characters kept of each.
const STDERR_TAIL_LINES: usize = 5;
const STDERR_LINE_CHARS: usize = 200;

fn lock_tail(tail: &StderrTail) -> std::sync::MutexGuard<'_, std::collections::VecDeque<String>> {
    tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Reads mpv's stderr until it closes, logging each line; the receiver ends with it. It must be read:
/// `--terminal=no` keeps mpv's own messages off it, but user extra parameters can turn them back on and audio
/// libraries (ALSA, PipeWire) write there regardless, and a full pipe blocks the writing thread inside mpv.
fn drain_stderr(stderr: ChildStderr) -> (StderrTail, oneshot::Receiver<()>) {
    let tail = StderrTail::default();
    let keep = tail.clone();
    let (closed, wait) = oneshot::channel::<()>();
    #[cfg(not(windows))]
    tokio::spawn(async move {
        let _closed = closed;
        let mut reader = BufReader::new(stderr);
        let mut buf = Vec::new();
        while matches!(reader.read_until(b'\n', &mut buf).await, Ok(n) if n > 0) {
            keep_line(&keep, &mut buf);
        }
    });
    // Not in the runtime: tokio reads a Windows pipe on a blocking thread, and a runtime that ends waits for
    // those. mpv says nothing until it is ended, which happens after that, so Listen hung on every quit.
    #[cfg(windows)]
    match stderr.into_owned_handle() {
        Ok(pipe) => {
            let started = std::thread::Builder::new().name("mpv-stderr".into()).spawn(move || {
                use std::io::BufRead;
                let _closed = closed;
                let mut reader = std::io::BufReader::new(std::fs::File::from(pipe));
                let mut buf = Vec::new();
                while matches!(reader.read_until(b'\n', &mut buf), Ok(n) if n > 0) {
                    keep_line(&keep, &mut buf);
                }
            });
            if let Err(e) = started {
                tracing::warn!("mpv's messages are not read: {e}");
            }
        }
        Err(e) => tracing::warn!("mpv's messages are not read: {e}"),
    }
    (tail, wait)
}

/// Logs the line in `buf`, keeps it in the tail and empties `buf`.
fn keep_line(tail: &StderrTail, buf: &mut Vec<u8>) {
    let line: String = String::from_utf8_lossy(buf).trim_end().chars().take(STDERR_LINE_CHARS).collect();
    buf.clear();
    if line.is_empty() {
        return;
    }
    tracing::debug!("mpv stderr: {line}");
    let mut tail = lock_tail(tail);
    if tail.len() == STDERR_TAIL_LINES {
        tail.pop_front();
    }
    tail.push_back(line);
}

/// mpv creates the socket asynchronously after start; retry for a while, but give up at once when
/// the process is gone (bad extra parameter, wrong binary): its socket will never appear.
async fn connect(path: &std::path::Path, child: &mut Child) -> Result<(Reader, Writer), MpvError> {
    let mut last_err = None;
    // Up to 15 s while mpv runs: a cold start on a busy machine can take a while.
    for _ in 0..300 {
        #[cfg(unix)]
        match tokio::net::UnixStream::connect(path).await {
            Ok(stream) => {
                let (r, w) = stream.into_split();
                return Ok((Box::new(r), Box::new(w)));
            }
            Err(e) => last_err = Some(e),
        }
        #[cfg(windows)]
        match tokio::net::windows::named_pipe::ClientOptions::new().open(path) {
            Ok(pipe) => {
                let (r, w) = tokio::io::split(pipe);
                return Ok((Box::new(r), Box::new(w)));
            }
            Err(e) => last_err = Some(e),
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(MpvError::Connect(std::io::Error::other(format!(
                "mpv exited at start ({status}); check the mpv path and extra parameters"
            ))));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(MpvError::Connect(last_err.unwrap_or_else(|| std::io::Error::other("timeout"))))
}

async fn read_loop(
    reader: Reader,
    pending: Pending,
    events: mpsc::UnboundedSender<MpvEvent>,
    log: Option<mpsc::UnboundedSender<String>>,
) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        // Bytes, not `lines()`: one non-UTF-8 line (a tag) must not end the loop.
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            tracing::warn!("unparseable mpv message: {line}");
            continue;
        };
        if let Some(id) = msg.get("request_id").and_then(Value::as_u64) {
            if let Some(tx) = pending.lock().await.remove(&id) {
                let result = match msg["error"].as_str() {
                    Some("success") => Ok(msg["data"].clone()),
                    Some(err) => Err(MpvError::Command(err.to_string())),
                    None => Ok(Value::Null),
                };
                let _ = tx.send(result);
            }
            continue;
        }
        if let Some(log) = &log
            && let Some(line) = log_line(&msg)
        {
            let _ = log.send(line);
            continue;
        }
        if let Some(event) = parse_event(&msg)
            && events.send(event).is_err()
        {
            break;
        }
    }
    // Wake everyone still waiting.
    for (_, tx) in pending.lock().await.drain() {
        let _ = tx.send(Err(MpvError::Closed));
    }
    let _ = events.send(MpvEvent::Shutdown);
}

/// For `request_log_messages`: says what mpv opens and why that fails, a few dozen lines per file and none
/// while it only plays on.
pub const LOG_LEVEL: &str = "v";

/// The line of a `log-message` event, as mpv writes it into a log file: `[level][module] text`.
pub fn log_line(msg: &Value) -> Option<String> {
    if msg.get("event")? != "log-message" {
        return None;
    }
    let level = msg["level"].as_str()?.get(..1)?;
    Some(format!("[{level}][{}] {}", msg["prefix"].as_str()?, msg["text"].as_str()?.trim_end()))
}

pub fn parse_event(msg: &Value) -> Option<MpvEvent> {
    let entry = || msg.get("playlist_entry_id").and_then(Value::as_i64);
    Some(match msg.get("event")?.as_str()? {
        "property-change" => MpvEvent::Property {
            name: msg["name"].as_str()?.to_string(),
            value: msg.get("data").cloned().unwrap_or(Value::Null),
        },
        "end-file" => MpvEvent::EndFile {
            reason: msg["reason"].as_str().unwrap_or("unknown").to_string(),
            error: msg["file_error"].as_str().map(String::from),
            playlist_entry_id: entry(),
        },
        "start-file" => MpvEvent::StartFile { playlist_entry_id: entry() },
        "file-loaded" => MpvEvent::FileLoaded,
        "playback-restart" => MpvEvent::PlaybackRestart,
        "idle" => MpvEvent::Idle,
        "shutdown" => MpvEvent::Shutdown,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn socket_names_carry_the_pid() {
        assert_eq!(socket_pid("listen-mpv-1234-7.sock"), Some(1234));
        assert_eq!(socket_pid("other.sock"), None);
    }

    /// The players of a dead Listen are told to quit; one of a running process is left alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_players_of_a_dead_listen_are_ended() {
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        let dead = gone.id();
        gone.wait().unwrap();
        let dir = std::env::temp_dir().join(format!("listen-player-leftover-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |pid: u32, n: u32| dir.join(format!("listen-mpv-{pid}-{n}.sock"));
        // This process plays the player: it answers on the socket like mpv.
        let leftover = tokio::net::UnixListener::bind(path(dead, 0)).unwrap();
        let running = tokio::net::UnixListener::bind(path(1, 0)).unwrap();
        std::fs::write(path(dead, 1), "").unwrap();
        let heard = tokio::spawn(async move {
            let (player, _) = leftover.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(player).read_line(&mut line).await.unwrap();
            line
        });
        end_leftover_players(&dir).await;
        let line = tokio::time::timeout(Duration::from_secs(2), heard).await.expect("left alone").unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), json!({"command": ["quit"]}));
        assert!(!path(dead, 0).exists() && !path(dead, 1).exists(), "stale sockets go");
        assert!(path(1, 0).exists());
        let touched = tokio::time::timeout(Duration::from_millis(100), running.accept()).await;
        assert!(touched.is_err(), "a running Listen's player was contacted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_profile_is_its_home_and_folders() {
        let me = b"PATH=/bin\0HOME=/home/a\0XDG_CONFIG_HOME=/x\0";
        assert!(same_profile(b"HOME=/home/a\0XDG_CONFIG_HOME=/x\0LANG=C\0", me));
        assert!(!same_profile(b"HOME=/home/a\0", me));
        assert!(!same_profile(b"HOME=/home/b\0XDG_CONFIG_HOME=/x\0", me));
        assert!(!same_profile(b"", b""), "unreadable is not the same");
    }

    /// mpv must accept the buffer option (a typo would make every start fail); skipped without mpv.
    #[test]
    fn mpv_accepts_the_stream_buffer_option() {
        let binary = std::env::var_os("LISTEN_MPV").unwrap_or_else(|| "mpv".into());
        let Ok(out) =
            std::process::Command::new(binary).args(["--no-config", STREAM_BUFFER_ARG, "--version"]).output()
        else {
            return;
        };
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn windows_defaults_skip_what_the_user_set() {
        let none = windows_audio_defaults(&[]);
        assert_eq!(none, ["--no-video", "--force-window=no", "--vo=null"]);
        let user = ["--vo=gpu".to_string(), "force-window=yes".to_string()];
        assert_eq!(windows_audio_defaults(&user), ["--no-video"]);
        let all = ["--no-video".into(), "--force-window=no".into(), "--vo=null".into()];
        assert!(windows_audio_defaults(&all).is_empty());
    }

    /// `false` ignores its arguments and exits 1: a start-up failure must not wait for the socket.
    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_fails_fast_when_mpv_exits_at_start() {
        let opts = MpvOptions { binary: "false".into(), null_audio: true, ..Default::default() };
        let started = std::time::Instant::now();
        let err = Mpv::spawn(&opts).await.err().expect("no mpv runs");
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
        assert!(matches!(&err, MpvError::Connect(_)), "{err:?}");
        assert!(err.to_string().contains("exited at start"), "{err}");
        // The same for a real mpv refusing an unknown extra parameter (skipped without mpv).
        let opts = MpvOptions { extra_args: vec!["--no-such-option-here".into()], ..opts };
        let opts =
            MpvOptions { binary: std::env::var_os("LISTEN_MPV").map_or("mpv".into(), Into::into), ..opts };
        let started = std::time::Instant::now();
        match Mpv::spawn(&opts).await {
            Err(MpvError::Spawn(_)) => {}
            Err(e) => {
                assert!(e.to_string().contains("exited at start"), "{e}");
                assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
            }
            Ok(_) => panic!("mpv accepted an unknown option"),
        }
    }

    /// A stand-in "mpv" that writes `stderr` (shell) and exits 3, instead of opening its socket.
    #[cfg(unix)]
    async fn spawn_script(name: &str, stderr: &str) -> MpvError {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("listen-player-{}-{name}.sh", std::process::id()));
        std::fs::write(&path, format!("#!/bin/sh\n{stderr}\nexit 3\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let opts = MpvOptions { binary: path.clone(), null_audio: true, ..Default::default() };
        let mut tries = 0;
        let err = loop {
            match Mpv::spawn(&opts).await {
                // "Text file busy": another test's fork still held the script open for writing.
                Err(MpvError::Spawn(e)) if e.raw_os_error() == Some(26) && tries < 20 => tries += 1,
                Err(e) => break e,
                Ok(_) => panic!("the script opened no socket"),
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let _ = std::fs::remove_file(&path);
        err
    }

    /// Quitting drops the runtime first and the players after it.
    #[cfg(windows)]
    #[test]
    fn a_silent_player_does_not_hold_up_quitting() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (_player, tail) = runtime.block_on(async {
            let mut player = Command::new("ping")
                .args(["-n", "30", "127.0.0.1"])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let tail = drain_stderr(player.stderr.take().unwrap());
            tokio::time::sleep(Duration::from_millis(300)).await;
            (player, tail)
        });
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(runtime);
            let _ = done.send(());
        });
        assert!(wait.recv_timeout(Duration::from_secs(5)).is_ok(), "the runtime waits for the player");
        drop(tail);
    }

    /// 256 KiB on stderr is four times the pipe buffer: the script only gets to exit when it is read.
    #[cfg(unix)]
    #[tokio::test]
    async fn mpv_stderr_is_drained() {
        let started = std::time::Instant::now();
        let err =
            spawn_script("drain", "yes 'ALSA lib: device gone' | head -c 262144 >&2\necho 'last words' >&2")
                .await;
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}: {err}", started.elapsed());
        let msg = err.to_string();
        assert!(msg.contains("exited at start") && msg.ends_with("last words"), "{msg}");
        assert!(msg.len() < 2000, "only the last lines are quoted: {} chars", msg.len());
    }

    #[tokio::test]
    async fn reader_survives_invalid_utf8_and_split_lines() {
        let (mut tx, rx) = tokio::io::duplex(64);
        let (events, mut out) = mpsc::unbounded_channel();
        tokio::spawn(read_loop(Box::new(rx), Pending::default(), events, None));
        tx.write_all(b"{\"event\":\"idle\"}\r\n{\"event\":\"x\",\"t\":\"\xff\"}\n{\"even").await.unwrap();
        tx.write_all(b"t\":\"file-loaded\"}\n").await.unwrap();
        drop(tx);
        assert_eq!(out.recv().await, Some(MpvEvent::Idle));
        assert_eq!(out.recv().await, Some(MpvEvent::FileLoaded));
        assert_eq!(out.recv().await, Some(MpvEvent::Shutdown));
    }

    #[test]
    fn parses_events() {
        let e = parse_event(&json!({"event": "property-change", "id": 1, "name": "time-pos", "data": 1.5}));
        assert_eq!(e, Some(MpvEvent::Property { name: "time-pos".into(), value: json!(1.5) }));
        let e = parse_event(&json!({"event": "end-file", "reason": "eof", "playlist_entry_id": 3}));
        assert_eq!(
            e,
            Some(MpvEvent::EndFile { reason: "eof".into(), error: None, playlist_entry_id: Some(3) })
        );
        assert_eq!(parse_event(&json!({"event": "playback-restart"})), Some(MpvEvent::PlaybackRestart));
        assert_eq!(parse_event(&json!({"event": "audio-reconfig"})), None);
        assert_eq!(parse_event(&json!({"request_id": 1})), None);
    }
}
