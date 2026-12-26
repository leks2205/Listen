//! Edits of a playlist that changed since the user opened it, against a fake server that keeps one
//! playlist and answers changes late.

use listen_core::model::ServerId;
use listen_source::{MusicSource, PlaylistView, SourceError};
use listen_subsonic::Subsonic;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

type Songs = Arc<Mutex<Vec<String>>>;

/// Applies one request to the playlist and answers like Subsonic. A change works on the list as it is
/// when the answer goes out, like a slow server.
async fn answer(songs: Songs, line: String) -> String {
    let target = line.split(' ').nth(1).unwrap_or("/").to_string();
    let url = url::Url::parse(&format!("http://fake{target}")).unwrap();
    let all = |key: &str| -> Vec<String> {
        url.query_pairs().filter(|(k, _)| k == key).map(|(_, v)| v.into_owned()).collect()
    };
    let mut body = String::new();
    let missing = |id: &str| id.starts_with("missing");
    if url.path().ends_with("ping") && songs.lock().unwrap().iter().any(|s| missing(s)) {
        body = r#","type":"navidrome","serverVersion":"0.66.0""#.into();
    } else if url.path().ends_with("login") {
        return r#"{"token":"tok"}"#.into();
    } else if url.path().ends_with("api/playlist/p/tracks") {
        let now = songs.lock().unwrap().clone();
        let rows: Vec<String> =
            now.iter().map(|id| format!(r#"{{"mediaFileId":"{id}","missing":{}}}"#, missing(id))).collect();
        return format!("[{}]", rows.join(","));
    } else if url.path().ends_with("getPlaylists") {
        // The lists count them, though.
        let n = songs.lock().unwrap().len();
        body = format!(r#","playlists":{{"playlist":[{{"id":"p","name":"P","songCount":{n}}}]}}"#);
    } else if url.path().ends_with("getPlaylist") {
        // Navidrome says nothing of songs whose file is missing.
        let now: Vec<String> = songs.lock().unwrap().iter().filter(|id| !missing(id)).cloned().collect();
        let entries: Vec<String> =
            now.iter().map(|id| format!(r#"{{"id":"{id}","title":"{id}"}}"#)).collect();
        body = format!(r#","playlist":{{"id":"p","name":"P","entry":[{}]}}"#, entries.join(","));
    } else {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let mut now = songs.lock().unwrap();
        if url.path().ends_with("createPlaylist") {
            *now = all("songId");
        } else {
            let gone: Vec<usize> = all("songIndexToRemove").iter().map(|i| i.parse().unwrap()).collect();
            let mut at = 0;
            now.retain(|_| {
                at += 1;
                !gone.contains(&(at - 1))
            });
            now.extend(all("songIdToAdd"));
        }
    }
    format!(r#"{{"subsonic-response":{{"status":"ok","version":"1.16.1"{body}}}}}"#)
}

async fn fake(songs: &[&str]) -> (Subsonic, Songs) {
    fake_with(songs, |_| None).await
}

/// `other` may answer a path in the server's place: status and body.
async fn fake_with(
    songs: &[&str],
    other: impl Fn(&str) -> Option<(&'static str, &'static str)> + Copy + Send + 'static,
) -> (Subsonic, Songs) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/", listener.local_addr().unwrap());
    let state: Songs = Arc::new(Mutex::new(songs.iter().map(|s| s.to_string()).collect()));
    let shared = state.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let songs = shared.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = head.lines().next().unwrap_or("").to_string();
                let path = line.split([' ', '?']).nth(1).unwrap_or("");
                let (status, text) = match other(path) {
                    Some((status, text)) => (status, text.to_string()),
                    None => ("200 OK", answer(songs, line).await),
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (Subsonic::new(ServerId("t".into()), &base, "alice", "pw").unwrap(), state)
}

fn ids(songs: &[&str]) -> Vec<String> {
    songs.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn a_song_removed_elsewhere_does_not_shift_the_removal() {
    let seen = ids(&["1", "2", "3", "4", "5"]);
    let seen = PlaylistView::whole(&seen);
    // Another device removed 1 since.
    let (s, list) = fake(&["2", "3", "4", "5"]).await;
    assert_eq!(s.remove_playlist_entries("p", seen, &[2]).await.unwrap(), [1]);
    assert_eq!(*list.lock().unwrap(), ["2", "4", "5"]);
    // The song itself is gone: an error, and the playlist stays as it is.
    let gone = s.remove_playlist_entries("p", seen, &[2]).await;
    assert!(matches!(gone, Err(SourceError::Other(_))), "{gone:?}");
    assert_eq!(*list.lock().unwrap(), ["2", "4", "5"]);
}

#[tokio::test]
async fn the_last_copy_of_a_song_is_not_removed_for_one_that_is_gone() {
    // The first "1" was removed, but the answer got lost and the user tries again.
    let seen = ids(&["1", "2", "1"]);
    let (s, list) = fake(&["2", "1"]).await;
    let again = s.remove_playlist_entries("p", PlaylistView::whole(&seen), &[0]).await;
    assert!(matches!(again, Err(SourceError::Other(_))), "{again:?}");
    assert_eq!(*list.lock().unwrap(), ["2", "1"]);
}

#[tokio::test]
async fn a_second_removal_before_the_first_answer_takes_its_own_song() {
    let (s, list) = fake(&["1", "2", "3", "4", "5"]).await;
    // Both positions are of the view with all five songs.
    let seen = ids(&["1", "2", "3", "4", "5"]);
    let seen = PlaylistView::whole(&seen);
    let (a, b) = tokio::join!(s.remove_playlist_entries("p", seen, &[0]), async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        s.remove_playlist_entries("p", seen, &[2]).await
    });
    a.unwrap();
    b.unwrap();
    assert_eq!(*list.lock().unwrap(), ["2", "4", "5"]);
}

#[tokio::test]
async fn a_song_added_during_a_move_stays() {
    let (s, list) = fake(&["1", "2", "3"]).await;
    let new = ["4".to_string()];
    let (a, b) = tokio::join!(s.move_in_playlist("p", 2, 0), s.add_to_playlist("p", &new));
    a.unwrap();
    b.unwrap();
    assert_eq!(*list.lock().unwrap(), ["3", "1", "2", "4"]);
}

#[tokio::test]
async fn a_move_from_an_old_view_moves_the_chosen_song() {
    // The user sees 1 2 3 4 5; another device removed 1 since. "4" goes one up.
    let seen = ids(&["1", "2", "3", "4", "5"]);
    let seen = PlaylistView::whole(&seen);
    let (s, list) = fake(&["2", "3", "4", "5"]).await;
    assert_eq!(s.move_playlist_entry("p", seen, 3, 2).await.unwrap(), (2, 1));
    assert_eq!(*list.lock().unwrap(), ["2", "4", "3", "5"]);
    assert!(s.move_playlist_entry("p", seen, 0, 1).await.is_err());
}

#[tokio::test]
async fn an_order_for_an_old_view_is_saved_only_when_the_songs_are_the_same() {
    let seen = ids(&["1", "2", "3"]);
    let seen = PlaylistView::whole(&seen);
    let (s, list) = fake(&["2", "1", "3"]).await;
    s.set_playlist_entries_order("p", seen, &[2, 0, 1]).await.unwrap();
    assert_eq!(*list.lock().unwrap(), ["3", "1", "2"]);
    let (s, list) = fake(&["1", "2", "3", "4"]).await;
    assert!(s.set_playlist_entries_order("p", seen, &[2, 0, 1]).await.is_err());
    assert_eq!(*list.lock().unwrap(), ["1", "2", "3", "4"]);
}

#[tokio::test]
async fn a_song_whose_file_is_missing_stays_in_the_playlist_when_it_is_sorted() {
    // Its drive is not mounted right now: Navidrome hides the song until it is back.
    let (s, list) = fake(&["1", "missing 2", "3", "4", "missing 5"]).await;
    let seen = ids(&["1", "3", "4"]);
    s.move_playlist_entry("p", PlaylistView::whole(&seen), 2, 0).await.unwrap();
    assert_eq!(*list.lock().unwrap(), ["4", "missing 2", "1", "3", "missing 5"]);
    s.set_playlist_order("p", &[1, 2, 0]).await.unwrap();
    assert_eq!(*list.lock().unwrap(), ["1", "missing 2", "3", "4", "missing 5"]);
}

/// Moves the last of the songs 1, 3, 4 to the top, with "missing 2" hidden, on a server where `other`
/// answers in Navidrome's place. Whether it worked, and the playlist afterwards.
async fn move_with(
    other: impl Fn(&str) -> Option<(&'static str, &'static str)> + Copy + Send + 'static,
    paused: bool,
) -> (Result<(usize, usize), SourceError>, Vec<String>) {
    move_in(&["1", "missing 2", "3", "4"], other, paused).await
}

/// [`move_with`] in a playlist with these songs.
async fn move_in(
    songs: &[&str],
    other: impl Fn(&str) -> Option<(&'static str, &'static str)> + Copy + Send + 'static,
    paused: bool,
) -> (Result<(usize, usize), SourceError>, Vec<String>) {
    let (s, list) = fake_with(songs, other).await;
    if paused {
        // A failed native list turns the native lists off for a minute.
        let _ = s.artists_query(&Default::default()).await;
    }
    let seen = ids(&["1", "3", "4"]);
    let moved = s.move_playlist_entry("p", PlaylistView::whole(&seen), 2, 0).await;
    let now = list.lock().unwrap().clone();
    (moved, now)
}

#[tokio::test]
async fn nothing_is_written_when_the_missing_songs_cannot_be_asked_for() {
    const BUSY: (&str, &str) = ("502 Bad Gateway", "<html>");
    const CUT: (&str, &str) = ("200 OK", "[{");
    let before = ids(&["1", "missing 2", "3", "4"]);
    for paused in [false, true] {
        let (moved, list) = move_with(|path| path.contains("/api/").then_some(BUSY), paused).await;
        assert!(matches!(moved, Err(SourceError::Server { code: 502, .. })), "{moved:?}");
        assert_eq!(list, before);
        let (moved, list) = move_with(|path| path.ends_with("login").then_some(BUSY), paused).await;
        assert!(matches!(moved, Err(SourceError::Server { code: 502, .. })), "{moved:?}");
        assert_eq!(list, before);
        let (moved, list) = move_with(|path| path.ends_with("ping").then_some(BUSY), paused).await;
        assert!(moved.is_err());
        assert_eq!(list, before);
        // Cut off in the middle.
        let (moved, list) = move_with(|path| path.ends_with("tracks").then_some(CUT), paused).await;
        assert!(moved.is_err());
        assert_eq!(list, before);
    }
    // A login that took too long is not a refused one.
    const SLOW: (&str, &str) = ("408 Request Timeout", "");
    let (moved, list) = move_with(|path| path.ends_with("login").then_some(SLOW), false).await;
    assert!(matches!(moved, Err(SourceError::Server { code: 408, .. })), "{moved:?}");
    assert_eq!(list, before);
    // Only a list failed, before or for good: the playlist is asked for all the same.
    for failed in [BUSY, ("404 Not Found", "<html>")] {
        let (moved, list) = move_with(move |path| path.ends_with("artist").then_some(failed), true).await;
        assert_eq!(moved.unwrap(), (2, 0));
        assert_eq!(list, ids(&["4", "missing 2", "1", "3"]));
    }
}

#[tokio::test]
async fn a_native_list_that_breaks_off_is_replaced_by_the_subsonic_one() {
    const ARTISTS: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","artists":{"index":[{"name":"A","artist":[{"id":"a","name":"Alpha"}]}]}}}"#;
    let (s, _) = fake_with(&["missing"], |path| match path.rsplit('/').next()? {
        "artist" => Some(("200 OK", "[{")),
        "getArtists" => Some(("200 OK", ARTISTS)),
        _ => None,
    })
    .await;
    let artists = s.artists_query(&Default::default()).await.unwrap().items;
    assert_eq!(artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["Alpha"]);
}

#[tokio::test]
async fn where_a_proxy_blocks_navidromes_own_api_only_missing_songs_stop_a_move() {
    const PING: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome","serverVersion":"0.66.0"}}"#;
    // Refused, or every address but the Subsonic API shows the proxy's sign-in page.
    let page = ("200 OK", "<!DOCTYPE html><html>Sign in</html>");
    let refuse = [("403 Forbidden", "<html>"), ("404 Not Found", "<html>"), ("401 Unauthorized", ""), page];
    for paused in [false, true] {
        for answer in refuse {
            let other = move |path: &str| match path {
                p if p.ends_with("ping") => Some(("200 OK", PING)),
                p => (!p.contains("/rest/")).then_some(answer),
            };
            let (moved, list) = move_in(&["1", "3", "4"], other, paused).await;
            assert_eq!(moved.unwrap(), (2, 0), "{answer:?} {paused}");
            assert_eq!(list, ids(&["4", "1", "3"]));
            // One song is hidden and can't be named: it would be lost.
            let (moved, list) = move_in(&["1", "missing 2", "3", "4"], other, paused).await;
            assert!(moved.is_err_and(|e| listen_source::is_playlist_songs_missing(&e)), "{answer:?}");
            assert_eq!(list, ids(&["1", "missing 2", "3", "4"]));
        }
    }
}

#[tokio::test]
async fn a_change_while_the_missing_songs_are_asked_for_is_not_overwritten() {
    // Just now the file of "missing 2" came back, that of "3" went, or another device removed "1".
    const NOW: [&str; 3] = [
        r#"[{"mediaFileId":"1","missing":false},{"mediaFileId":"2","missing":false},{"mediaFileId":"3","missing":false},{"mediaFileId":"4","missing":false}]"#,
        r#"[{"mediaFileId":"1","missing":false},{"mediaFileId":"3","missing":true},{"mediaFileId":"4","missing":false}]"#,
        r#"[{"mediaFileId":"3","missing":false},{"mediaFileId":"4","missing":false}]"#,
    ];
    for now in NOW {
        let (moved, list) =
            move_with(move |path| path.ends_with("tracks").then_some(("200 OK", now)), false).await;
        assert!(moved.is_err_and(|e| listen_source::is_playlist_changed(&e)));
        assert_eq!(list, ids(&["1", "missing 2", "3", "4"]));
    }
}
