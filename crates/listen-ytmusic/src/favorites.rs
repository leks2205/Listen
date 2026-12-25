//! Favourite albums and artists on YouTube Music, as InnerTube requests.
//!
//! * a **song** is liked with `like/like` (see `crate::YouTubeMusic::set_favorite`);
//! * an **album** is saved to the library by liking its audio playlist
//!   (`OLAK5uy_...`, ytmusicapi `rate_playlist`); `like/removelike` takes it out;
//! * an **artist** is subscribed to with `subscription/subscribe` and left with
//!   `subscription/unsubscribe`.
//!
//! Request builders are separate from sending, so tests can check them without an account.

use listen_source::ItemKind;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::Instant;
use ytmapi_rs::common::{ArtistChannelID, LikeStatus, PlaylistID, YoutubeID};
use ytmapi_rs::query::{RatePlaylistQuery, SubscribeArtistQuery, UnsubscribeArtistsQuery};

/// What is liked, saved or followed, as far as Listen has seen it. Search hits, radios and album or
/// artist cards don't say it, and a page read minutes ago may be out of date, so every item built takes
/// its state from here.
#[derive(Default)]
pub(crate) struct Known(HashMap<ItemKind, HashMap<String, State>>);

struct State {
    on: bool,
    /// When Listen changed it.
    changed: Option<Instant>,
}

impl State {
    /// Listen just changed it: YouTube Music shows that with a delay, its pages may still say the opposite.
    fn settling(&self) -> bool {
        self.changed.is_some_and(|at| at.elapsed() < crate::EDIT_SETTLE)
    }
}

impl Known {
    /// The state of an item on a page that says `seen` (`None`: nothing). An unknown item counts as not
    /// liked.
    pub fn state(&mut self, kind: ItemKind, id: &str, seen: Option<bool>) -> bool {
        let items = self.0.entry(kind).or_default();
        match (items.get(id), seen) {
            (Some(state), None) => state.on,
            (Some(state), Some(_)) if state.settling() => state.on,
            (_, Some(on)) => {
                items.insert(id.to_string(), State { on, changed: None });
                on
            }
            (None, None) => false,
        }
    }

    /// Whether it is on, if that is known.
    pub fn get(&self, kind: ItemKind, id: &str) -> Option<bool> {
        Some(self.0.get(&kind)?.get(id)?.on)
    }

    /// Listen changed it, and YouTube Music confirmed.
    pub fn changed(&mut self, kind: ItemKind, id: &str, on: bool) {
        let state = State { on, changed: Some(Instant::now()) };
        self.0.entry(kind).or_default().insert(id.to_string(), state);
    }

    /// `listed` is everything of `kind` that is on: what isn't in it was taken out elsewhere. An empty
    /// list says nothing (YouTube Music sometimes answers with an unreadable page).
    pub fn all_on<'a>(&mut self, kind: ItemKind, listed: impl Iterator<Item = &'a str>) {
        let listed: HashSet<&str> = listed.collect();
        if !listed.is_empty() {
            let items = self.0.entry(kind).or_default();
            items.retain(|id, state| !state.on || state.settling() || listed.contains(id.as_str()));
        }
    }
}

/// Saves (`true`) or removes (`false`) the album behind `audio_playlist_id`.
pub fn album_library(audio_playlist_id: &str, saved: bool) -> RatePlaylistQuery<'static> {
    let status = if saved { LikeStatus::Liked } else { LikeStatus::Indifferent };
    RatePlaylistQuery::new(PlaylistID::from_raw(audio_playlist_id.to_string()), status)
}

/// Whether an album page (raw browse answer) shows the album as saved to the library. The page's
/// bookmark button always names both icons and says in `isToggled` which one is on, so ytmapi-rs'
/// `library_status`, which reads the default icon, is "not in library" for every album.
pub fn album_saved(page: &Value) -> bool {
    header(page)
        .and_then(|h| h.get("buttons"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|b| b.get("toggleButtonRenderer"))
        .find(|t| t.pointer("/defaultServiceEndpoint/likeEndpoint").is_some())
        .and_then(|t| t.get("isToggled"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn header(v: &Value) -> Option<&Value> {
    match v {
        Value::Object(m) => m.get("musicResponsiveHeaderRenderer").or_else(|| m.values().find_map(header)),
        Value::Array(a) => a.iter().find_map(header),
        _ => None,
    }
}

pub fn subscribe(channel_id: &str) -> SubscribeArtistQuery<'static> {
    SubscribeArtistQuery::new(ArtistChannelID::from_raw(channel_id.to_string()))
}

pub fn unsubscribe(channel_ids: &[String]) -> UnsubscribeArtistsQuery<'static> {
    UnsubscribeArtistsQuery::new(channel_ids.iter().map(|c| ArtistChannelID::from_raw(c.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use ytmapi_rs::query::PostQuery;

    #[test]
    fn what_was_just_changed_wins_over_a_late_page() {
        let mut known = Known::default();
        assert!(!known.state(ItemKind::Song, "a", None));
        assert!(known.state(ItemKind::Song, "a", Some(true)));
        assert!(known.state(ItemKind::Song, "a", None));
        assert!(!known.state(ItemKind::Album, "a", None), "a song's state is not an album's");
        // Unliked in Listen: pages and lists that still show the like don't bring it back.
        known.changed(ItemKind::Song, "a", false);
        assert!(!known.state(ItemKind::Song, "a", Some(true)));
        known.changed(ItemKind::Song, "b", true);
        known.all_on(ItemKind::Song, ["c"].into_iter());
        assert!(known.state(ItemKind::Song, "b", Some(false)));
        // Later the pages count again, and what a complete list no longer has is not liked.
        for state in known.0.get_mut(&ItemKind::Song).unwrap().values_mut() {
            state.changed = None;
        }
        assert!(known.state(ItemKind::Song, "a", Some(true)));
        known.all_on(ItemKind::Song, [].into_iter());
        assert!(known.state(ItemKind::Song, "a", None));
        known.all_on(ItemKind::Song, ["b"].into_iter());
        assert!(!known.state(ItemKind::Song, "a", None));
        assert!(known.state(ItemKind::Song, "b", None));
    }

    #[test]
    fn saving_an_album_likes_its_audio_playlist() {
        let q = album_library("OLAK5uy_abc", true);
        assert_eq!(q.path(), "like/like");
        assert_eq!(serde_json::Value::Object(q.header()), json!({"target": {"playlistId": "OLAK5uy_abc"}}));
    }

    #[test]
    fn removing_an_album_removes_the_like() {
        let q = album_library("OLAK5uy_abc", false);
        assert_eq!(q.path(), "like/removelike");
        assert_eq!(serde_json::Value::Object(q.header()), json!({"target": {"playlistId": "OLAK5uy_abc"}}));
    }

    #[test]
    fn the_album_page_says_whether_it_is_saved() {
        let page = |toggled: Value| {
            json!({"contents": {"tabs": [{"musicResponsiveHeaderRenderer": {"buttons": [
                {"musicPlayButtonRenderer": {}},
                {"toggleButtonRenderer": {
                    "isToggled": toggled,
                    "defaultIcon": {"iconType": "BOOKMARK_BORDER"},
                    "toggledIcon": {"iconType": "BOOKMARK"},
                    "defaultServiceEndpoint": {"likeEndpoint": {"status": "LIKE"}}
                }}
            ]}}]}})
        };
        assert!(album_saved(&page(json!(true))));
        assert!(!album_saved(&page(json!(false))));
        assert!(!album_saved(&page(Value::Null)));
        // Signed out, or a changed layout: no button.
        assert!(!album_saved(&json!({"contents": {}})));
    }

    #[test]
    fn subscribing_names_the_channel() {
        let q = subscribe("UC123");
        assert_eq!(q.path(), "subscription/subscribe");
        assert_eq!(serde_json::Value::Object(q.header()), json!({"channelIds": ["UC123"]}));
    }

    #[test]
    fn unsubscribing_names_every_channel() {
        let q = unsubscribe(&["UC1".to_string(), "UC2".to_string()]);
        assert_eq!(q.path(), "subscription/unsubscribe");
        assert_eq!(serde_json::Value::Object(q.header()), json!({"channelIds": ["UC1", "UC2"]}));
    }
}
