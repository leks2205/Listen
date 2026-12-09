//! Album Play's network step: the albums of the picks, fetched from their sources, handed to
//! [`listen_core::album_play::expand`]. Shared by the desktop app and the phone.

use crate::MusicSource;
use futures::StreamExt;
use listen_core::album_play::{album_key, is_single};
use listen_core::model::{Album, Song};
use listen_core::queue::Why;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;

/// A song a picker chose, with its reason.
type Pick = (Song, Why);

/// Albums fetched at once.
const PARALLEL: usize = 4;

/// The picks as whole albums ([`listen_core::album_play::expand`]): each pick's album is fetched from
/// the pick's source (`source_of`); a pick without an album id (a YouTube video or radio entry) is
/// first mapped to its album song. At most `limit` albums or lone songs come out, and the picks after
/// the one that reached the limit are left out (the Auto-DJ takes one per fill: the first pick whose
/// album was not played yet, as the only seed). `played`: albums played or queued this session.
pub async fn expand(
    source_of: impl Fn(&Song) -> Option<Arc<dyn MusicSource>>,
    picks: Vec<(Song, Why)>,
    played: &HashSet<String>,
    skip_singles: bool,
    limit: usize,
) -> Vec<(Song, Why)> {
    let sources: Vec<Option<Arc<dyn MusicSource>>> = picks.iter().map(|(s, _)| source_of(s)).collect();
    let with_source: Vec<(Pick, Option<Arc<dyn MusicSource>>)> = picks.into_iter().zip(sources).collect();
    let lookup = |pick: &(Song, Why), src: Option<Arc<dyn MusicSource>>| {
        let song = pick.0.clone();
        async move {
            match src {
                Some(src) if album_key(&song).is_none() => album_song(src.as_ref(), &song).await,
                _ => None,
            }
        }
    };
    let fetch = |id: String, src: Option<Arc<dyn MusicSource>>| async move {
        match src {
            Some(src) => src.album(&id).await.map_err(|e| e.to_string()),
            None => Err("no source".to_string()),
        }
    };
    expand_with(with_source, lookup, fetch, played, skip_singles, limit).await
}

/// The song of a YouTube video (with its album), found by searching its name (as YouTube Music's song
/// radio does); `None` when the source finds none.
pub async fn album_song(source: &dyn MusicSource, video: &Song) -> Option<Song> {
    for text in listen_core::substitute::queries(video) {
        let found = source.search(&text, 10).await.ok()?;
        if let Some(s) = listen_core::substitute::song_of_video(video, &found.songs)
            && album_key(s).is_some()
        {
            tracing::debug!("album play: {} is a video, its song is {} ({})", video.id, s.id, s.title);
            return Some(s.clone());
        }
    }
    None
}

/// [`expand`] with the network calls passed in (tests): `lookup` maps an album-less pick to its album
/// song, `fetch` loads an album by id.
pub async fn expand_with<S, L, LF, F, FF>(
    picks: Vec<((Song, Why), S)>,
    lookup: L,
    fetch: F,
    played: &HashSet<String>,
    skip_singles: bool,
    limit: usize,
) -> Vec<(Song, Why)>
where
    S: Clone,
    L: Fn(&(Song, Why), S) -> LF,
    LF: Future<Output = Option<Song>>,
    F: Fn(String, S) -> FF,
    FF: Future<Output = Result<Album, String>>,
{
    let limit = limit.max(1);
    // Album-less picks become their album song (the pick's reason stays).
    let mapped: Vec<((Song, Why), S)> = futures::stream::iter(picks)
        .map(|(pick, src)| {
            let found = lookup(&pick, src.clone());
            async move {
                match found.await {
                    Some(song) => ((song, pick.1), src),
                    None => (pick, src),
                }
            }
        })
        .buffered(PARALLEL)
        .collect()
        .await;
    // The albums in pick order, each fetched once; picks of albums played already are left out.
    let mut wanted: Vec<(String, String, S)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for ((song, _), src) in &mapped {
        if let Some(k) = album_key(song)
            && !played.contains(&k)
            && seen.insert(k.clone())
        {
            wanted.push((k, song.album_id.clone().unwrap_or_default(), src.clone()));
        }
    }
    let mut albums: HashMap<String, Album> = HashMap::new();
    let mut fetched = futures::stream::iter(wanted)
        .map(|(k, id, src)| {
            let album = fetch(id, src);
            async move { (k, album.await) }
        })
        .buffered(PARALLEL.min(limit));
    // Units in pick order: albums (once each) and lone songs. Fetching stops once `limit` are found.
    let mut units = 0;
    let mut whole: HashSet<String> = HashSet::new();
    let mut picks: Vec<(Song, Why)> = Vec::new();
    let mut failed: HashSet<String> = HashSet::new();
    for ((song, why), _) in mapped {
        let key = album_key(&song);
        if key.as_ref().is_some_and(|k| played.contains(k)) {
            continue;
        }
        // The limit is reached: later picks are not seeds, not even of an album already taken.
        if units == limit {
            break;
        }
        if let Some(k) = &key {
            // The next album fetched is this one: `wanted` is in the same order.
            if !albums.contains_key(k) && !failed.contains(k) {
                while let Some((got, album)) = fetched.next().await {
                    match album {
                        // Keyed by the pick's album id: that is the id the album was asked for.
                        Ok(a) if !a.songs.is_empty() => {
                            albums.insert(got.clone(), a);
                        }
                        Ok(_) => {
                            failed.insert(got.clone());
                        }
                        Err(e) => {
                            tracing::info!("album play: no album for {}: {e}", song.title);
                            failed.insert(got.clone());
                        }
                    }
                    if &got == k {
                        break;
                    }
                }
            }
            if skip_singles && albums.get(k).is_some_and(is_single) {
                continue;
            }
        }
        let unit = key.filter(|k| albums.contains_key(k));
        if unit.as_ref().is_none_or(|k| !whole.contains(k)) {
            units += 1;
            whole.extend(unit);
        }
        picks.push((song, why));
    }
    // Albums are keyed by the pick's key (server + the album id asked for).
    listen_core::album_play::expand(picks, &albums, played, skip_singles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use listen_core::history::Picker;
    use listen_core::model::{ServerId, SourceKind};
    use listen_core::queue::WhyCode;
    use std::cell::RefCell;
    use std::time::Duration;

    fn track(id: &str, album: Option<&str>, n: u32) -> Song {
        Song {
            album_id: album.map(Into::into),
            album: album.map(Into::into),
            track_number: Some(n),
            duration: Duration::from_secs(200),
            ..Song::new(id, ServerId("s".into()), SourceKind::YouTubeMusic, format!("T {id}"))
        }
    }

    fn album(id: &str, n: u32) -> Album {
        Album {
            song_count: Some(n),
            songs: (1..=n).rev().map(|t| track(&format!("{id}{t}"), Some(id), t)).collect(),
            ..Album::new(id, ServerId("s".into()), SourceKind::YouTubeMusic, id)
        }
    }

    fn why() -> Why {
        Why::new(Picker::AutoDj, WhyCode::NewToYou)
    }

    async fn run(picks: Vec<Song>, played: &[&str], limit: usize) -> (Vec<String>, Vec<String>) {
        let fetched = RefCell::new(Vec::new());
        let played: HashSet<String> =
            played.iter().map(|a| album_key(&track("x", Some(a), 1)).unwrap()).collect();
        let out = expand_with(
            picks.into_iter().map(|s| ((s, why()), ())).collect(),
            |(s, _): &(Song, Why), ()| {
                // The video "v" is the song B2.
                let found = (s.id == "v").then(|| track("B2", Some("B"), 2));
                async move { found }
            },
            |id: String, ()| {
                fetched.borrow_mut().push(id.clone());
                async move {
                    match id.as_str() {
                        "A" => Ok(album("A", 3)),
                        "B" => Ok(album("B", 4)),
                        "C" => Ok(album("C", 2)),
                        _ => Err("not found".into()),
                    }
                }
            },
            &played,
            false,
            limit,
        )
        .await;
        (out.into_iter().map(|(s, _)| s.id).collect(), fetched.into_inner())
    }

    #[tokio::test]
    async fn one_album_per_auto_dj_fill_from_the_top_pick() {
        let picks = vec![track("A2", Some("A"), 2), track("B1", Some("B"), 1), track("A3", Some("A"), 3)];
        let (ids, fetched) = run(picks, &[], 1).await;
        assert_eq!(ids, ["A1", "A2", "A3"]);
        assert_eq!(fetched, ["A"], "the second album is never fetched");
    }

    #[tokio::test]
    async fn the_top_pick_of_a_played_album_gives_way_to_the_next() {
        let picks = vec![track("A2", Some("A"), 2), track("C1", Some("C"), 1)];
        assert_eq!(run(picks, &["A"], 1).await.0, ["C1", "C2"]);
    }

    #[tokio::test]
    async fn a_video_plays_its_songs_album() {
        let mut video = track("v", None, 0);
        video.track_number = None;
        assert_eq!(run(vec![video], &[], 1).await.0, ["B1", "B2", "B3", "B4"]);
    }

    #[tokio::test]
    async fn an_album_that_cannot_be_found_leaves_the_lone_song() {
        let picks = vec![track("Z9", Some("Z"), 9), track("A1", Some("A"), 1), track("A3", Some("A"), 3)];
        assert_eq!(run(picks, &[], 9).await.0, ["Z9", "A1", "A2", "A3"]);
    }
}
