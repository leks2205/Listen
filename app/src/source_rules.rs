//! Source-scanning checks for rules no type can enforce: each job has one shared helper, and a copy
//! of it fails here with the name of the helper to use. The list of shared helpers is "Where shared
//! helpers live" in `docs/book/src/development/contributing.md`.

use std::path::Path;

/// This file names the patterns it looks for.
const THIS_FILE: &str = "app/src/source_rules.rs";

/// Every `.rs` file under `app/` and `crates/` as (path from the workspace root with `/`, text).
fn workspace_sources() -> Vec<(String, String)> {
    fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if entry.file_name() != "target" {
                    walk(&path, root, out);
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
                if rel != THIS_FILE {
                    out.push((rel, std::fs::read_to_string(&path).unwrap_or_default()));
                }
            }
        }
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut out = Vec::new();
    for dir in ["app", "crates"] {
        walk(&root.join(dir), &root, &mut out);
    }
    assert!(
        out.iter().any(|(p, _)| p == "crates/listen-core/src/model.rs"),
        "no sources under {}",
        root.display()
    );
    out
}

/// `path:line` of byte offset `at` in `src`.
fn place(path: &str, src: &str, at: usize) -> String {
    format!("{path}:{}", src[..at].matches('\n').count() + 1)
}

/// The text directly inside the bracket at `open` (nested brackets and their contents left out).
fn top_level(src: &str, open: usize) -> String {
    let mut depth = 0usize;
    let mut top = String::new();
    for c in src[open..].chars() {
        match c {
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ if depth == 1 => top.push(c),
            _ => {}
        }
    }
    top
}

/// Songs and albums start from `Song::new` / `Album::new` with the known fields set on top. Only the
/// source mappers write every field, so a new field is a compile error exactly where a source has to
/// decide what fills it.
#[test]
fn only_source_mappers_spell_out_whole_songs_and_albums() {
    const MAPPERS: [&str; 6] = [
        "crates/listen-core/src/model.rs",
        "crates/listen-jellyfin/src/lib.rs",
        "crates/listen-local/src/lib.rs",
        "crates/listen-subsonic/src/native.rs",
        "crates/listen-subsonic/src/normalize.rs",
        "crates/listen-ytmusic/src/lib.rs",
    ];
    let mut found = Vec::new();
    for (path, src) in workspace_sources() {
        if MAPPERS.contains(&path.as_str()) {
            continue;
        }
        for ty in ["Song {", "Album {"] {
            for (at, _) in src.match_indices(ty) {
                let before = src[..at].trim_end();
                let joined = src[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == ':');
                if joined || ["struct", "impl", "enum", "for", "->"].iter().any(|k| before.ends_with(k)) {
                    continue;
                }
                let top = top_level(&src, at + ty.len() - 1);
                let names_server =
                    top.split(|c: char| !(c.is_alphanumeric() || c == '_')).any(|w| w == "server_id");
                if names_server && !top.contains("..") {
                    found.push(place(&path, &src, at));
                }
            }
        }
    }
    assert!(
        found.is_empty(),
        "build these with listen_core::model::Song::new / Album::new and set the rest on top \
         (`Song {{ artists, ..Song::new(..) }}`): {found:?}"
    );
}

/// "Lower-case letters and digits only" is `listen_core::text::fold`: NFC-normalised first, so a
/// decomposed (macOS-tagged) name folds to the same key as a composed one.
#[test]
fn letters_and_digits_folds_use_text_fold() {
    let mut found = Vec::new();
    for (path, src) in workspace_sources() {
        if path == "crates/listen-core/src/text.rs" {
            continue;
        }
        let lines: Vec<&str> = src.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let filters = line.contains(".filter(|") && line.contains(".is_alphanumeric())");
            let lowers = lines[i..lines.len().min(i + 3)].iter().any(|l| l.contains("to_lowercase"));
            if filters && lowers {
                found.push(format!("{path}:{}", i + 1));
            }
        }
    }
    assert!(found.is_empty(), "use listen_core::text::fold instead of a hand-written fold: {found:?}");
}

/// `Listen/<version>` is spelled once, as `listen_core::USER_AGENT` (or `MUSICBRAINZ_USER_AGENT`).
#[test]
fn the_listen_user_agent_is_spelled_only_in_listen_core() {
    let mut found = Vec::new();
    for (path, src) in workspace_sources() {
        if path == "crates/listen-core/src/lib.rs" {
            continue;
        }
        for (i, line) in src.lines().enumerate() {
            if line.contains("\"Listen/\"") || line.contains("\"Listen/{") {
                found.push(format!("{path}:{}", i + 1));
            }
        }
    }
    assert!(found.is_empty(), "use listen_core::USER_AGENT: {found:?}");
}

/// Every HTTP client Listen builds names itself with `listen_core::USER_AGENT`. The exceptions talk
/// to endpoints that get another identity or none.
#[test]
fn every_http_client_sends_the_listen_user_agent() {
    const OTHER_IDENTITY: [(&str, &str); 4] = [
        (
            "crates/listen-ytmusic/src/token.rs",
            "the YouTube Music web page: a browser User-Agent per request",
        ),
        ("crates/listen-ytmusic/src/audio.rs", "googlevideo stream URLs resolved by yt-dlp"),
        ("crates/listen-dlna/src/renderer.rs", "TVs and speakers in the local network"),
        ("crates/listen-dlna/src/proxy.rs", "TVs and speakers in the local network"),
    ];
    let mut found = Vec::new();
    for (path, src) in workspace_sources() {
        if OTHER_IDENTITY.iter().any(|(p, _)| *p == path) {
            continue;
        }
        for (at, _) in src.match_indices("Client::builder()") {
            let chain = &src[at..];
            let chain = &chain[..chain.find(".build()").unwrap_or(chain.len())];
            if !chain.contains(".user_agent(") {
                found.push(place(&path, &src, at));
            }
        }
    }
    assert!(found.is_empty(), "add .user_agent(listen_core::USER_AGENT) to: {found:?}");
}

/// A server's addresses carry its token, so a client that opens them never goes on from https to http.
#[test]
fn every_client_of_a_server_stays_on_https() {
    const CLIENTS: [&str; 4] = [
        "app/src/",
        "crates/listen-subsonic/src/",
        "crates/listen-jellyfin/src/",
        "crates/listen-dlna/src/proxy.rs",
    ];
    let mut found = Vec::new();
    for (path, src) in workspace_sources() {
        if !CLIENTS.iter().any(|c| path.starts_with(c)) {
            continue;
        }
        for (at, _) in src.match_indices("Client::builder()") {
            let chain = &src[at..];
            let chain = &chain[..chain.find("\n}").unwrap_or(chain.len())];
            let chain = &chain[..chain.find(".build()").unwrap_or(chain.len())];
            if !chain.contains(".redirect(listen_source::redirect_policy())") {
                found.push(place(&path, &src, at));
            }
        }
    }
    assert!(found.is_empty(), "add .redirect(listen_source::redirect_policy()) to: {found:?}");
}

/// yt-dlp is asked for stream URLs (`-g`) only by `listen_ytmusic::ytdlp` (`YtDlp::stream_url`).
#[test]
fn only_ytdlp_rs_asks_yt_dlp_for_stream_urls() {
    let found: Vec<String> = workspace_sources()
        .into_iter()
        .filter(|(path, src)| {
            path != "crates/listen-ytmusic/src/ytdlp.rs" && src.contains(concat!("\"-", "g\""))
        })
        .map(|(path, _)| path)
        .collect();
    assert!(found.is_empty(), "resolve streams through listen_ytmusic::ytdlp::YtDlp: {found:?}");
}

/// Last.fm is called only through `listen_lastfm::Client` (one User-Agent, signatures, error mapping).
#[test]
fn only_listen_lastfm_calls_the_lastfm_api() {
    let found: Vec<String> = workspace_sources()
        .into_iter()
        .filter(|(path, src)| {
            !path.starts_with("crates/listen-lastfm/") && src.contains("audioscrobbler.com")
        })
        .map(|(path, _)| path)
        .collect();
    assert!(found.is_empty(), "add a listen_lastfm::Client method instead: {found:?}");
}

/// A whole file is saved with `listen_core::files::write_atomic` (or `write_atomic_private` for
/// secrets), never a hand-written temp file plus rename: the copies named their temp file with
/// `with_extension` (so `x.json` and `x.toml` shared one), skipped the flush and left temp files
/// behind on errors.
#[test]
fn files_are_saved_atomically_only_through_listen_core_files() {
    /// Files that write their own temp file and rename it, with the reason.
    const OWN_TEMP_FILE: [(&str, &str); 1] = [(
        "app/src/app/item/save.rs",
        "streams a download chunk by chunk with progress; there are no bytes in memory to hand over",
    )];
    let (mut found, mut exempt) = (Vec::new(), Vec::new());
    for (path, src) in workspace_sources() {
        if path == "crates/listen-core/src/files.rs" {
            continue;
        }
        for (at, call) in src.match_indices("fs::rename(") {
            let arg = src[at + call.len()..].trim_start().trim_start_matches('&');
            let name: String = arg.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
            if !["tmp", "temp", "part", "staged"].iter().any(|t| name.starts_with(t)) {
                continue;
            }
            let writes = [
                format!("fs::write(&{name},"),
                format!("fs::write({name},"),
                format!("File::create(&{name})"),
                format!("File::create({name})"),
                format!(".open(&{name})"),
                format!(".open({name})"),
            ];
            if writes.iter().any(|w| src.contains(w.as_str())) {
                if OWN_TEMP_FILE.iter().any(|(p, _)| *p == path) {
                    exempt.push(path.clone());
                } else {
                    found.push(place(&path, &src, at));
                }
            }
        }
    }
    assert!(found.is_empty(), "save the file with listen_core::files::write_atomic: {found:?}");
    for (path, why) in OWN_TEMP_FILE {
        assert!(
            exempt.iter().any(|p| p == path),
            "{path} ({why}) no longer renames its own temp file: drop it here"
        );
    }
}

/// iced finds the state of a widget (scroll position, typing focus) again by its place in the tree. A
/// function that lays something over `root` therefore gives `root` back as the first child of a stack in
/// every case; bare in one case and stacked in another, the whole page starts over.
#[test]
fn what_lies_over_the_page_always_comes_in_a_stack() {
    let mut found = Vec::new();
    for (path, src) in workspace_sources() {
        if !path.starts_with("app/src/") {
            continue;
        }
        let functions = src.match_indices("root: Element<").map(|(at, _)| at);
        for at in functions {
            let end = src[at..].find("\n}").map_or(src.len(), |e| at + e);
            let mut line_at = at;
            for line in src[at..end].split_inclusive('\n') {
                let code = line.split("//").next().unwrap_or("").trim();
                if code == "root" || ["return root", "{ root }", "=> root"].iter().any(|p| code.contains(p)) {
                    found.push(place(&path, &src, line_at));
                }
                line_at += line.len();
            }
        }
    }
    assert!(found.is_empty(), "return `stack![root].into()` here: {found:#?}");
}
