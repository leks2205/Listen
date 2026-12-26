//! A file of Listen's own that is damaged is kept beside the new one, whatever is saved afterwards.

use listen::app::lyrics_state::LyricsUi;
use listen_core::exclude::Exclusions;
use listen_core::queue::SavedQueue;
use std::path::Path;

const DAMAGED: &str = r#"{"made by hand": ["years of it"#;

/// Damages `name`, loads and saves it, and looks for the damaged one.
fn survives(name: &str, load_and_save: impl Fn(&Path)) {
    let dir = std::env::temp_dir().join(format!("listen-damaged-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), DAMAGED).unwrap();
    load_and_save(&dir);
    let kept: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&format!("{name}.unreadable-")))
        .collect();
    assert_eq!(kept.len(), 1, "{name}: {:?}", std::fs::read_dir(&dir).unwrap().collect::<Vec<_>>());
    assert_eq!(std::fs::read_to_string(kept[0].path()).unwrap(), DAMAGED, "{name}");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_damaged_file_is_kept() {
    survives("queue.json", |dir| {
        let path = dir.join("queue.json");
        assert!(SavedQueue::load(&path).is_none());
        SavedQueue { queue: Default::default(), position_secs: 0.0 }.save(&path).unwrap();
        assert!(SavedQueue::load(&path).is_some());
    });
    survives("exclusions.json", |dir| {
        let path = dir.join("exclusions.json");
        Exclusions::load(&path).save(&path).unwrap();
    });
    for name in ["lyrics_overrides.json", "lyrics_cleared.json"] {
        survives(name, |dir| drop(LyricsUi::new(Some(dir))));
    }
    survives("lastfm-queue.json", |dir| {
        let creds = listen_lastfm::Creds { api_key: "k".into(), secret: "s".into() };
        let session = listen_lastfm::Session { name: "me".into(), key: "sk".into() };
        assert_eq!(listen_lastfm::Scrobbler::new(creds, session, dir).waiting(), 0);
    });
    survives("rips.json", |dir| {
        let path = dir.join("rips.json");
        listen_rip::history::History::load(&path).save(&path).unwrap();
    });
    survives("ai-dj-requests.json", |dir| {
        let path = dir.join("ai-dj-requests.json");
        listen_dj::steer::Requests::load(&path).save(&path).unwrap();
    });
    survives("ai-dj-quota.json", |dir| {
        let path = dir.join("ai-dj-quota.json");
        listen_dj::quota::Quota::load(&path).save(&path);
    });
}
