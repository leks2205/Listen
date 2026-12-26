//! Listen's own files: saved so that a crash, a full disk or a killed process never leaves a half-written
//! one, and read so that a damaged one is never replaced unseen.
//!
//! Every save of a whole file goes through [`write_atomic`] (or [`write_atomic_private`] for secrets)
//! instead of a hand-written "write a temp file, rename it" (`source_rules.rs` in the app checks). A file
//! that is not made again by itself is read with [`load`] or [`load_json`].

use std::fmt::Display;
use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Reads the file at `path`. A missing one is the default. One that cannot be read, or holds something else
/// than `parse` knows (damage, a slip in a hand edit, a value of a newer version), is the default as well, but
/// it is set aside first ([`set_aside`]): the next save would replace it.
pub fn load<T: Default, E: Display>(path: &Path, parse: impl FnOnce(&[u8]) -> Result<T, E>) -> T {
    let why = match read(path) {
        Ok(bytes) => match parse(&bytes) {
            Ok(value) => return value,
            Err(e) => e.to_string(),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => return T::default(),
        Err(e) => e.to_string(),
    };
    set_aside(path, &why);
    T::default()
}

/// [`load`] for a JSON file.
pub fn load_json<T: Default + serde::de::DeserializeOwned>(path: &Path) -> T {
    load(path, |bytes| serde_json::from_slice(bytes))
}

/// Reads a file. Another program can hold it for a moment (a backup, a virus scanner on Windows): a few tries.
pub fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    patiently(|| std::fs::read(path))
}

fn patiently<T>(mut attempt: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    for _ in 0..4 {
        match attempt() {
            Err(e) if e.kind() != ErrorKind::NotFound => std::thread::sleep(Duration::from_millis(50)),
            done => return done,
        }
    }
    attempt()
}

/// Files that could neither be read nor set aside: a save must not replace them.
static UNREAD: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn unread() -> MutexGuard<'static, Vec<PathBuf>> {
    UNREAD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Renames a file that could not be used to `<name>.unreadable-<unix time>`. False when that fails, too; then
/// [`write_atomic`] and [`remove`] leave it alone for as long as it does.
pub fn set_aside(path: &Path, why: &dyn Display) -> bool {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let mut aside = path.as_os_str().to_owned();
    aside.push(format!(".unreadable-{secs}"));
    let moved = std::fs::rename(path, &aside);
    let mut unread = unread();
    let known = unread.extract_if(.., |p| p == path).count() > 0;
    match moved {
        Ok(()) => {
            tracing::error!("{}: {why}; kept as {}", path.display(), Path::new(&aside).display());
            true
        }
        // Somebody else took it away.
        Err(e) if e.kind() == ErrorKind::NotFound => true,
        Err(e) => {
            // Said once, not at every save.
            if !known {
                tracing::error!(
                    "{}: {why}; it could not be set aside ({e}), so it is not saved until that works",
                    path.display()
                );
            }
            unread.push(path.to_path_buf());
            false
        }
    }
}

/// Whether the file at `path` may be replaced: not while its content is unknown and cannot be kept.
fn replaceable(path: &Path) -> std::io::Result<()> {
    let known = !unread().iter().any(|p| p == path);
    if known || set_aside(path, &"was not read") {
        return Ok(());
    }
    Err(Error::other(format!("{} could not be read and is kept", path.display())))
}

/// Deletes one of Listen's own files, unless [`load`] could neither read it nor set it aside.
pub fn remove(path: &Path) -> std::io::Result<()> {
    replaceable(path)?;
    std::fs::remove_file(path)
}

/// Replaces the file at `path` with `bytes` atomically: the bytes go to a temporary file next to it
/// (the full file name plus `.tmp-<process id>-<counter>`), are flushed to disk, and the temporary
/// file is renamed over `path`.
///
/// Contract:
/// - readers see the old content or the new one, never a mix; a crash leaves the old file (and at
///   worst a stray temporary file);
/// - the rename is atomic because the temporary file lies in the same folder, so on the same
///   filesystem; the folder must exist (create it first where the caller may write there first);
/// - every call gets its own temporary file, so two threads or processes saving the same `path`
///   never write into each other's file: the last rename wins with a whole file;
/// - when a step fails, the temporary file is removed and `path` is left as it was;
/// - a file that [`load`] could not read is set aside first; if that does not work, nothing is written.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write(path, bytes, Private::No)
}

/// [`write_atomic`] for files that hold secrets: on Unix the new file is readable and writable by
/// its owner only (0600) from its first byte; elsewhere it is the same as [`write_atomic`].
pub fn write_atomic_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write(path, bytes, Private::Yes)
}

#[derive(Clone, Copy, PartialEq)]
enum Private {
    No,
    Yes,
}

fn write(path: &Path, bytes: &[u8], private: Private) -> std::io::Result<()> {
    replaceable(path)?;
    let tmp = temp_path(path)?;
    let result = create(&tmp, private)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            // On disk before the rename, so a crash cannot leave the new name with unflushed data.
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// The longest file name [`fit_name`] gives: file systems allow 255 bytes, and " (2)" or the ending of a
/// temporary file comes on top.
const NAME_BYTES: usize = 180;

/// A name for a new file or folder without what no system takes: one that is too long is cut before its
/// ending (`.flac`), and one that Windows keeps for a device (`NUL`, `com1.flac`) gets a `_`.
pub fn fit_name(name: &str) -> String {
    let ending = name.rfind('.').filter(|&at| at > 0 && name.len() - at <= 12 && !name[at..].contains(' '));
    let (stem, ending) = name.split_at(ending.unwrap_or(name.len()));
    let cut = stem.floor_char_boundary(NAME_BYTES - ending.len());
    let stem = if cut < stem.len() { stem[..cut].trim_end_matches(['.', ' ']) } else { stem };
    let device = stem.split('.').next().unwrap_or(stem);
    let upper = device.trim_end().to_ascii_uppercase();
    let numbered =
        |port: &str| upper.strip_prefix(port).is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']));
    let kept = matches!(&*upper, "CON" | "PRN" | "AUX" | "NUL") || numbered("COM") || numbered("LPT");
    format!("{device}{}{}{ending}", if kept { "_" } else { "" }, &stem[device.len()..])
}

/// The temporary file for `path`: appended to the whole file name (never `with_extension`, which
/// would give `x.json` and `x.toml` the same temporary file).
fn temp_path(path: &Path) -> std::io::Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let Some(name) = path.file_name() else {
        return Err(Error::new(ErrorKind::InvalidInput, format!("{}: not a file path", path.display())));
    };
    let mut tmp = name.to_os_string();
    tmp.push(format!(".tmp-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    Ok(path.with_file_name(tmp))
}

/// Creates the temporary file fresh (never opens an existing file or a link someone placed there).
/// A leftover of a killed process that had the same id is removed and the create tried once more.
fn create(tmp: &Path, private: Private) -> std::io::Result<File> {
    let open = || {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private == Private::Yes {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        opts.open(tmp)
    };
    match open() {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            std::fs::remove_file(tmp)?;
            open()
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder under the system temp folder (never the user's data folders).
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("listen-core-files-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_that_cannot_be_used_is_set_aside() {
        let dir = temp_dir("aside");
        let path = dir.join("rips.json");
        assert_eq!(load_json::<Vec<u8>>(&path), Vec::<u8>::new(), "a missing file is no trouble");
        assert!(names(&dir).is_empty());
        write_atomic(&path, b"[1,2]").unwrap();
        assert_eq!(load_json::<Vec<u8>>(&path), [1, 2]);
        write_atomic(&path, b"[1,").unwrap();
        assert!(load_json::<Vec<u8>>(&path).is_empty());
        write_atomic(&path, b"[3]").unwrap();
        let names = names(&dir);
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names[1].starts_with("rips.json.unreadable-"), "{names:?}");
        assert_eq!(std::fs::read(dir.join(&names[1])).unwrap(), b"[1,");
        assert_eq!(std::fs::read(&path).unwrap(), b"[3]");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_that_is_busy_for_a_moment_is_read() {
        let mut busy = 2;
        let read = patiently(|| {
            busy -= 1;
            if busy >= 0 { Err(Error::from(ErrorKind::PermissionDenied)) } else { Ok("healthy") }
        });
        assert_eq!(read.unwrap(), "healthy");
    }

    /// Counts what is logged.
    struct Lines(std::sync::Arc<AtomicU64>);

    impl tracing::Subscriber for Lines {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// The queue is saved every 5 seconds.
    #[test]
    fn a_file_that_cannot_be_set_aside_is_reported_once() {
        let dir = temp_dir("once");
        let path = dir.join("y".repeat(236));
        std::fs::write(&path, "healthy").unwrap();
        let lines = std::sync::Arc::new(AtomicU64::new(0));
        tracing::subscriber::with_default(Lines(lines.clone()), || {
            assert!(!set_aside(&path, &"no permission"));
            (0..3).for_each(|_| assert!(write_atomic(&path, b"new").is_err()));
        });
        assert_eq!(lines.load(Ordering::Relaxed), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Its content is unknown and may be fine: no save may take it away.
    #[test]
    fn a_file_that_can_neither_be_read_nor_set_aside_is_never_replaced() {
        let dir = temp_dir("kept");
        // So long that the name to set it aside under is too long.
        let path = dir.join("x".repeat(236));
        std::fs::write(&path, "healthy").unwrap();
        assert!(!set_aside(&path, &"no permission"));
        assert!(write_atomic(&path, b"new").is_err());
        assert!(remove(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"healthy");

        // Once it can be moved it is kept beside the new one.
        let short = dir.join("queue.json");
        std::fs::write(&short, "healthy").unwrap();
        unread().push(short.clone());
        write_atomic(&short, b"new").unwrap();
        assert_eq!(std::fs::read(&short).unwrap(), b"new");
        let aside = names(&dir).into_iter().find(|n| n.starts_with("queue.json.unreadable-")).unwrap();
        assert_eq!(std::fs::read(dir.join(aside)).unwrap(), b"healthy");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_name_fits_every_file_system() {
        for fine in
            ["01 - Song.flac", "Vol. 2", "숨바꼭질 (Hush)", ".hidden", "Conny.flac", "COM10", "Aux - x.flac"]
        {
            assert_eq!(fit_name(fine), fine);
        }
        let long = "가".repeat(100);
        assert_eq!(fit_name(&format!("{long}.flac")), format!("{}.flac", "가".repeat(58)));
        assert_eq!(fit_name(&format!("{long}. No ending")), "가".repeat(60));
        for (device, name) in [("nul", "nul_"), ("NUL.tar.gz", "NUL_.tar.gz"), ("lpt9.flac", "lpt9_.flac")] {
            assert_eq!(fit_name(device), name);
        }
    }

    #[test]
    fn an_atomic_write_replaces_the_content_and_leaves_no_temp_file() {
        let dir = temp_dir("replace");
        let path = dir.join("queue.json");
        write_atomic(&path, b"old, longer content").unwrap();
        write_atomic(&path, b"new").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(names(&dir), ["queue.json"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn siblings_with_other_extensions_never_share_a_temp_file() {
        let a = temp_path(Path::new("dir/state.json")).unwrap();
        let b = temp_path(Path::new("dir/state.toml")).unwrap();
        let a_name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(a_name.starts_with("state.json.tmp-"), "{a_name}");
        assert!(b.file_name().unwrap().to_string_lossy().starts_with("state.toml.tmp-"), "{}", b.display());
        assert_eq!(a.parent(), Some(Path::new("dir")), "the temp file lies next to the target");
        assert_ne!(temp_path(Path::new("dir/state.json")).unwrap(), a, "every call gets its own temp file");

        let dir = temp_dir("siblings");
        write_atomic(&dir.join("state.json"), b"json").unwrap();
        write_atomic(&dir.join("state.toml"), b"toml").unwrap();
        assert_eq!(std::fs::read(dir.join("state.json")).unwrap(), b"json");
        assert_eq!(std::fs::read(dir.join("state.toml")).unwrap(), b"toml");
        assert_eq!(names(&dir), ["state.json", "state.toml"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_rename_leaves_the_target_and_no_temp_file() {
        let dir = temp_dir("failed");
        // A folder at the target makes the rename fail after the temp file was written.
        let blocked = dir.join("cache.bin");
        std::fs::create_dir_all(blocked.join("inside")).unwrap();
        assert!(write_atomic(&blocked, b"data").is_err());
        assert!(blocked.join("inside").is_dir(), "the target is untouched");
        assert_eq!(names(&dir), ["cache.bin"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_folder_is_an_error_not_a_stray_file() {
        let dir = temp_dir("missing");
        assert!(write_atomic(&dir.join("absent").join("x.json"), b"x").is_err());
        assert!(write_atomic(Path::new("/"), b"x").is_err(), "a path without a file name is refused");
        assert!(names(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_writers_of_one_file_each_leave_a_whole_file() {
        let dir = temp_dir("concurrent");
        let path = dir.join("history.jsonl");
        let contents: Vec<Vec<u8>> = (0..8u8).map(|i| vec![b'a' + i; 64 * 1024]).collect();
        std::thread::scope(|s| {
            for c in &contents {
                let path = &path;
                s.spawn(move || write_atomic(path, c).unwrap());
            }
        });
        assert!(contents.contains(&std::fs::read(&path).unwrap()), "the file is one writer's whole content");
        assert_eq!(names(&dir), ["history.jsonl"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_private_write_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private");
        let path = dir.join("credentials.toml");
        write_atomic_private(&path, b"token = \"x\"").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
