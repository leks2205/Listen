//! Cover-art cache: decoded handles in memory, original bytes on disk
//! (`~/.cache/Listen/covers`). Fetches are deduplicated. Only bytes that decode as an image are cached,
//! written atomically; a cached file that is not an image counts as a miss.

mod gate;

pub use gate::Turn;
use iced::widget::image::Handle;
use listen_core::model::{ImageRef, ServerId};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Why there is no cover.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NoCover {
    /// The source has none.
    None,
    /// The server could not be asked or was too busy: worth another try.
    Later,
}

/// A cover that could not be fetched is asked for again after this, when it is on the screen. It waits longer
/// with every further failure, up to [`LONGEST_WAIT`].
const AGAIN_AFTER: Duration = Duration::from_secs(30);
const LONGEST_WAIT: Duration = Duration::from_secs(120);
/// How often to look for covers to ask for again ([`Images::again`]).
pub const LOOK_AGAIN: Duration = Duration::from_secs(5);
/// How long the server may take for one cover.
const PATIENCE: Duration = Duration::from_secs(30);
/// How often a busy server is asked for one cover in a row.
const TRIES: usize = 4;

/// Cache key `{server}/{image id or url}@{size}`; never the credential-bearing URL.
pub type Key = String;

pub fn key(server: &str, image: &ImageRef, size: u32) -> Key {
    let id = match image {
        ImageRef::Id(id) => id.as_str(),
        ImageRef::Url(url) => url.as_str(),
    };
    format!("{server}/{id}@{size}")
}

/// The server a cover comes from.
fn host(key: &str) -> &str {
    let Some((server, image)) = key.split_once('/') else { return key };
    match image.find("://") {
        Some(at) => image.split_at(at + 3).1.split('/').next().unwrap_or(image),
        None => server,
    }
}

/// A cover that could not be fetched.
struct Missed {
    server: ServerId,
    image: ImageRef,
    /// Not asked for before this.
    until: Instant,
    /// How long it waits this time, counted from `since`.
    wait: Duration,
    since: Instant,
    /// It has been asked for because its server was back, and failed all the same.
    hopeless: bool,
    /// The turn in which a page last wanted to show it.
    shown: Cell<u64>,
}

#[derive(Default)]
pub struct Images {
    handles: HashMap<Key, Handle>,
    /// Pre-blurred small versions for header backgrounds.
    blurred: HashMap<Key, Handle>,
    blur_pending: HashSet<Key>,
    /// Tiny blurred covers shown instead of explicit ones.
    explicit: HashMap<Key, Handle>,
    explicit_pending: HashSet<Key>,
    /// What is being fetched, with its turn at the server.
    pending: HashMap<Key, Turn>,
    /// The turn of what is asked for now.
    turn: u64,
    /// The turn the windows show.
    on_screen: Cell<u64>,
    /// Without a cover, for good.
    none: HashSet<Key>,
    /// Without a cover for now.
    missed: HashMap<Key, Missed>,
    /// Servers that gave no answer the last time, and until when they are left alone.
    away: HashMap<String, Instant>,
    /// Header backgrounds that failed: made as soon as the cover is there.
    blur_failed: HashSet<Key>,
    dir: Option<PathBuf>,
    /// Decoded ThumbHash previews of covers that loaded before.
    previews: HashMap<Key, Handle>,
    /// Width / height of the loaded covers.
    ratios: HashMap<Key, f32>,
}

impl Images {
    pub fn new(cache_dir: Option<PathBuf>) -> Self {
        Self { dir: cache_dir.map(|d| d.join("covers")), ..Default::default() }
    }

    pub fn get(&self, key: &str) -> Option<&Handle> {
        let cover = self.handles.get(key);
        if cover.is_none() {
            self.wanted(key);
        }
        cover
    }

    /// A page wants to show this cover and does not have it.
    fn wanted(&self, key: &str) {
        if let Some(missed) = self.missed.get(key) {
            missed.shown.set(self.turn);
        }
    }

    /// The windows are about to be drawn: what they ask for is what is on the screen.
    pub fn drawing(&self) {
        self.on_screen.set(self.turn);
    }

    /// Marks `key` as requested; returns false if it is cached, in flight or failed.
    pub fn should_fetch(&mut self, key: &str) -> bool {
        let waits = self.missed.get(key).is_some_and(|m| Instant::now() < m.until);
        if self.handles.contains_key(key) || self.none.contains(key) || waits {
            return false;
        }
        if let Some(turn) = self.pending.get(key) {
            // Shown again while it waits.
            turn.store(self.turn, Ordering::Relaxed);
            return false;
        }
        self.pending.insert(key.to_string(), Turn::new(self.turn.into()));
        true
    }

    /// The turn of a cover [`Images::should_fetch`] has just noted.
    pub fn turn(&self, key: &str) -> Turn {
        self.pending.get(key).cloned().unwrap_or_default()
    }

    /// What is asked for from now on comes before everything that waits.
    pub fn next_turn(&mut self) {
        self.turn += 1;
    }

    /// The cover could not be fetched this time.
    pub fn later(&mut self, key: Key, server: ServerId, image: ImageRef) {
        self.pending.remove(&key);
        let now = Instant::now();
        self.away.insert(host(&key).to_string(), now + AGAIN_AFTER);
        let before = self.missed.get(&key);
        let wait = before.map_or(AGAIN_AFTER, |m| (m.wait * 2).min(LONGEST_WAIT));
        let shown = Cell::new(before.map_or(0, |m| m.shown.get()));
        let hopeless = before.is_some_and(|m| m.hopeless);
        let missed = Missed { server, image, until: now + wait, wait, since: now, hopeless, shown };
        self.missed.insert(key, missed);
    }

    /// Whether [`Images::again`] may have something to ask for.
    pub fn any_missed(&self) -> bool {
        !self.missed.is_empty()
    }

    /// The time to wait is over.
    #[cfg(test)]
    pub(crate) fn hurry(&mut self) {
        let now = Instant::now();
        self.missed.values_mut().for_each(|m| m.until = now);
        self.away.values_mut().for_each(|until| *until = now);
    }

    /// The covers on the screen to ask for again now. A server that gave no answer is asked for one of them;
    /// the others follow when it is back.
    pub fn again(&mut self, now: Instant) -> Vec<(ServerId, ImageRef)> {
        let screen = self.on_screen.get();
        let mut due: Vec<_> = self
            .missed
            .iter()
            .filter(|(key, m)| m.shown.get() >= screen && m.until <= now && !self.pending.contains_key(*key))
            .collect();
        due.sort_by_key(|(_, m)| m.until);
        let away = &mut self.away;
        due.retain(|(key, _)| match away.get_mut(host(key)) {
            Some(until) if *until > now => false,
            Some(until) => {
                *until = now + AGAIN_AFTER;
                true
            }
            None => true,
        });
        due.into_iter().map(|(_, m)| (m.server.clone(), m.image.clone())).collect()
    }

    /// Returns whether its server had been away until now.
    pub fn loaded(&mut self, key: Key, bytes: Option<Arc<Vec<u8>>>) -> bool {
        self.pending.remove(&key);
        self.missed.remove(&key);
        let back = self.away.remove(host(&key)).is_some();
        if back {
            // All it could not send may be asked for now; what fails even then waits its 30 s, or it would be
            // asked for with every cover that arrives.
            for (_, missed) in self.missed.iter_mut().filter(|(k, _)| host(k) == host(&key)) {
                let soonest = if missed.hopeless { missed.since + AGAIN_AFTER } else { missed.since };
                missed.until = missed.until.min(soonest);
                missed.hopeless = true;
            }
        }
        // Bytes that are no image would stay a blank cover for good: they count as failed.
        match bytes.and_then(|b| Some((aspect_ratio(&b)?, b))) {
            Some((r, bytes)) => {
                self.ratios.insert(key.clone(), r);
                self.handles.insert(key, Handle::from_bytes(bytes.as_ref().clone()));
            }
            None => {
                self.none.insert(key);
            }
        }
        back
    }

    /// Width / height of a loaded cover.
    pub fn ratio(&self, key: &str) -> Option<f32> {
        self.ratios.get(key).copied()
    }

    /// The ThumbHash preview of a cover (see [`Images::prime_preview`]).
    pub fn preview(&self, key: &str) -> Option<&Handle> {
        self.previews.get(key)
    }

    /// Loads the ThumbHash saved next to the cached cover, for a preview while the image loads.
    pub fn prime_preview(&mut self, key: &str) {
        if self.previews.contains_key(key) {
            return;
        }
        let Some(path) = self.disk_path(key).map(|p| thumbhash_path(&p)) else { return };
        if let Ok(hash) = std::fs::read(path)
            && let Some(handle) = preview_handle(&hash)
        {
            self.previews.insert(key.to_string(), handle);
        }
    }

    pub fn blurred(&self, key: &str) -> Option<&Handle> {
        self.blurred.get(key)
    }

    /// Marks a blur job as started; false if done or already running.
    pub fn should_blur(&mut self, key: &str) -> bool {
        !self.blurred.contains_key(key) && self.blur_pending.insert(key.to_string())
    }

    pub fn blur_loaded(&mut self, key: Key, handle: Option<Handle>) {
        self.blur_pending.remove(&key);
        match handle {
            Some(h) => {
                self.blurred.insert(key, h);
            }
            None => {
                self.blur_failed.insert(key);
            }
        }
    }

    /// Whether the header background `key` failed and may be made now.
    pub fn blur_again(&mut self, key: &str) -> bool {
        self.blur_failed.remove(key) && self.should_blur(key)
    }

    /// Forgets one cover, also on the disk: it was replaced and is fetched again under the same key.
    pub fn forget(&mut self, key: &str) {
        self.handles.remove(key);
        self.blurred.remove(key);
        self.explicit.remove(key);
        self.ratios.remove(key);
        self.previews.remove(key);
        self.pending.remove(key);
        self.none.remove(key);
        self.missed.remove(key);
        if let Some(path) = self.disk_path(key) {
            let _ = std::fs::remove_file(thumbhash_path(&path));
            let _ = std::fs::remove_file(path);
        }
    }

    /// Forgets every decoded cover and every failed lookup (the disk cache stays).
    pub fn clear_memory(&mut self) {
        self.handles.clear();
        self.blurred.clear();
        self.explicit.clear();
        self.ratios.clear();
        self.previews.clear();
        self.blur_pending.clear();
        self.explicit_pending.clear();
        self.pending.clear();
        self.none.clear();
        self.missed.clear();
        self.away.clear();
        self.blur_failed.clear();
    }

    pub fn clear_blurred(&mut self) {
        self.blurred.clear();
        self.blur_failed.clear();
        self.blur_pending.clear();
    }

    /// The blurred stand-in of a cover (explicit songs), once made.
    pub fn explicit(&self, key: &str) -> Option<&Handle> {
        let cover = self.explicit.get(key);
        if cover.is_none() {
            self.wanted(key);
        }
        cover
    }

    pub fn should_blur_explicit(&mut self, key: &str) -> bool {
        !self.explicit.contains_key(key) && self.explicit_pending.insert(key.to_string())
    }

    pub fn explicit_loaded(&mut self, key: Key, handle: Option<Handle>) {
        self.explicit_pending.remove(&key);
        if let Some(h) = handle {
            self.explicit.insert(key, h);
        }
    }

    /// Bytes of the covers held in memory (for jobs started after the fact).
    pub fn cached_bytes(&self) -> Vec<(Key, Vec<u8>)> {
        self.handles
            .iter()
            .filter_map(|(k, h)| match h {
                Handle::Bytes(_, b) => Some((k.clone(), b.to_vec())),
                _ => None,
            })
            .collect()
    }

    pub fn disk_path(&self, key: &str) -> Option<PathBuf> {
        self.dir.as_ref().map(|d| d.join(format!("{:016x}", fnv1a(key.as_bytes()))))
    }
}

/// Fetches bytes from the disk cache or the network (and fills the disk cache). `None` when the source
/// gives no image: an error page served with HTTP 200 is neither returned nor cached. For what the page shows
/// large; a list uses [`fetch_in_turn`].
pub async fn fetch(http: reqwest::Client, url: String, disk: Option<PathBuf>) -> Option<Arc<Vec<u8>>> {
    fetch_in_turn(http, url, disk, Turn::new(u64::MAX.into())).await.ok()
}

/// [`fetch`], in its turn at the server and with the reason when there is no cover.
pub async fn fetch_in_turn(
    http: reqwest::Client,
    url: String,
    disk: Option<PathBuf>,
    turn: Turn,
) -> Result<Arc<Vec<u8>>, NoCover> {
    let bytes = fetch_bytes(http, url, disk.clone(), &turn).await?;
    if let Some(path) = disk {
        // After the first load, remember a ThumbHash for the next time.
        let for_hash = bytes.clone();
        let _ = tokio::task::spawn_blocking(move || save_thumbhash(&path, &for_hash)).await;
    }
    Ok(bytes)
}

/// Asks the server of `url` for a cover, a few times when it is too busy.
async fn download(http: &reqwest::Client, url: &str, turn: &Turn) -> Result<Vec<u8>, NoCover> {
    let gate = gate::gate(url);
    for _ in 0..TRIES {
        let _pass = gate.enter(turn).await;
        let failed = |e: reqwest::Error| {
            tracing::debug!("cover fetch failed: {}", e.without_url());
            NoCover::Later
        };
        let answer = http.get(url).timeout(PATIENCE).send().await.map_err(failed)?;
        match answer.status().as_u16() {
            200..300 => {
                gate.answered();
                return Ok(answer.bytes().await.map_err(failed)?.to_vec());
            }
            429 | 502..=504 => {
                let after = answer.headers().get(reqwest::header::RETRY_AFTER);
                let secs = after.and_then(|v| v.to_str().ok()?.trim().parse().ok());
                gate.refused(secs.map(Duration::from_secs));
            }
            status => {
                tracing::debug!("cover fetch failed: HTTP {status}");
                return Err(NoCover::None);
            }
        }
    }
    tracing::debug!("cover fetch failed: the server is too busy");
    Err(NoCover::Later)
}

async fn fetch_bytes(
    http: reqwest::Client,
    url: String,
    disk: Option<PathBuf>,
    turn: &Turn,
) -> Result<Arc<Vec<u8>>, NoCover> {
    if let Some(path) = &disk
        && let Ok(bytes) = tokio::fs::read(path).await
    {
        if aspect_ratio(&bytes).is_some() {
            return Ok(Arc::new(bytes));
        }
        // Not an image (e.g. an error page an older version cached): a miss, fetched again below.
        let _ = tokio::fs::remove_file(path).await;
        let _ = tokio::fs::remove_file(thumbhash_path(path)).await;
    }
    let bytes = if url.starts_with("file://") {
        let cover = tokio::task::spawn_blocking(move || listen_local::load_cover(&url)).await;
        cover.ok().flatten().ok_or(NoCover::None)?
    } else {
        download(&http, &url, turn).await?
    };
    let (bytes, decodes) = tokio::task::spawn_blocking(move || {
        let ok = image::load_from_memory(&bytes).is_ok();
        (bytes, ok)
    })
    .await
    .map_err(|_| NoCover::Later)?;
    if !decodes {
        tracing::debug!("cover fetch returned no decodable image");
        return Err(NoCover::None);
    }
    if let Some(path) = disk {
        store(&path, &bytes).await;
    }
    Ok(Arc::new(bytes))
}

/// Writes a cover into the disk cache atomically (`listen_core::files::write_atomic`), so a quit
/// mid-write never leaves a cut-off file at `path` that later starts would take for the cover.
async fn store(path: &std::path::Path, bytes: &[u8]) {
    let (path, bytes) = (path.to_path_buf(), bytes.to_vec());
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        listen_core::files::write_atomic(&path, &bytes)
    })
    .await;
}

/// A small, heavily blurred version of a cover, like Feishin's `filter: blur(<n>rem)` header art.
pub fn blur(bytes: &[u8], sigma: f32) -> Option<Handle> {
    let img = image::load_from_memory(bytes).ok()?;
    // 4:1 centre crop to match the header strip, drawn with `Fill` (`Cover` overflows its bounds).
    let (w, h) = (img.width(), img.height());
    let crop_h = (w / 4).clamp(1, h);
    let small = img.crop_imm(0, (h - crop_h) / 2, w, crop_h).resize_exact(
        192,
        48,
        image::imageops::FilterType::Triangle,
    );
    let blurred = image::imageops::blur(&small.to_rgba8(), sigma.max(0.5));
    let (w, h) = blurred.dimensions();
    Some(Handle::from_rgba(w, h, blurred.into_raw()))
}

/// A small, heavily blurred square version of a cover (for explicit songs).
pub fn blur_cover(bytes: &[u8]) -> Option<Handle> {
    let img = image::load_from_memory(bytes).ok()?;
    let small = img.resize_to_fill(32, 32, image::imageops::FilterType::Triangle);
    let blurred = image::imageops::blur(&small.to_rgba8(), 2.5);
    let (w, h) = blurred.dimensions();
    Some(Handle::from_rgba(w, h, blurred.into_raw()))
}

/// Width / height of an encoded image, from its header only.
pub fn aspect_ratio(bytes: &[u8]) -> Option<f32> {
    let (w, h) = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    (w > 0 && h > 0).then_some(w as f32 / h as f32)
}

/// The ThumbHash of an encoded image (about 25 bytes).
pub fn make_thumbhash(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?.thumbnail(100, 100).to_rgba8();
    let (w, h) = img.dimensions();
    Some(thumbhash::rgba_to_thumb_hash(w as usize, h as usize, img.as_raw()))
}

/// A small image decoded from a ThumbHash.
pub fn preview_handle(hash: &[u8]) -> Option<Handle> {
    let (w, h, rgba) = thumbhash::thumb_hash_to_rgba(hash).ok()?;
    Some(Handle::from_rgba(w as u32, h as u32, rgba))
}

fn thumbhash_path(cover: &std::path::Path) -> PathBuf {
    cover.with_extension("th")
}

/// Writes the ThumbHash next to the cached cover unless it is there already.
fn save_thumbhash(cover: &std::path::Path, bytes: &[u8]) {
    let path = thumbhash_path(cover);
    if path.exists() {
        return;
    }
    if let Some(hash) = make_thumbhash(bytes) {
        let _ = std::fs::write(path, hash);
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::time::Duration;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(w, h, |x, _| image::Rgba([(x * 255 / w) as u8, 40, 200, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn aspect_ratio_comes_from_the_header() {
        assert_eq!(aspect_ratio(&png(200, 100)), Some(2.0));
        assert_eq!(aspect_ratio(&png(50, 100)), Some(0.5));
        assert_eq!(aspect_ratio(b"not an image"), None);
    }

    fn run<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
    }

    /// A local cover (file:// URL, never the network) and the cache file `fetch_bytes` keeps for it.
    fn local_cover(name: &str, bytes: &[u8]) -> (PathBuf, String, PathBuf) {
        let dir = std::env::temp_dir().join(format!("listen-cover-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("cover.png");
        std::fs::write(&src, bytes).unwrap();
        let url = url::Url::from_file_path(&src).unwrap().to_string();
        (dir.clone(), url, dir.join("cache").join("0123456789abcdef"))
    }

    /// A music server for covers: how many it was asked for at once, and how often in all. It gives no
    /// answer to the first `refuses` but "too many requests".
    fn covers(refuses: usize) -> (String, Arc<[AtomicUsize; 3]>) {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/cover", server.local_addr().unwrap());
        let seen = Arc::new([0, 0, 0].map(AtomicUsize::new));
        let counts = seen.clone();
        std::thread::spawn(move || {
            for mut stream in server.incoming().flatten() {
                let seen = counts.clone();
                std::thread::spawn(move || {
                    let [now, most, asked] = &*seen;
                    let _ = stream.read(&mut [0; 4096]);
                    most.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
                    let busy = asked.fetch_add(1, SeqCst) < refuses;
                    std::thread::sleep(Duration::from_millis(5));
                    now.fetch_sub(1, SeqCst);
                    let body = if busy { Vec::new() } else { png(4, 4) };
                    let status = if busy { "429 Too Many Requests\r\nRetry-After: 1" } else { "200 OK" };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(&[head.as_bytes(), &body].concat());
                });
            }
        });
        (url, seen)
    }

    /// The covers of every playlist are asked for as soon as the list is there: 1500 at once used up the
    /// handles of Listen and made the server refuse most of them.
    #[test]
    fn covers_are_fetched_a_few_at_a_time() {
        let (url, seen) = covers(0);
        let http = reqwest::Client::new();
        let all = (0..200).map(|n| fetch(http.clone(), format!("{url}?id={n}"), None));
        let got = run(iced::futures::future::join_all(all));
        assert_eq!(got.iter().flatten().count(), 200);
        let most = seen[1].load(SeqCst);
        assert!(most <= 8, "{most} at once");
    }

    #[test]
    fn a_busy_server_is_asked_again() {
        let (url, seen) = covers(3);
        let http = reqwest::Client::new();
        let all = (0..20).map(|n| fetch(http.clone(), format!("{url}?id={n}"), None));
        let got = run(iced::futures::future::join_all(all));
        assert_eq!(got.iter().flatten().count(), 20, "every song shows its cover in the end");
        assert!(seen[2].load(SeqCst) <= 20 + 8, "it is left alone for as long as it says");
    }

    /// A server that is away for a moment has its covers all the same.
    #[test]
    fn a_cover_that_could_not_be_fetched_is_asked_for_again() {
        let http = reqwest::Client::new();
        let away = fetch_in_turn(http.clone(), "http://127.0.0.1:1/cover".into(), None, Turn::default());
        assert_eq!(run(away).err(), Some(NoCover::Later));
        let mut images = Images::default();
        assert!(images.should_fetch("k") && !images.should_fetch("k"));
        images.later("k".into(), ServerId("s".into()), ImageRef::Id("k".into()));
        assert!(!images.should_fetch("k"), "not with every row that scrolls by");
        images.missed.get_mut("k").unwrap().until = Instant::now();
        assert!(images.should_fetch("k"));
        images.loaded("k".into(), Some(Arc::new(png(4, 4))));
        assert!(images.get("k").is_some() && !images.any_missed());
    }

    /// After an outage every cover on the screen comes back by itself, while a server that stays away hears
    /// little.
    #[test]
    fn covers_on_the_screen_come_back_after_an_outage() {
        let server = ServerId("s".into());
        let image = |n: usize| match n {
            9 => ImageRef::Url("https://other.example/9.jpg".into()),
            n => ImageRef::Id(n.to_string()),
        };
        let name = |n| key("s", &image(n), 300);
        let mut images = Images::default();
        for n in 0..10 {
            assert!(images.should_fetch(&name(n)));
            images.later(name(n), server.clone(), image(n));
        }
        // Everything but 7 is on the screen; 8 was there before.
        let draw = |images: &mut Images| {
            images.next_turn();
            images.drawing();
            (0..10).filter(|n| ![7, 8].contains(n)).for_each(|n| {
                images.get(&name(n));
            });
        };
        images.get(&name(8));
        draw(&mut images);
        assert!(images.again(Instant::now()).is_empty(), "not at once");
        let mut now = Instant::now();
        let mut asked = Vec::new();
        for _ in 0..60 {
            now += LOOK_AGAIN;
            for (server, image) in images.again(now) {
                let key = key("s", &image, 300);
                images.later(key.clone(), server, image);
                // `later` counts from the real clock.
                let missed = images.missed.get_mut(&key).unwrap();
                missed.until = now + missed.wait;
                images.away.insert(host(&key).into(), now + AGAIN_AFTER);
                asked.push(key);
            }
            draw(&mut images);
        }
        let other = asked.iter().filter(|k| **k == name(9)).count();
        assert!(
            (3..=5).contains(&other),
            "a picture that never comes is asked for more and more seldom: {other}"
        );
        let rest = asked.len() - other;
        assert!((8..=10).contains(&rest), "one at a time, every 30 s for 5 minutes: {rest}");
        assert!(![7, 8].iter().any(|n| asked.contains(&name(*n))), "not what is not on the screen");
        now += LONGEST_WAIT;
        let first = images.again(now);
        assert_eq!(first.len(), 2, "one from each server: {first:?}");
        let back = first.iter().map(|(_, i)| key("s", i, 300)).find(|k| host(k) == "s").unwrap();
        assert!(images.loaded(back, Some(Arc::new(png(4, 4)))), "its server is back");
        assert_eq!(images.again(now).len(), 6, "the others follow");
        assert!(!images.loaded(name(0), None), "an answer, but no cover");
        now += LONGEST_WAIT;
        draw(&mut images);
        assert!(!images.again(now).iter().any(|(_, i)| *i == image(0)), "it has none");
    }

    /// Whoever opened the page again during the outage waited longer after it.
    #[test]
    fn covers_that_failed_often_come_as_soon_as_the_server_answers() {
        let (server, name) = (ServerId("s".into()), |n: usize| format!("s/{n}@300"));
        let mut images = Images::default();
        let fail = |images: &mut Images, n: usize| {
            images.later(name(n), server.clone(), ImageRef::Id(n.to_string()));
            images.get(&name(n));
        };
        let cover = || Some(Arc::new(png(4, 4)));
        (0..3).for_each(|_| (0..12).for_each(|n| fail(&mut images, n)));
        images.drawing();
        assert!(images.again(Instant::now()).is_empty());
        assert!(images.loaded(name(0), cover()), "the server is back");
        assert_eq!(images.again(Instant::now()).len(), 11);
        assert!(images.should_fetch(&name(11)), "or when the page is opened again");

        // One whose transfer always fails is not asked for again with every other cover that arrives.
        for n in 100..103 {
            fail(&mut images, 1);
            images.loaded(name(n), cover());
            assert!(!images.should_fetch(&name(1)));
        }
    }

    #[test]
    fn a_cached_cover_that_is_no_image_is_fetched_again() {
        let (dir, url, cached) = local_cover("corrupt", &png(8, 4));
        std::fs::create_dir_all(cached.parent().unwrap()).unwrap();
        std::fs::write(&cached, b"<html>captive portal</html>").unwrap();
        let bytes =
            run(fetch_bytes(reqwest::Client::new(), url, Some(cached.clone()), &Turn::default())).unwrap();
        assert_eq!(aspect_ratio(&bytes), Some(2.0));
        assert_eq!(std::fs::read(&cached).unwrap(), *bytes, "the cache now holds the image");
        let left: Vec<_> =
            std::fs::read_dir(cached.parent().unwrap()).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(left, [cached], "no temporary file is left behind");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn bytes_that_are_no_image_are_never_cached() {
        let (dir, url, cached) = local_cover("html", b"<html>not a cover</html>");
        assert!(
            run(fetch_bytes(reqwest::Client::new(), url, Some(cached.clone()), &Turn::default())).is_err()
        );
        assert!(!cached.exists());
        let mut images = Images::default();
        images.loaded("k".into(), Some(Arc::new(b"<html>".to_vec())));
        assert!(images.get("k").is_none() && !images.should_fetch("k"), "no image counts as failed");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn thumbhash_round_trips_to_a_small_preview() {
        let hash = make_thumbhash(&png(300, 300)).unwrap();
        assert!(hash.len() < 40, "{}", hash.len());
        assert!(preview_handle(&hash).is_some());
        assert!(preview_handle(&[1, 2]).is_none());
    }

    #[test]
    fn the_hash_is_saved_after_the_first_load_and_found_next_time() {
        let dir = std::env::temp_dir().join(format!("listen-th-{}", std::process::id()));
        let mut images = Images::new(Some(dir.clone()));
        let key = "srv/abc@300";
        let cover = images.disk_path(key).unwrap();
        std::fs::create_dir_all(cover.parent().unwrap()).unwrap();
        images.prime_preview(key);
        assert!(images.preview(key).is_none(), "nothing before the first load");
        save_thumbhash(&cover, &png(64, 64));
        assert!(cover.with_extension("th").exists());
        images.prime_preview(key);
        assert!(images.preview(key).is_some());
        std::fs::remove_dir_all(dir).ok();
    }
}
