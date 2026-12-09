//! Album Play: every song a picker chooses (Auto-DJ, AI DJ, radio, a list the user started) is only the
//! seed; its whole album is queued, track 1 to the last, before the next album. Pure functions shared
//! by the desktop app and the phone: the apps fetch the albums ([`MusicSource::album`] in
//! `listen-source`, `album_play::fetch_albums`) and hand them to [`expand`].
//!
//! The seed keeps its picker's reason; every other track of the album gets
//! [`WhyCode::FromAlbumOf`] with [`Picker::Album`], which the DJ learning ignores (skipping track 5 of
//! an album says nothing about the DJ's choice).

use crate::history::Picker;
use crate::model::{Album, Song};
use crate::queue::{Why, WhyCode};
use std::collections::{HashMap, HashSet};

/// "Skip singles": an album with at most this many tracks counts as a single or EP.
pub const SINGLE_MAX_TRACKS: usize = 3;

/// Picks the AI DJ chooses per set while Album Play is on (each becomes a whole album).
pub const AI_DJ_SET_PICKS: usize = 2;

/// The album a song belongs to: server and album id. `None` without an album id (a YouTube video,
/// a radio entry, a loose file): such a song first has to be mapped to its album song.
pub fn album_key(song: &Song) -> Option<String> {
    song.album_id.as_deref().filter(|id| !id.is_empty()).map(|id| key(&song.server_id.0, id))
}

/// [`album_key`] of a fetched album.
pub fn album_key_of(album: &Album) -> String {
    key(&album.server_id.0, &album.id)
}

fn key(server: &str, album: &str) -> String {
    format!("{server}\u{1f}{album}")
}

/// The album's songs in play order: by disc, then track. When a song lacks its track number the
/// source's order is kept as it is (it is the album's own order there).
pub fn order_album(mut songs: Vec<Song>) -> Vec<Song> {
    if songs.iter().all(|s| s.track_number.is_some()) {
        songs.sort_by_key(|s| (s.disc_number.unwrap_or(1), s.track_number.unwrap_or(0)));
    }
    songs
}

/// The albums of `songs` (bridges and DJ clips are left out by the caller): what is queued or played
/// already, so [`expand`] does not queue an album twice.
pub fn albums_of<'a>(songs: impl IntoIterator<Item = &'a Song>) -> HashSet<String> {
    songs.into_iter().filter_map(album_key).collect()
}

/// Whether Album Play would skip this album ("Skip singles": at most [`SINGLE_MAX_TRACKS`] tracks).
pub fn is_single(album: &Album) -> bool {
    album.songs.len() <= SINGLE_MAX_TRACKS
}

/// Each pick becomes its album, in pick order:
/// - track 1 to the last ([`order_album`]), whichever track was picked; the picked track keeps its
///   picker's reason, the others get "From the album of …" ([`Picker::Album`]);
/// - two picks from one album give that album once (each picked track keeps its own reason);
/// - an album in `played` (played or queued this session) is skipped, and so is a single when
///   `skip_singles` is on;
/// - a pick whose album is not in `albums` (no album id, or the fetch failed) is queued alone.
///
/// `albums` is keyed by [`album_key_of`]; a pick is matched to its album by [`album_key`], so the
/// caller maps album-less picks (YouTube videos) to their album song first.
pub fn expand(
    picks: Vec<(Song, Why)>,
    albums: &HashMap<String, Album>,
    played: &HashSet<String>,
    skip_singles: bool,
) -> Vec<(Song, Why)> {
    // The picks of each album, in pick order; albums in the order of their first pick.
    let mut order: Vec<Option<String>> = Vec::new();
    let mut by_album: HashMap<String, Vec<(Song, Why)>> = HashMap::new();
    let mut lone: Vec<(Song, Why)> = Vec::new();
    for (song, why) in picks {
        let found = album_key(&song).filter(|k| albums.get(k).is_some_and(|a| !a.songs.is_empty()));
        match found {
            Some(k) => {
                if played.contains(&k) || (skip_singles && albums.get(&k).is_some_and(is_single)) {
                    continue;
                }
                let group = by_album.entry(k.clone()).or_default();
                if group.is_empty() {
                    order.push(Some(k));
                }
                group.push((song, why));
            }
            None if album_key(&song).is_some_and(|k| played.contains(&k)) => {}
            None => {
                order.push(None);
                lone.push((song, why));
            }
        }
    }
    let mut lone = lone.into_iter();
    let mut out = Vec::new();
    for entry in order {
        let Some(k) = entry else {
            out.extend(lone.next());
            continue;
        };
        let (Some(album), Some(seeds)) = (albums.get(&k), by_album.remove(&k)) else {
            continue;
        };
        out.extend(album_tracks(album, &seeds));
    }
    out
}

/// The album's tracks in order, each with its reason: a picked track keeps its pick's reason, the
/// others name the album's first pick.
fn album_tracks(album: &Album, seeds: &[(Song, Why)]) -> Vec<(Song, Why)> {
    let first = &seeds[0].0;
    let from = Why::new(Picker::Album, WhyCode::FromAlbumOf { seed: first.title.clone() });
    let tracks = order_album(album.songs.clone());
    // A picked track is found by id, else by its title (a YouTube album lists other video ids).
    let mut used = vec![false; seeds.len()];
    let mut seed_at = vec![None; tracks.len()];
    for same in [same_id as fn(&Song, &Song) -> bool, same_title] {
        for (t, track) in tracks.iter().enumerate() {
            if seed_at[t].is_some() {
                continue;
            }
            if let Some(s) = (0..seeds.len()).find(|&s| !used[s] && same(&seeds[s].0, track)) {
                used[s] = true;
                seed_at[t] = Some(s);
            }
        }
    }
    tracks
        .into_iter()
        .zip(seed_at)
        .map(|(track, seed)| match seed {
            Some(s) => (track, seeds[s].1.clone()),
            None => (track, from.clone()),
        })
        .collect()
}

fn same_id(a: &Song, b: &Song) -> bool {
    a.id == b.id
}

fn same_title(a: &Song, b: &Song) -> bool {
    let t = crate::text::fold(&a.title);
    !t.is_empty() && t == crate::text::fold(&b.title)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ServerId, SourceKind};
    use std::time::Duration;

    fn track(id: &str, album: &str, disc: Option<u32>, n: Option<u32>) -> Song {
        Song {
            album_id: Some(album.into()),
            album: Some(format!("Album {album}")),
            track_number: n,
            disc_number: disc,
            duration: Duration::from_secs(180),
            ..Song::new(id, ServerId("s".into()), SourceKind::Subsonic, format!("Song {id}"))
        }
    }

    fn album(id: &str, songs: Vec<Song>) -> Album {
        Album {
            song_count: Some(songs.len() as u32),
            songs,
            ..Album::new(id, ServerId("s".into()), SourceKind::Subsonic, format!("Album {id}"))
        }
    }

    fn dj(note: &str) -> Why {
        Why::new(Picker::AiDj, WhyCode::AiDj { note: note.into() })
    }

    fn library() -> HashMap<String, Album> {
        // Album A listed out of order over two discs; album B with three tracks (a single).
        let a = album(
            "A",
            vec![
                track("a3", "A", Some(1), Some(3)),
                track("a1", "A", Some(1), Some(1)),
                track("b1", "A", Some(2), Some(1)),
                track("a2", "A", Some(1), Some(2)),
            ],
        );
        let b = album("B", vec![track("x1", "B", None, Some(1)), track("x2", "B", None, Some(2))]);
        [a, b].into_iter().map(|a| (album_key_of(&a), a)).collect()
    }

    fn ids(out: &[(Song, Why)]) -> Vec<&str> {
        out.iter().map(|(s, _)| s.id.as_str()).collect()
    }

    #[test]
    fn sorts_by_disc_then_track() {
        let a = &library()[&key("s", "A")];
        let ordered: Vec<String> = order_album(a.songs.clone()).into_iter().map(|s| s.id).collect();
        assert_eq!(ordered, ["a1", "a2", "a3", "b1"]);
    }

    #[test]
    fn a_seed_in_the_middle_still_starts_at_track_one() {
        let out = expand(
            vec![(track("a3", "A", Some(1), Some(3)), dj("late"))],
            &library(),
            &HashSet::new(),
            false,
        );
        assert_eq!(ids(&out), ["a1", "a2", "a3", "b1"]);
        // The seed keeps the DJ's reason; the others come from its album.
        assert_eq!(out[2].1, dj("late"));
        assert_eq!(out[0].1, Why::new(Picker::Album, WhyCode::FromAlbumOf { seed: "Song a3".into() }));
        assert_eq!(out[0].1.english(0), "From the album of “Song a3”");
    }

    #[test]
    fn two_seeds_from_one_album_give_it_once() {
        let picks = vec![
            (track("a2", "A", Some(1), Some(2)), dj("one")),
            (track("x2", "B", None, Some(2)), dj("two")),
            (track("b1", "A", Some(2), Some(1)), dj("three")),
        ];
        let out = expand(picks, &library(), &HashSet::new(), false);
        assert_eq!(ids(&out), ["a1", "a2", "a3", "b1", "x1", "x2"]);
        assert_eq!(out[3].1, dj("three"), "each picked track keeps its own reason");
        assert_eq!(out[4].1.picker, Picker::Album);
    }

    #[test]
    fn an_album_already_played_is_skipped() {
        let played: HashSet<String> = [key("s", "A")].into();
        let picks =
            vec![(track("a2", "A", Some(1), Some(2)), dj("a")), (track("x1", "B", None, Some(1)), dj("b"))];
        assert_eq!(ids(&expand(picks, &library(), &played, false)), ["x1", "x2"]);
        // Also when its album could not be fetched: it is still the same album.
        let picks = vec![(track("z", "A", None, None), dj("z"))];
        assert!(expand(picks, &HashMap::new(), &played, false).is_empty());
    }

    #[test]
    fn a_single_plays_unless_singles_are_skipped() {
        let one = album("S", vec![track("s1", "S", None, Some(1))]);
        let albums: HashMap<String, Album> = [(album_key_of(&one), one)].into();
        let pick = || vec![(track("s1", "S", None, Some(1)), dj("single"))];
        let out = expand(pick(), &albums, &HashSet::new(), false);
        assert_eq!(ids(&out), ["s1"]);
        assert_eq!(out[0].1, dj("single"));
        assert!(expand(pick(), &albums, &HashSet::new(), true).is_empty());
        // Four tracks are an album, not a single.
        assert_eq!(
            expand(vec![(track("a1", "A", Some(1), Some(1)), dj(""))], &library(), &HashSet::new(), true)
                .len(),
            4
        );
    }

    #[test]
    fn missing_track_numbers_keep_the_source_order() {
        let songs =
            vec![track("c", "C", None, None), track("a", "C", None, Some(1)), track("b", "C", None, None)];
        let ordered: Vec<String> = order_album(songs).into_iter().map(|s| s.id).collect();
        assert_eq!(ordered, ["c", "a", "b"]);
    }

    #[test]
    fn a_pick_without_an_album_plays_alone_in_its_place() {
        let mut video = track("v", "?", None, None);
        video.album_id = None;
        let picks = vec![
            (video, dj("video")),
            (track("x1", "B", None, Some(1)), dj("b")),
            (track("q", "Q", None, None), dj("not found")),
        ];
        let out = expand(picks, &library(), &HashSet::new(), false);
        assert_eq!(ids(&out), ["v", "x1", "x2", "q"]);
        assert_eq!(out[0].1, dj("video"));
    }

    #[test]
    fn a_seed_is_found_by_title_when_the_album_lists_another_id() {
        let mut seed = track("video-id", "B", None, None);
        seed.title = "song X2".into();
        let out = expand(vec![(seed, dj("x"))], &library(), &HashSet::new(), false);
        assert_eq!(ids(&out), ["x1", "x2"]);
        assert_eq!(out[1].1, dj("x"));
    }

    #[test]
    fn album_keys_need_an_album_id() {
        let mut s = track("a", "A", None, None);
        assert_eq!(album_key(&s), Some(key("s", "A")));
        s.album_id = Some(String::new());
        assert_eq!(album_key(&s), None);
        assert_eq!(albums_of([&track("a", "A", None, None), &track("b", "A", None, None)]).len(), 1);
    }
}
