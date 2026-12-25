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
                let text = answer(songs, head.lines().next().unwrap_or("").to_string()).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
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
