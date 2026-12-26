//! One Listen per user: a Unix socket in `$XDG_RUNTIME_DIR` (Windows: a loopback
//! TCP port, announced in a lock file the running instance keeps open). A second
//! launch connects, hands over what it was asked to do (show the window, open a
//! route) and exits; the running instance brings its window forward and answers `ok`.
//!
//! The lock is held until the process is gone, not just until the window closes: a Listen
//! whose shutdown stalls must not let a second one start beside it. A launch that gets no
//! answer waits for the old one to finish closing (its exit watchdog ends it within seconds),
//! and ends it itself if it is still there (`take_over`).

use crate::app::Message;
use iced::Subscription;
use iced::futures::{SinkExt, Stream, channel::mpsc};
use std::io::Write;
#[cfg(windows)]
use std::net::TcpListener as Listener;
#[cfg(unix)]
use std::os::unix::net::{UnixListener as Listener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long a second launch waits for the running instance to confirm a hand-over.
const ACK_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a launch waits for an instance that does not answer to finish closing.
const STUCK_WAIT: Duration = Duration::from_secs(12);

/// What a second launch asks the running one to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Forward {
    /// Bring the window forward.
    Show,
    /// Bring the window forward and open this page (`--route`).
    Route(String),
}

impl Forward {
    fn encode(&self) -> String {
        match self {
            Forward::Show => "show\n".into(),
            Forward::Route(r) => format!("route {}\n", r.replace(['\n', '\r'], " ")),
        }
    }

    fn decode(line: &str) -> Option<Self> {
        let line = line.trim();
        if line == "show" {
            return Some(Forward::Show);
        }
        let route = line.strip_prefix("route ")?.trim();
        (!route.is_empty()).then(|| Forward::Route(route.to_string()))
    }
}

/// Outcome of [`acquire`].
#[derive(Debug)]
pub enum Instance {
    /// We are the first: keep the lock for the process's life.
    Primary(Lock),
    /// Another instance is running and was told what to do.
    Secondary,
    /// Another instance holds the lock but did not answer (it is closing or hangs).
    Stuck { pid: Option<u32> },
}

/// The listening socket; the file is removed when it drops.
#[derive(Debug)]
pub struct Lock {
    listener: Listener,
    #[cfg(unix)]
    path: PathBuf,
    /// Windows: the lock file, held open (share-read only) for the process's life.
    #[cfg(windows)]
    _file: std::fs::File,
}

#[cfg(unix)]
impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The socket (Windows: lock file) path inside `runtime_dir`.
pub fn socket_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(format!(
        "{}.{}",
        listen_core::config::APP_ID,
        if cfg!(windows) { "lock" } else { "sock" }
    ))
}

/// The file the primary writes its process id into, so a launch can end a hung one.
fn pid_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(format!("{}.pid", listen_core::config::APP_ID))
}

fn write_pid(dir: &Path) {
    let _ = std::fs::write(pid_path(dir), std::process::id().to_string());
}

fn read_pid(dir: &Path) -> Option<u32> {
    std::fs::read_to_string(pid_path(dir)).ok()?.trim().parse().ok()
}

/// `$XDG_RUNTIME_DIR`, else a private per-user directory in the temp dir. On unix that directory is only
/// used when it belongs to this user and nobody else can write into it: anyone can create
/// `/tmp/listen-<name>` first and then replace the socket inside, so a foreign one falls back to
/// `~/.cache/listen-runtime`.
pub fn runtime_dir() -> PathBuf {
    #[cfg(unix)]
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_dir()) {
        return dir;
    }
    let dir = std::env::temp_dir().join(format!("listen-{}", users_id()));
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        if !private_to_us(&dir) {
            let home = listen_core::platform::home_dir().unwrap_or_else(std::env::temp_dir);
            let own = home.join(".cache").join("listen-runtime");
            tracing::warn!("{} is not private to this user; using {}", dir.display(), own.display());
            let _ = std::fs::create_dir_all(&own);
            let _ = std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o700));
            return own;
        }
    }
    dir
}

/// Whether `dir` is a real directory owned by this process's user that no one else can write into. The
/// user id is read from a probe file created inside (std has no getuid).
#[cfg(unix)]
fn private_to_us(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let probe = dir.join(format!(".owner-probe-{}", std::process::id()));
    let ours = std::fs::write(&probe, b"").and_then(|()| std::fs::metadata(&probe)).map(|m| m.uid());
    let _ = std::fs::remove_file(&probe);
    match (ours, std::fs::symlink_metadata(dir)) {
        (Ok(uid), Ok(meta)) => meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0,
        _ => false,
    }
}

fn users_id() -> String {
    std::env::var("USER").or_else(|_| std::env::var("USERNAME")).unwrap_or_else(|_| "user".into())
}

/// Takes the lock in `dir`, or tells the instance holding it what to do.
#[cfg(windows)]
pub fn acquire(dir: &Path, forward: &Forward) -> std::io::Result<Instance> {
    use std::io::{Seek, SeekFrom};
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_READ: u32 = 1;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let path = socket_path(dir);
    for _ in 0..40 {
        // Opening for write while sharing only reads: a second instance cannot,
        // and the OS drops our hold if we crash (no stale lock).
        match std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(FILE_SHARE_READ)
            .open(&path)
        {
            Ok(mut file) => {
                let listener = Listener::bind(("127.0.0.1", 0))?;
                listener.set_nonblocking(true)?;
                let port = listener.local_addr()?.port();
                file.set_len(0)?;
                file.seek(SeekFrom::Start(0))?;
                file.write_all(port.to_string().as_bytes())?;
                file.flush()?;
                write_pid(dir);
                return Ok(Instance::Primary(Lock { listener, _file: file }));
            }
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
                let port = std::fs::read_to_string(&path).ok().and_then(|t| t.trim().parse::<u16>().ok());
                // No port yet: the holder is still starting; try again shortly.
                if let Some(port) = port
                    && let Ok(answered) = send_tcp(port, forward)
                {
                    return Ok(handed_over(dir, answered));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("could not take the single-instance lock"))
}

#[cfg(windows)]
fn send_tcp(port: u16, forward: &Forward) -> std::io::Result<bool> {
    let mut stream = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(2),
    )?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.set_read_timeout(Some(ACK_TIMEOUT))?;
    stream.write_all(forward.encode().as_bytes())?;
    Ok(answered(&mut stream))
}

/// Whether the running instance confirmed the hand-over. The kernel accepts a connection for a
/// process that no longer reads its socket, so only the answer proves it is alive.
fn answered<R: std::io::Read>(stream: &mut R) -> bool {
    let mut buf = [0u8; 8];
    let mut got = 0;
    let until = Instant::now() + ACK_TIMEOUT;
    while got < 3 && Instant::now() < until {
        match stream.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::Interrupted) => {}
            Err(_) => break,
        }
    }
    buf[..got].starts_with(b"ok")
}

/// The result of a forward: handed over, or a holder that did not answer.
fn handed_over(dir: &Path, answered: bool) -> Instance {
    if answered {
        Instance::Secondary
    } else {
        Instance::Stuck { pid: read_pid(dir).filter(|&p| p != std::process::id()) }
    }
}

/// Takes the lock in `dir`, or tells the instance holding it what to do.
#[cfg(unix)]
pub fn acquire(dir: &Path, forward: &Forward) -> std::io::Result<Instance> {
    let path = socket_path(dir);
    for _ in 0..4 {
        match Listener::bind(&path) {
            Ok(listener) => {
                listener.set_nonblocking(true)?;
                write_pid(dir);
                return Ok(Instance::Primary(Lock { listener, path }));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(e) => return Err(e),
        }
        match send(&path, forward) {
            Ok(answered) => return Ok(handed_over(dir, answered)),
            // Nobody listens: a crashed instance left the file behind.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                let _ = std::fs::remove_file(&path);
            }
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("could not take the single-instance lock"))
}

#[cfg(unix)]
fn send(path: &Path, forward: &Forward) -> std::io::Result<bool> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    stream.set_read_timeout(Some(ACK_TIMEOUT))?;
    stream.write_all(forward.encode().as_bytes())?;
    Ok(answered(&mut stream))
}

/// For a holder that did not answer: waits for it to finish closing, then ends it if it is still
/// there, and takes the lock. A healthy instance that was only slow to answer gets the hand-over
/// on one of the retries (the launch then exits as usual).
pub fn take_over(dir: &Path, forward: &Forward, pid: Option<u32>) -> std::io::Result<Instance> {
    tracing::warn!("the running Listen (pid {pid:?}) does not answer; waiting for it to finish closing");
    let mut pid = pid;
    let deadline = Instant::now() + STUCK_WAIT;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        match acquire(dir, forward)? {
            Instance::Stuck { pid: p } => pid = p.or(pid),
            other => return Ok(other),
        }
    }
    let Some(pid) = pid.filter(|&p| is_listen(p)) else {
        return Err(std::io::Error::other("another Listen holds the lock and does not answer"));
    };
    let ended = crate::shutdown::end_tree(pid);
    tracing::warn!(
        "ended the Listen that did not answer (pid {pid}, {})",
        if ended { "done" } else { "failed" }
    );
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(250));
        if let Instance::Primary(lock) = acquire(dir, forward)? {
            return Ok(Instance::Primary(lock));
        }
    }
    Err(std::io::Error::other("the Listen that did not answer could not be ended"))
}

/// Whether `pid` is a Listen process (a pid file can outlive its process, and ids are reused).
fn is_listen(pid: u32) -> bool {
    if pid == std::process::id() {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().starts_with("listen")))
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .creation_flags(listen_core::platform::CREATE_NO_WINDOW)
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).to_ascii_lowercase().contains("\"listen.exe\""))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        false
    }
}

/// What the running instance should do for this command line: `--route X` is
/// forwarded, anything else just shows the window.
pub fn forward_for(route: Option<&str>) -> Forward {
    match route {
        Some(r) if !r.is_empty() => Forward::Route(r.to_string()),
        _ => Forward::Show,
    }
}

/// Modes that never take the lock: demos, screenshots, tests and checks.
pub fn exempt(args: &crate::Args) -> bool {
    args.demo || args.ephemeral || args.screenshot.is_some() || args.login.is_some()
}

static LISTENER: Mutex<Option<Lock>> = Mutex::new(None);

/// Hands the lock to the app (its subscription listens on it).
pub fn install(lock: Lock) {
    *LISTENER.lock().unwrap_or_else(|e| e.into_inner()) = Some(lock);
}

impl Lock {
    /// Reads the pending forwards (tests).
    #[cfg(test)]
    fn accept_all(&self, mut on: impl FnMut(Forward)) {
        use std::io::Read;
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                    let mut buf = [0u8; 512];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if let Some(f) = text.lines().next().and_then(Forward::decode) {
                        let _ = stream.write_all(b"ok\n");
                        on(f);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return,
                Err(_) => return,
            }
        }
    }
}

pub fn subscription() -> Subscription<Message> {
    Subscription::run(worker)
}

#[cfg(unix)]
type AsyncListener = tokio::net::UnixListener;
#[cfg(windows)]
type AsyncListener = tokio::net::TcpListener;

impl Lock {
    /// The socket for the runtime. A copy does not take over "don't wait" on Windows, and one that waits
    /// blocks the runtime.
    fn listener(&self) -> std::io::Result<AsyncListener> {
        let copy = self.listener.try_clone()?;
        copy.set_nonblocking(true)?;
        AsyncListener::from_std(copy)
    }
}

/// Answers the launches that hand something over; `leaving`: hears that this Listen is on its way out.
async fn serve(listener: AsyncListener, leaving: fn() -> bool, mut out: mpsc::Sender<Message>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    while let Ok((mut stream, _)) = listener.accept().await {
        let mut buf = vec![0u8; 512];
        let read = tokio::time::timeout(Duration::from_millis(500), stream.read(&mut buf)).await;
        let Ok(Ok(n)) = read else { continue };
        if leaving() {
            continue; // no answer: that launch waits for the end and starts
        }
        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
        if let Some(f) = text.lines().next().and_then(Forward::decode) {
            let _ = tokio::time::timeout(Duration::from_millis(500), stream.write_all(b"ok\n")).await;
            let _ = out.send(Message::SingleInstance(f)).await;
        }
    }
}

fn worker() -> impl Stream<Item = Message> {
    iced::stream::channel(8, async move |out: mpsc::Sender<Message>| {
        // The lock itself stays in `LISTENER` for the life of the process: dropped with this
        // subscription it would be released while a stalled shutdown keeps the process alive.
        let listener = LISTENER.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|l| l.listener());
        if let Some(Ok(listener)) = listener {
            serve(listener, crate::shutdown::leaving, out).await;
        }
        std::future::pending::<()>().await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::futures::StreamExt;

    #[cfg(unix)]
    #[test]
    fn a_runtime_dir_others_can_write_into_is_not_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("listen-private-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(private_to_us(&d));
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(!private_to_us(&d));
        std::fs::remove_dir_all(d).ok();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("listen-si-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn drain(lock: &Lock) -> Vec<Forward> {
        let mut got = Vec::new();
        // The connection may still be in flight: on a loaded machine (the whole suite in parallel)
        // the launching thread can take well over half a second to connect. Up to 5 s; it stops at
        // the first forward.
        for _ in 0..200 {
            lock.accept_all(|f| got.push(f));
            if !got.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        got
    }

    #[test]
    fn second_lock_forwards_and_does_not_take_over() {
        let dir = temp_dir("two");
        let Instance::Primary(first) = acquire(&dir, &Forward::Show).unwrap() else {
            panic!("first is primary")
        };
        let launch = |f: Forward| {
            let dir = dir.clone();
            std::thread::spawn(move || acquire(&dir, &f).unwrap())
        };
        let second = launch(Forward::Route("settings".into()));
        assert_eq!(drain(&first), vec![Forward::Route("settings".into())]);
        assert!(matches!(second.join().unwrap(), Instance::Secondary));
        let third = launch(Forward::Show);
        assert_eq!(drain(&first), vec![Forward::Show]);
        assert!(matches!(third.join().unwrap(), Instance::Secondary));
        drop(first);
        // Released: the next launch is primary again.
        assert!(matches!(acquire(&dir, &Forward::Show).unwrap(), Instance::Primary(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn stale_socket_file_is_taken_over() {
        let dir = temp_dir("stale");
        // A crashed instance: the socket file exists, nobody listens.
        let listener = Listener::bind(socket_path(&dir)).unwrap();
        drop(listener);
        assert!(socket_path(&dir).exists());
        assert!(matches!(acquire(&dir, &Forward::Show).unwrap(), Instance::Primary(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_holder_that_does_not_answer_is_stuck_not_handed_over() {
        let dir = temp_dir("stuck");
        // Nobody drains `first`: like a Listen whose shutdown stalls with the socket still open.
        let Instance::Primary(first) = acquire(&dir, &Forward::Show).unwrap() else {
            panic!("first is primary")
        };
        let started = Instant::now();
        let second = acquire(&dir, &Forward::Show).unwrap();
        assert!(matches!(second, Instance::Stuck { .. }), "{second:?}");
        assert!(started.elapsed() >= ACK_TIMEOUT);
        // Our own pid is never reported as the one to end.
        assert!(matches!(second, Instance::Stuck { pid: None }));
        drop(first);
        assert!(matches!(acquire(&dir, &Forward::Show).unwrap(), Instance::Primary(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Quitting takes a moment: a launch in that time waits for the end and starts, instead of handing
    /// over to a Listen that is about to be gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listen_that_leaves_takes_nothing_over() {
        let dir = temp_dir("leaving");
        let Instance::Primary(first) = acquire(&dir, &Forward::Show).unwrap() else {
            panic!("first is primary")
        };
        for leaving in [false, true] {
            let listener = first.listener().unwrap();
            let (out, mut got) = mpsc::channel(8);
            let running = tokio::spawn(serve(listener, if leaving { || true } else { || false }, out));
            let (d, started) = (dir.clone(), Instant::now());
            let second = tokio::task::spawn_blocking(move || acquire(&d, &Forward::Show).unwrap());
            let second = second.await.unwrap();
            assert_eq!(matches!(second, Instance::Stuck { .. }), leaving, "{second:?}");
            let heard =
                tokio::time::timeout(Duration::from_millis(if leaving { 100 } else { 5000 }), got.next());
            assert_eq!(heard.await.is_ok(), !leaving);
            assert!(started.elapsed() < ACK_TIMEOUT, "it learns at once");
            running.abort();
            let _ = running.await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows hands out a copy of the socket that waits: the second look for a launch then held up the
    /// first one's message and the app's timers for good.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_socket_never_blocks_the_runtime() {
        let dir = temp_dir("blocking");
        let Instance::Primary(first) = acquire(&dir, &Forward::Show).unwrap() else {
            panic!("first is primary")
        };
        first.listener.set_nonblocking(false).unwrap();
        let listener = first.listener().unwrap();
        // Elsewhere both share the setting.
        let copy = listener.into_std().unwrap();
        let (done, accepted) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(copy.accept().map(|_| ()).map_err(|e| e.kind())));
        assert_eq!(
            accepted.recv_timeout(Duration::from_secs(5)),
            Ok(Err(std::io::ErrorKind::WouldBlock)),
            "waits for a launch"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forward_round_trip() {
        for f in [Forward::Show, Forward::Route("albums".into())] {
            assert_eq!(Forward::decode(&f.encode()), Some(f));
        }
        assert_eq!(Forward::decode("route "), None);
        assert_eq!(Forward::decode("nonsense"), None);
        assert_eq!(forward_for(None), Forward::Show);
        assert_eq!(forward_for(Some("tracks")), Forward::Route("tracks".into()));
    }

    #[test]
    fn modes_without_a_lock() {
        let demo = crate::Args { demo: true, ..Default::default() };
        assert!(exempt(&demo));
        assert!(!exempt(&crate::Args::default()));
    }
}
