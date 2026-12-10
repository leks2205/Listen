//! A playlist started with a DJ on (Auto-DJ or AI DJ): only a short block goes into the queue, the started
//! song and the next [`BLOCK_AFTER_START`] ones, and the rest of the playlist stays the session's source.
//! Without it the whole playlist was queued and the DJ got its first turn after ~100 songs. Shared by the
//! desktop and the phone; both apps keep the source in the [`crate::queue::Queue`], so a queue that is
//! replaced or cleared drops it, and a saved queue keeps it.
//!
//! Refills follow the play mode that is on when the queue runs low:
//! - Off: the next songs of the playlist in its order ([`PlaylistSource::take`]);
//! - Shuffle: random songs of the playlist ([`PlaylistSource::take`] with `shuffled`);
//! - Auto-DJ: the playlist's songs are ranked together with the Auto-DJ's own candidates
//!   ([`interleave`] before the flow ranking);
//! - AI DJ: the playlist's songs are offered to the model as candidates with a note ([`CANDIDATE_NOTE`],
//!   [`prompt_rule`]); the DJ decides how they mix with its own picks.
//!
//! The DJ off when the playlist starts keeps the old behaviour: the whole list is queued ([`wants_block`]).
//! Once every song of the playlist was queued, the source is gone and the DJ goes on with its own picks.

use crate::model::Song;
use crate::versions::song_key;
use rand::Rng;
use rand::seq::IndexedRandom;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Songs queued after the started one when a playlist starts with a DJ on.
pub const BLOCK_AFTER_START: usize = 3;
/// Playlist songs offered to the AI DJ per set (a random sample when more are left).
pub const AI_DJ_CANDIDATES: usize = 20;
/// The note on each AI DJ candidate that comes from the playlist.
pub const CANDIDATE_NOTE: &str = "from the listener's playlist";

/// The rest of a playlist started with a DJ on, in the order it refills in: the songs after the block, then
/// the ones before the started song.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlaylistSource {
    /// The playlist's name (the "Why this song?" reason, the DJ prompt, logs); may be empty.
    #[serde(default)]
    pub name: String,
    /// Songs not queued yet, in refill order.
    #[serde(default)]
    pub songs: Vec<Song>,
}

/// Whether a list started now becomes a block plus a source: only with a DJ on, and only when the list is
/// longer than the block (a short list is queued whole either way).
pub fn wants_block(dj_on: bool, len: usize) -> bool {
    dj_on && len > BLOCK_AFTER_START + 1
}

/// Splits a playlist started at `start` into the block to queue (the started song and the next
/// [`BLOCK_AFTER_START`]) and the source for later refills. Repeats of a song (any version) leave the
/// source: the block or an earlier entry already holds it.
pub fn split(songs: Vec<Song>, start: usize, name: impl Into<String>) -> (Vec<Song>, PlaylistSource) {
    if songs.is_empty() {
        return (Vec::new(), PlaylistSource { name: name.into(), songs: Vec::new() });
    }
    let start = start.min(songs.len() - 1);
    let end = (start + 1 + BLOCK_AFTER_START).min(songs.len());
    let mut before = songs;
    let mut rest = before.split_off(start);
    let after = rest.split_off(end - start);
    let block = rest;
    let mut seen: HashSet<String> = block.iter().map(song_key).collect();
    let left = after.into_iter().chain(before).filter(|s| seen.insert(song_key(s))).collect();
    (block, PlaylistSource { name: name.into(), songs: left })
}

impl PlaylistSource {
    pub fn is_empty(&self) -> bool {
        self.songs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.songs.len()
    }

    /// The song (any version) is one of the songs still left.
    pub fn contains(&self, song: &Song) -> bool {
        let key = song_key(song);
        self.songs.iter().any(|s| song_key(s) == key)
    }

    /// Drops the songs whose key is in `gone` (queued by hand, played already, snoozed); returns how many.
    pub fn forget(&mut self, gone: &HashSet<String>) -> usize {
        let before = self.songs.len();
        self.songs.retain(|s| !gone.contains(&song_key(s)));
        before - self.songs.len()
    }

    /// Takes up to `n` songs for a refill without a DJ: the next ones in playlist order, or (`shuffled`)
    /// random ones. They leave the source.
    pub fn take(&mut self, n: usize, shuffled: bool, rng: &mut impl Rng) -> Vec<Song> {
        let n = n.min(self.songs.len());
        if !shuffled {
            return self.songs.drain(..n).collect();
        }
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let i = rng.random_range(0..self.songs.len());
            out.push(self.songs.remove(i));
        }
        out
    }

    /// Up to `n` songs for a DJ to choose from, in playlist order: all of them when few are left, else a
    /// random sample (a long playlist is covered over several sets). They stay in the source until a DJ
    /// queues them ([`Self::taken`]).
    pub fn candidates(&self, n: usize, rng: &mut impl Rng) -> Vec<Song> {
        if self.songs.len() <= n {
            return self.songs.clone();
        }
        let mut picked: Vec<usize> =
            (0..self.songs.len()).collect::<Vec<_>>().choose_multiple(rng, n).copied().collect();
        picked.sort_unstable();
        picked.into_iter().map(|i| self.songs[i].clone()).collect()
    }

    /// The songs of `queued` that are this playlist's leave it (a DJ queued them); returns how many did.
    pub fn taken<'a>(&mut self, queued: impl IntoIterator<Item = &'a Song>) -> usize {
        let keys: HashSet<String> = queued.into_iter().map(song_key).collect();
        self.forget(&keys)
    }
}

/// The Auto-DJ's candidates with the playlist's: one of each in turn (the playlist's first), every song
/// once. The flow ranking that follows decides which play; with nothing to rank by (no analysis) they
/// alternate.
pub fn interleave(playlist: Vec<Song>, dj: Vec<Song>) -> Vec<Song> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(playlist.len() + dj.len());
    let (mut a, mut b) = (playlist.into_iter(), dj.into_iter());
    loop {
        let (x, y) = (a.next(), b.next());
        if x.is_none() && y.is_none() {
            return out;
        }
        for s in [x, y].into_iter().flatten() {
            if seen.insert(song_key(&s)) {
                out.push(s);
            }
        }
    }
}

/// The AI DJ pool with the playlist's candidates added after the scene gate (the listener chose them), each
/// song once; returns the ids of the pool's songs that are the playlist's.
pub fn join_pool(pool: &mut Vec<Song>, playlist: &[Song]) -> HashSet<String> {
    let mut keys: HashSet<String> = pool.iter().map(song_key).collect();
    pool.extend(playlist.iter().filter(|s| keys.insert(song_key(s))).cloned());
    let mine: HashSet<String> = playlist.iter().map(song_key).collect();
    pool.iter().filter(|s| mine.contains(&song_key(s))).map(|s| s.id.clone()).collect()
}

/// A candidate's prompt note with [`CANDIDATE_NOTE`] added.
pub fn add_note(note: &mut String) {
    *note = if note.is_empty() { CANDIDATE_NOTE.to_string() } else { format!("{note}; {CANDIDATE_NOTE}") };
}

/// The listener notes for the AI DJ with the playlist rule added: the playlist is the session's source and
/// the DJ mixes its songs with its own picks as it sees fit.
pub fn prompt_rule(notes: &str, name: &str) -> String {
    let named = if name.trim().is_empty() { String::new() } else { format!(" “{}”", name.trim()) };
    let rule = format!(
        "PLAYLIST: the listener started the playlist{named}. Candidates noted \"{CANDIDATE_NOTE}\" are its songs \
         still to come; it is the source of this session. Mix them with your own picks as you judge best for the \
         flow (any share, any order); they may be picked even where the scene rule would not allow another song."
    );
    if notes.trim().is_empty() { rule } else { format!("{notes}\n{rule}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ArtistRef, ServerId, SourceKind};
    use rand::SeedableRng;

    fn song(i: usize) -> Song {
        Song {
            artists: vec![ArtistRef { id: None, name: format!("Artist {i}") }],
            ..Song::new(format!("s{i}"), ServerId("srv".into()), SourceKind::Subsonic, format!("Song {i}"))
        }
    }

    fn list(n: usize) -> Vec<Song> {
        (0..n).map(song).collect()
    }

    fn ids(songs: &[Song]) -> Vec<String> {
        songs.iter().map(|s| s.id.clone()).collect()
    }

    fn rng() -> rand::rngs::StdRng {
        rand::rngs::StdRng::seed_from_u64(7)
    }

    #[test]
    fn the_block_is_the_started_song_and_three_more() {
        let (block, source) = split(list(100), 10, "Mix");
        assert_eq!(ids(&block), ["s10", "s11", "s12", "s13"]);
        assert_eq!(source.len(), 96);
        assert_eq!(source.name, "Mix");
        // The rest refills from after the block, then wraps to the songs before the started one.
        assert_eq!(source.songs[0].id, "s14");
        assert_eq!(source.songs[85].id, "s99");
        assert_eq!(source.songs[86].id, "s0");
        assert_eq!(source.songs[95].id, "s9");
    }

    #[test]
    fn a_start_near_the_end_gets_a_shorter_block() {
        let (block, source) = split(list(10), 8, "");
        assert_eq!(ids(&block), ["s8", "s9"]);
        assert_eq!(ids(&source.songs), ["s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7"]);
        let (block, source) = split(list(10), 99, "");
        assert_eq!(ids(&block), ["s9"], "a start past the end is the last song");
        assert_eq!(source.len(), 9);
    }

    #[test]
    fn an_empty_list_has_no_block() {
        let (block, source) = split(Vec::new(), 0, "x");
        assert!(block.is_empty() && source.is_empty());
    }

    #[test]
    fn repeats_of_a_song_leave_the_source() {
        let mut songs = list(8);
        songs.push(song(1)); // s1 again, already in the block
        songs.push(song(6)); // s6 twice in the rest
        let (block, source) = split(songs, 0, "");
        assert_eq!(ids(&block), ["s0", "s1", "s2", "s3"]);
        assert_eq!(ids(&source.songs), ["s4", "s5", "s6", "s7"]);
    }

    #[test]
    fn only_a_dj_and_a_long_list_make_a_block() {
        assert!(!wants_block(false, 100), "DJ off: the whole list as before");
        assert!(!wants_block(true, BLOCK_AFTER_START + 1), "a list no longer than the block is queued whole");
        assert!(wants_block(true, BLOCK_AFTER_START + 2));
    }

    #[test]
    fn refill_in_order_takes_the_next_songs() {
        let (_, mut source) = split(list(12), 0, "");
        assert_eq!(ids(&source.take(4, false, &mut rng())), ["s4", "s5", "s6", "s7"]);
        assert_eq!(ids(&source.take(4, false, &mut rng())), ["s8", "s9", "s10", "s11"]);
        assert!(source.take(4, false, &mut rng()).is_empty(), "the playlist is exhausted");
        assert!(source.is_empty());
    }

    #[test]
    fn refill_shuffled_takes_random_songs_of_the_playlist_each_once() {
        let (block, mut source) = split(list(40), 0, "");
        let mut r = rng();
        let mut got = Vec::new();
        while !source.is_empty() {
            got.extend(source.take(4, true, &mut r));
        }
        assert_eq!(got.len(), 36);
        let keys: HashSet<String> = got.iter().map(|s| s.id.clone()).collect();
        assert_eq!(keys.len(), 36, "no song twice");
        assert!(block.iter().all(|s| !keys.contains(&s.id)), "nothing of the block again");
        assert_ne!(ids(&got[..4]), ["s4", "s5", "s6", "s7"], "not the playlist order");
    }

    #[test]
    fn dj_candidates_stay_until_queued() {
        let (_, mut source) = split(list(50), 0, "");
        let c = source.candidates(AI_DJ_CANDIDATES, &mut rng());
        assert_eq!(c.len(), AI_DJ_CANDIDATES);
        assert!(
            c.windows(2).all(|w| source.songs.iter().position(|s| s.id == w[0].id)
                < source.songs.iter().position(|s| s.id == w[1].id)),
            "in playlist order"
        );
        assert_eq!(source.len(), 46, "offering takes nothing out");
        // The DJ queued two of them (one in another version) and a song of its own.
        let mut other_version = c[1].clone();
        other_version.id = "video-id".into();
        assert_eq!(source.taken([&c[0], &other_version, &song(999)]), 2);
        assert_eq!(source.len(), 44);
        assert!(!source.contains(&c[0]) && !source.contains(&c[1]) && source.contains(&c[2]));
        // Few songs left: all of them.
        let (_, small) = split(list(7), 0, "");
        assert_eq!(small.candidates(AI_DJ_CANDIDATES, &mut rng()).len(), 3);
    }

    #[test]
    fn forget_drops_songs_queued_or_played_elsewhere() {
        let (_, mut source) = split(list(10), 0, "");
        let gone: HashSet<String> = [song_key(&song(5)), song_key(&song(42))].into();
        assert_eq!(source.forget(&gone), 1);
        assert!(!source.contains(&song(5)));
    }

    #[test]
    fn interleave_alternates_playlist_and_dj_songs_once_each() {
        let playlist = vec![song(1), song(2), song(3)];
        let dj = vec![song(10), song(2), song(11), song(12), song(13)];
        assert_eq!(ids(&interleave(playlist, dj)), ["s1", "s10", "s2", "s3", "s11", "s12", "s13"]);
        assert_eq!(ids(&interleave(vec![], vec![song(1)])), ["s1"]);
        assert_eq!(ids(&interleave(vec![song(1)], vec![])), ["s1"]);
    }

    #[test]
    fn the_playlist_joins_the_pool_once_and_its_songs_get_the_note() {
        let mut pool = vec![song(1), song(2)];
        let mut other_version = song(2);
        other_version.id = "video".into();
        let mine = join_pool(&mut pool, &[other_version, song(3)]);
        assert_eq!(ids(&pool), ["s1", "s2", "s3"], "song 2 is in the pool already (another version)");
        assert_eq!(mine, HashSet::from(["s2".to_string(), "s3".to_string()]));
        let mut note = String::new();
        add_note(&mut note);
        assert_eq!(note, CANDIDATE_NOTE);
        let mut note = "keys compatible".to_string();
        add_note(&mut note);
        assert_eq!(note, format!("keys compatible; {CANDIDATE_NOTE}"));
    }

    #[test]
    fn the_prompt_rule_names_the_playlist_and_keeps_the_notes() {
        let r = prompt_rule("More bass.", "Party Mix");
        assert!(r.starts_with("More bass.\nPLAYLIST: the listener started the playlist “Party Mix”."), "{r}");
        assert!(r.contains(CANDIDATE_NOTE));
        assert!(prompt_rule("", "").starts_with("PLAYLIST: the listener started the playlist."));
    }

    #[test]
    fn a_source_round_trips_through_json() {
        let (_, source) = split(list(6), 0, "Mix");
        let back: PlaylistSource = serde_json::from_str(&serde_json::to_string(&source).unwrap()).unwrap();
        assert_eq!(back, source);
        let empty: PlaylistSource = serde_json::from_str("{}").unwrap();
        assert!(empty.is_empty());
    }
}
