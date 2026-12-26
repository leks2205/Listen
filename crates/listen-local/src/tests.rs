use super::*;
use listen_source::ArtistQuery;

fn file(
    rel: &str,
    title: &str,
    artist: &str,
    album: &str,
    album_artist: Option<&str>,
    track: u32,
) -> Scanned {
    Scanned {
        rel: rel.into(),
        path: PathBuf::from("/music").join(rel),
        title: title.into(),
        artists: vec![artist.into()],
        album: Some(album.into()),
        album_artist: album_artist.map(String::from),
        track: Some(track),
        genres: vec!["Rock".into()],
        duration: Duration::from_secs(100),
        ..Default::default()
    }
}

/// The pre-HashMap `Index::build` (linear album lookups), kept verbatim as the
/// equivalence reference the new implementation is tested against.
#[cfg(test)]
mod reference {
    use super::*;

    pub fn build(server: &ServerId, files: Vec<Scanned>) -> Index {
        // Group into albums: same album name and album artist; without an album
        // artist, tracks of the same folder (so unrelated "Greatest Hits" stay apart).
        let mut groups: HashMap<(String, String, String), Vec<usize>> = HashMap::new();
        for (i, f) in files.iter().enumerate() {
            let Some(album) = &f.album else { continue };
            let (artist, dir) = match &f.album_artist {
                Some(a) => (a.to_lowercase(), String::new()),
                None => (
                    String::new(),
                    f.path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
                ),
            };
            groups.entry((album.to_lowercase(), artist, dir)).or_default().push(i);
        }

        let mut album_of: HashMap<usize, String> = HashMap::new();
        let mut album_cover: HashMap<String, Option<String>> = HashMap::new();
        let mut entries: Vec<(Album, Vec<usize>)> = Vec::new();
        let mut group_list: Vec<_> = groups.into_iter().collect();
        group_list.sort_by(|a, b| a.0.cmp(&b.0));
        for ((_, _, _), mut idx) in group_list {
            idx.sort_by_key(|&i| {
                (files[i].disc.unwrap_or(1), files[i].track.unwrap_or(0), files[i].rel.clone())
            });
            let first = &files[idx[0]];
            let album_name = first.album.clone().unwrap_or_default();
            let album_artist = match &first.album_artist {
                Some(a) => a.clone(),
                None => {
                    let distinct: HashSet<String> = idx
                        .iter()
                        .map(|&i| files[i].artists.first().cloned().unwrap_or_else(|| UNKNOWN_ARTIST.into()))
                        .collect();
                    if distinct.len() > 1 {
                        VARIOUS_ARTISTS.to_string()
                    } else {
                        distinct.into_iter().next().unwrap_or_else(|| UNKNOWN_ARTIST.into())
                    }
                }
            };
            let id = format!(
                "al-{:016x}",
                fnv1a(&format!(
                    "{}\u{1}{}\u{1}{}",
                    album_name.to_lowercase(),
                    album_artist.to_lowercase(),
                    first.path.parent().map(|p| p.to_string_lossy()).unwrap_or_default()
                ))
            );
            let cover = idx
                .iter()
                .find_map(|&i| files[i].folder_art.as_ref())
                .or_else(|| idx.iter().find(|&&i| files[i].embedded_art).map(|&i| &files[i].path))
                .and_then(|p| file_url(p));
            let mut genres: Vec<String> = Vec::new();
            for &i in &idx {
                for g in &files[i].genres {
                    if !genres.contains(g) {
                        genres.push(g.clone());
                    }
                }
            }
            for &i in &idx {
                album_of.insert(i, id.clone());
            }
            album_cover.insert(id.clone(), cover.clone());
            let album = Album {
                album_artists: refs(&[album_artist]),
                image: cover.map(ImageRef::Url),
                year: idx.iter().find_map(|&i| files[i].year),
                genres,
                song_count: Some(idx.len() as u32),
                duration: idx.iter().map(|&i| files[i].duration).sum(),
                ..Album::new(id, server.clone(), SourceKind::Local, album_name)
            };
            entries.push((album, idx));
        }

        // Tracks, in file order; `files` index -> tracks index is the identity.
        let mut tracks: Vec<Track> = Vec::with_capacity(files.len());
        for (i, f) in files.iter().enumerate() {
            let album_id = album_of.get(&i).cloned();
            let album_artists = album_id
                .as_ref()
                .and_then(|id| entries.iter().find(|(a, _)| &a.id == id))
                .map(|(a, _)| a.album_artists.clone())
                .unwrap_or_default();
            let artist_names: Vec<String> =
                if f.artists.is_empty() { vec![UNKNOWN_ARTIST.into()] } else { f.artists.clone() };
            let image = album_id
                .as_ref()
                .and_then(|id| album_cover.get(id).cloned().flatten())
                .or_else(|| {
                    f.folder_art.as_ref().or(f.embedded_art.then_some(&f.path)).and_then(|p| file_url(p))
                })
                .map(ImageRef::Url);
            let song = Song {
                artists: refs(&artist_names),
                album_artists,
                album: f.album.clone(),
                album_id,
                image,
                duration: f.duration,
                track_number: f.track,
                disc_number: f.disc,
                year: f.year,
                genres: f.genres.clone(),
                codec: f.codec.clone(),
                bit_rate: f.bit_rate,
                sample_rate: f.sample_rate,
                bit_depth: f.bit_depth,
                bpm: f.bpm,
                gain: f.gain.clone(),
                ..Song::new(
                    format!("{:016x}", fnv1a(&f.rel)),
                    server.clone(),
                    SourceKind::Local,
                    f.title.clone(),
                )
            };
            let haystack =
                format!("{} {} {}", song.title, artist_names.join(" "), f.album.clone().unwrap_or_default())
                    .to_lowercase();
            tracks.push(Track {
                song,
                path: f.path.clone(),
                added: f.modified.unwrap_or(SystemTime::UNIX_EPOCH),
                haystack,
            });
        }
        let by_id: HashMap<String, usize> =
            tracks.iter().enumerate().map(|(i, t)| (t.song.id.clone(), i)).collect();

        let mut albums: Vec<Entry> = entries
            .into_iter()
            .map(|(album, idx)| {
                let mut artist_ids: HashSet<String> =
                    album.album_artists.iter().filter_map(|a| a.id.clone()).collect();
                for &i in &idx {
                    artist_ids.extend(tracks[i].song.artists.iter().filter_map(|a| a.id.clone()));
                }
                let added = idx.iter().map(|&i| tracks[i].added).max().unwrap_or(SystemTime::UNIX_EPOCH);
                Entry { album, added, tracks: idx, artist_ids }
            })
            .collect();
        albums.sort_by_key(|e| e.album.name.to_lowercase());
        let album_by_id = albums.iter().enumerate().map(|(i, e)| (e.album.id.clone(), i)).collect();

        // Artists: every name that is a track artist or album artist.
        let mut names: HashMap<String, String> = HashMap::new();
        let mut song_counts: HashMap<String, u32> = HashMap::new();
        for t in &tracks {
            for a in &t.song.artists {
                if let Some(id) = &a.id {
                    names.entry(id.clone()).or_insert_with(|| a.name.clone());
                    *song_counts.entry(id.clone()).or_default() += 1;
                }
            }
        }
        for e in &albums {
            for a in &e.album.album_artists {
                if let Some(id) = &a.id {
                    names.entry(id.clone()).or_insert_with(|| a.name.clone());
                }
            }
        }
        let mut artists: Vec<Artist> = names
            .into_iter()
            .map(|(id, name)| Artist {
                album_count: Some(albums.iter().filter(|e| e.artist_ids.contains(&id)).count() as u32),
                song_count: song_counts.get(&id).copied(),
                id,
                server_id: server.clone(),
                source: SourceKind::Local,
                name,
                image: None,
                favorite: false,
                rating: None,
                biography: None,
                similar: Vec::new(),
            })
            .collect();
        artists.sort_by_key(|a| a.name.to_lowercase());
        let artist_by_id = artists.iter().enumerate().map(|(i, a)| (a.id.clone(), i)).collect();

        let mut genre_map: HashMap<String, (HashSet<String>, u32)> = HashMap::new();
        for t in &tracks {
            for g in &t.song.genres {
                let e = genre_map.entry(g.clone()).or_default();
                e.1 += 1;
                if let Some(a) = &t.song.album_id {
                    e.0.insert(a.clone());
                }
            }
        }
        let mut genres: Vec<Genre> = genre_map
            .into_iter()
            .map(|(name, (albums, songs))| Genre {
                id: name.clone(),
                name,
                album_count: Some(albums.len() as u32),
                song_count: Some(songs),
            })
            .collect();
        genres.sort_by_key(|g| g.name.to_lowercase());

        Index { tracks, by_id, albums, album_by_id, artists, artist_by_id, genres }
    }
}

use std::time::Duration;

fn folder(files: Vec<Scanned>) -> LocalFolder {
    let server_id = ServerId("local-test".into());
    let index = Index::build(&server_id, files);
    LocalFolder {
        server_id,
        root: PathBuf::from("/music"),
        index: Arc::new(index),
        orders: Default::default(),
    }
}

#[tokio::test]
async fn groups_albums_and_artists() {
    let src = folder(vec![
        file("a/2.flac", "Two", "Alpha", "First", Some("Alpha"), 2),
        file("a/1.flac", "One", "Alpha", "First", Some("Alpha"), 1),
        file("b/1.flac", "Solo", "Beta", "Second", Some("Beta"), 1),
    ]);
    let albums = src.albums(&AlbumQuery::default()).await.unwrap();
    assert_eq!(albums.total, Some(2));
    assert_eq!(albums.items[0].name, "First");
    assert_eq!(albums.items[0].song_count, Some(2));
    let first = src.album(&albums.items[0].id).await.unwrap();
    assert_eq!(first.songs.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["One", "Two"]);
    let artists = src.artists(&ListQuery::default()).await.unwrap();
    assert_eq!(artists.items.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["Alpha", "Beta"]);
    let alpha = src.artist_albums(&artists.items[0].id).await.unwrap();
    assert_eq!(alpha.len(), 1);
}

#[tokio::test]
async fn album_artists_leave_out_guests() {
    let src = folder(vec![
        file("a/1.flac", "One", "Alpha", "First", Some("Alpha"), 1),
        file("a/2.flac", "Two", "Guest", "First", Some("Alpha"), 2),
        file("b/1.flac", "Solo", "Beta", "Second", None, 1),
    ]);
    let names = async |query: ArtistQuery| -> (Vec<String>, Option<usize>) {
        let page = src.artists_query(&query).await.unwrap();
        (page.items.into_iter().map(|a| a.name).collect(), page.total)
    };
    let of = |album_artists| ArtistQuery { album_artists, ..Default::default() };
    let list = |names: &[&str]| (names.iter().map(|n| n.to_string()).collect::<Vec<_>>(), Some(names.len()));
    assert_eq!(names(of(false)).await, list(&["Alpha", "Beta", "Guest"]));
    assert_eq!(names(of(true)).await, list(&["Alpha", "Beta"]));
    assert_eq!(names(ArtistQuery { search: Some("bet".into()), ..of(true) }).await, list(&["Beta"]));
    assert_eq!(names(ArtistQuery { search: Some("guest".into()), ..of(true) }).await, list(&[]));
}

#[tokio::test]
async fn compilation_without_album_artist_is_various() {
    let src = folder(vec![
        file("c/1.mp3", "A", "X", "Hits", None, 1),
        file("c/2.mp3", "B", "Y", "Hits", None, 2),
        file("d/1.mp3", "C", "Z", "Hits", None, 1),
    ]);
    let albums = src.albums(&AlbumQuery::default()).await.unwrap().items;
    assert_eq!(albums.len(), 2, "same album name in different folders stays apart");
    assert!(albums.iter().any(|a| a.artist_line() == "Various Artists"));
    assert!(albums.iter().any(|a| a.artist_line() == "Z"));
}

#[tokio::test]
async fn search_genres_and_paging() {
    let src = folder(vec![
        file("a/1.flac", "Hello World", "Alpha", "First", Some("Alpha"), 1),
        file("a/2.flac", "Other", "Alpha", "First", Some("Alpha"), 2),
    ]);
    let found = src.search("hello", 10).await.unwrap();
    assert_eq!(found.songs.len(), 1);
    assert_eq!(found.albums.len(), 0);
    assert_eq!(src.search("first", 10).await.unwrap().albums.len(), 1);
    assert_eq!(src.genres().await.unwrap()[0].song_count, Some(2));
    let page = src.songs(&SongQuery { limit: 1, start: 1, ..Default::default() }).await.unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.total, Some(2));
    assert_eq!(src.random_songs(5, Some("rock")).await.unwrap().len(), 2);
    assert!(src.random_songs(5, Some("jazz")).await.unwrap().is_empty());
}

/// `LocalFolder::connect` for tests: the scan cache goes into `root` (removed with it), never into
/// the user's platform cache folder.
async fn connect(id: ServerId, root: &Path) -> Result<LocalFolder> {
    LocalFolder::connect_in(id, root.to_str().unwrap(), false, Some(root.join(".scan-cache.bin"))).await
}

#[tokio::test]
async fn connect_tests_leave_no_file_in_the_platform_cache() {
    let dir = std::env::temp_dir().join(format!("listen-local-nocache-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let id = ServerId("nocache".into());
    connect(id.clone(), &dir).await.unwrap();
    assert!(dir.join(".scan-cache.bin").is_file(), "the cache went to the test's folder");
    assert!(cache::cache_file(&id, &dir).is_none_or(|p| !p.exists()), "and not to the platform cache");
    std::fs::remove_dir_all(&dir).unwrap();
    // Every test connects through `connect` above; a direct call would use the platform cache.
    let direct = ["LocalFolder::", "connect("].concat();
    let direct_full = ["LocalFolder::", "connect_full("].concat();
    let source = include_str!("tests.rs");
    assert!(!source.contains(&direct) && !source.contains(&direct_full), "tests must use connect()");
}

#[tokio::test]
async fn scans_a_real_folder_and_streams_files() {
    let dir = std::env::temp_dir().join(format!("listen-local-test-{}", std::process::id()));
    let album_dir = dir.join("Artist").join("Album");
    std::fs::create_dir_all(&album_dir).unwrap();
    // 0.1 s of 8-bit mono silence.
    let samples = vec![128u8; 800];
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + samples.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&8000u32.to_le_bytes());
    wav.extend_from_slice(&8000u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&8u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    wav.extend_from_slice(&samples);
    std::fs::write(album_dir.join("01 Song.wav"), &wav).unwrap();
    std::fs::write(album_dir.join("notes.txt"), "x").unwrap();
    std::fs::write(album_dir.join("Folder.jpg"), [0xff, 0xd8, 0xff]).unwrap();

    let src = connect(ServerId("l".into()), &dir).await.unwrap();
    assert_eq!(src.song_count(), 1);
    let songs = src.songs(&SongQuery::default()).await.unwrap().items;
    assert_eq!(songs[0].title, "01 Song");
    assert!(songs[0].duration > Duration::ZERO);
    let stream = src.stream(&songs[0]).await.unwrap();
    assert!(stream.url.starts_with("file://") && stream.url.ends_with("01%20Song.wav"));
    assert!(connect(ServerId("l".into()), Path::new("/definitely/not/here")).await.is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn folder_art_is_served_as_bytes() {
    let dir = std::env::temp_dir().join(format!("listen-local-art-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("cover.png"), [1u8, 2, 3]).unwrap();
    let url = file_url(&dir.join("cover.png")).unwrap();
    assert_eq!(load_cover(&url), Some(vec![1, 2, 3]));
    assert_eq!(load_cover("file:///no/such.png"), None);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn reconnecting_picks_up_added_and_removed_files() {
    let dir = std::env::temp_dir().join(format!("listen-local-rescan-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32 + 800).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    for v in [16u32, 0x0001_0001, 8000, 8000, 0x0008_0001] {
        wav.extend_from_slice(&v.to_le_bytes());
    }
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&800u32.to_le_bytes());
    wav.extend_from_slice(&[128u8; 800]);
    std::fs::write(dir.join("a.wav"), &wav).unwrap();
    let id = ServerId("r".into());
    assert_eq!(connect(id.clone(), &dir).await.unwrap().song_count(), 1);
    std::fs::write(dir.join("b.wav"), &wav).unwrap();
    assert_eq!(connect(id.clone(), &dir).await.unwrap().song_count(), 2);
    std::fs::remove_file(dir.join("a.wav")).unwrap();
    assert_eq!(connect(id, &dir).await.unwrap().song_count(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

fn sc(
    rel: &str,
    title: &str,
    artists: &[&str],
    album: Option<&str>,
    album_artist: Option<&str>,
    track: u32,
) -> Scanned {
    Scanned {
        rel: rel.into(),
        path: PathBuf::from("/music").join(rel),
        title: title.into(),
        artists: artists.iter().map(|a| (*a).to_string()).collect(),
        album: album.map(String::from),
        album_artist: album_artist.map(String::from),
        track: Some(track),
        ..Default::default()
    }
}

/// Compilations, shared album artists, repeated artist ids, no-album tracks, case folds.
fn build_fixture() -> Vec<Scanned> {
    vec![
        // A compilation from one folder: becomes one "Various Artists" album.
        sc("comp/01.wav", "One", &["Alice"], Some("Hits"), None, 1),
        sc("comp/02.wav", "Two", &["Bob"], Some("Hits"), None, 2),
        // The same album name in another folder stays a separate album.
        sc("other/01.wav", "Three", &["Carol"], Some("Hits"), None, 1),
        // Shared album artist, one guest track artist.
        sc("band/01.wav", "Four", &["The Band"], Some("Shared"), Some("The Band"), 1),
        sc("band/02.wav", "Five", &["Guest"], Some("Shared"), Some("The Band"), 2),
        // Repeated artist ids and the same artist across two albums.
        sc("dup/01.wav", "Six", &["Dup", "Dup"], Some("Duo"), Some("Dup"), 1),
        sc("dup/02.wav", "Seven", &["Dup"], Some("Solo"), Some("Dup"), 1),
        // A track without an album.
        sc("loose/one.wav", "Eight", &["Eve"], None, None, 1),
        // Case-folded album name/artist: the old grouping merges these.
        sc("case/01.wav", "Nine", &["F"], Some("Loud"), Some("F"), 1),
        sc("case/02.wav", "Ten", &["F"], Some("loud"), Some("f"), 2),
        // No artist at all -> Unknown Artist.
        sc("unknown/01.wav", "Eleven", &[], Some("Nameless"), None, 1),
        // Same folder + album, one track with an explicit album artist and one
        // without (whose track artist becomes the album artist): two groups, one id,
        // so one album (the reference build kept two; the equivalence test skips them).
        sc("same/01.wav", "Twelve", &["X"], Some("Alike"), Some("X"), 1),
        sc("same/02.wav", "Thirteen", &["X"], Some("Alike"), None, 2),
    ]
}

#[test]
fn index_build_matches_the_old_linear_lookups() {
    let server = ServerId("eq".into());
    // The reference kept two albums under one id for "same/"; see one_folder_with_and_without_album_artist_is_one_album.
    let files: Vec<Scanned> = build_fixture().into_iter().filter(|f| !f.rel.starts_with("same/")).collect();
    let old = reference::build(&server, files.clone());
    let new = Index::build(&server, files.clone());

    assert_eq!(new.tracks.len(), old.tracks.len());
    for (a, b) in new.tracks.iter().zip(&old.tracks) {
        assert_eq!(a.song.id, b.song.id);
        assert_eq!(a.song.title, b.song.title);
        assert_eq!(a.song.album_id, b.song.album_id);
        assert_eq!(a.song.album_artists, b.song.album_artists);
        assert_eq!(a.song.artists, b.song.artists);
    }
    assert_eq!(
        new.albums.iter().map(|e| (&e.album.id, &e.album.name, e.album.artist_line())).collect::<Vec<_>>(),
        old.albums.iter().map(|e| (&e.album.id, &e.album.name, e.album.artist_line())).collect::<Vec<_>>()
    );
    assert_eq!(new.artists.len(), old.artists.len());
    for (a, b) in new.artists.iter().zip(&old.artists) {
        assert_eq!((&a.id, &a.name), (&b.id, &b.name));
        assert_eq!(a.album_count, b.album_count, "album_count of {}", a.name);
        assert_eq!(a.song_count, b.song_count, "song_count of {}", a.name);
    }
    assert_eq!(
        new.genres.iter().map(|g| (&g.id, g.album_count, g.song_count)).collect::<Vec<_>>(),
        old.genres.iter().map(|g| (&g.id, g.album_count, g.song_count)).collect::<Vec<_>>()
    );

    // The fixture really exercises the interesting shapes.
    let dup = new.artists.iter().find(|a| a.name == "Dup").unwrap();
    assert_eq!((dup.album_count, dup.song_count), (Some(2), Some(3)));
    let various = new.albums.iter().filter(|e| e.album.artist_line() == "Various Artists").count();
    assert_eq!(various, 1);
    assert_eq!(new.tracks.iter().filter(|t| t.song.album_id.is_none()).count(), 1);
}

#[tokio::test]
async fn album_artist_filter_matches_artist_albums() {
    let src = folder(build_fixture());
    let ids = |albums: Vec<Album>| -> Vec<String> {
        let mut ids: Vec<String> = albums.into_iter().map(|a| a.id).collect();
        ids.sort();
        ids
    };
    for name in ["Guest", "The Band", "Alice", "Dup"] {
        let artist = artist_id(name);
        let page_ids = ids(src.artist_albums(&artist).await.unwrap());
        assert!(!page_ids.is_empty(), "{name}");
        let many = AlbumQuery { artist_ids: vec![artist.clone()], ..Default::default() };
        assert_eq!(ids(src.albums(&many).await.unwrap().items), page_ids, "artist_ids {name}");
        let one = AlbumQuery { artist_id: Some(artist.clone()), ..Default::default() };
        assert_eq!(ids(src.albums(&one).await.unwrap().items), page_ids, "artist_id {name}");
    }
    // Several artists: albums of any of them.
    let both = AlbumQuery { artist_ids: vec![artist_id("Guest"), artist_id("Alice")], ..Default::default() };
    assert_eq!(src.albums(&both).await.unwrap().items.len(), 2);
}

#[tokio::test]
async fn one_folder_with_and_without_album_artist_is_one_album() {
    let src = folder(build_fixture());
    let ids: Vec<&str> = src.index.albums.iter().map(|e| e.album.id.as_str()).collect();
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len(), "album ids are unique");
    let alike: Vec<_> = src.index.albums.iter().filter(|e| e.album.name == "Alike").collect();
    assert_eq!(alike.len(), 1, "one album");
    let album = src.album(&alike[0].album.id).await.unwrap();
    assert_eq!(album.songs.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(), ["Twelve", "Thirteen"]);
    assert_eq!(album.song_count, Some(2));
    assert!(album.songs.iter().all(|s| s.album_id.as_deref() == Some(album.id.as_str())));
    let x = src.index.artists.iter().find(|a| a.name == "X").unwrap();
    assert_eq!(x.album_count, Some(1));
}

/// The step-1 `sorted_songs`: same haystack filter, but `sort_by_key` (the key is
/// recomputed per comparison). Kept as the reference for the cached-key sort.
fn sorted_songs_old(folder: &LocalFolder, query: &SongQuery) -> Vec<Song> {
    let mut tracks: Vec<&Track> = folder
        .index
        .tracks
        .iter()
        .filter(|t| {
            query.genre.as_ref().is_none_or(|g| t.song.genres.iter().any(|x| x.eq_ignore_ascii_case(g)))
        })
        .filter(|t| query.search.as_ref().is_none_or(|s| t.haystack.contains(&s.to_lowercase())))
        .filter(|_| !query.favorites_only)
        .collect();
    match query.sort {
        SongSort::Name => tracks.sort_by_key(|t| t.song.title.to_lowercase()),
        SongSort::Album => tracks.sort_by_key(|t| {
            (
                t.song.album.clone().unwrap_or_default().to_lowercase(),
                t.song.disc_number.unwrap_or(1),
                t.song.track_number.unwrap_or(0),
            )
        }),
        SongSort::Artist => tracks.sort_by_key(|t| t.song.artist_line().to_lowercase()),
        SongSort::Year => tracks.sort_by_key(|t| t.song.year.unwrap_or(0)),
        _ => {}
    }
    if query.order == SortOrder::Descending && !matches!(query.sort, SongSort::Random) {
        tracks.reverse();
    }
    tracks.into_iter().map(|t| t.song.clone()).collect()
}

fn unicode_folder() -> LocalFolder {
    folder(vec![
        sc("u/1.flac", "Straße", &["İlker"], Some("ısparta"), Some("İlker"), 1),
        sc("u/2.flac", "ΟΔΟΣ", &["ΣΙΓΜΑ"], Some("ΤΕΛΟΣ"), Some("ΣΙΓΜΑ"), 1),
        sc("u/3.flac", "ﬁle", &["Ångström"], Some("Café"), Some("Ångström"), 1),
        sc("u/4.flac", "emoji 🎵", &["DJ"], Some("Album 🎶"), Some("DJ"), 1),
        sc("u/5.flac", "Title", &["Artist"], Some("Album"), Some("Artist"), 1),
        sc("u/6.flac", "lower", &["artist"], Some("album"), Some("artist"), 1),
    ])
}

#[test]
fn cached_sort_keys_keep_the_unicode_search_order() {
    let folder = unicode_folder();
    let needles = [
        "",
        " ",
        "title artist",
        "ß",
        "Straße",
        "STRASSE",
        "İ",
        "i\u{307}",
        "ı",
        "I",
        "Σ",
        "σ",
        "ς",
        "ΟΔΟΣ",
        "ﬁ",
        "ﬁle",
        "café",
        "CAFÉ",
        "ÅNGSTRÖM",
        "🎵",
        "title",
        "artist",
        "album",
        "e a",
        "i\u{307}lker",
        "ısparta",
    ];
    for needle in needles {
        for sort in [SongSort::Name, SongSort::Album, SongSort::Artist, SongSort::Year] {
            for order in [SortOrder::Ascending, SortOrder::Descending] {
                let q = SongQuery { search: Some(needle.into()), sort, order, ..Default::default() };
                let old: Vec<String> = sorted_songs_old(&folder, &q).iter().map(|s| s.id.clone()).collect();
                let new: Vec<String> = folder.sorted_songs(&q).iter().map(|s| s.id.clone()).collect();
                assert_eq!(new, old, "sorted_songs for {needle:?} / {sort:?} / {order:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_song_brings_the_lyrics_beside_it() {
    let (dir, path) = crate::tags::fixtures::temp_file("lyrics.flac", &crate::tags::fixtures::flac());
    let src = connect(ServerId("t".into()), &dir).await.unwrap();
    let song = src.songs(&SongQuery::default()).await.unwrap().items.remove(0);
    assert_eq!(src.lyrics(&song).await.unwrap(), None);
    // Read when it is asked for: the folder needs no new scan.
    std::fs::write(path.with_extension("lrc"), "[00:01.00]one").unwrap();
    let lyrics = src.lyrics(&song).await.unwrap().expect("lyrics");
    assert!(lyrics.synced && lyrics.lines[0].text == "one", "{lyrics:?}");
    let gone = Song { id: "gone".into(), ..song };
    assert!(src.lyrics(&gone).await.is_err());
    crate::tags::fixtures::cleanup(&dir);
}

/// The pages of a random list belong together: every song and album once. A new list has a new order.
#[tokio::test]
async fn a_random_list_has_every_song_once() {
    let name = |i: u32| format!("{i:02}");
    let folder =
        folder((0..30).map(|i| file(&format!("{i}/1.mp3"), &name(i), "A", &name(i), Some("A"), 1)).collect());
    let mut orders = HashSet::new();
    for _ in 0..3 {
        let (mut songs, mut albums) = (Vec::new(), Vec::new());
        for start in (0..30).step_by(7) {
            let q = SongQuery { sort: SongSort::Random, start, limit: 7, ..Default::default() };
            songs.extend(folder.songs(&q).await.unwrap().items.into_iter().map(|s| s.title));
            let q = AlbumQuery { sort: AlbumSort::Random, start, limit: 7, ..Default::default() };
            albums.extend(folder.albums(&q).await.unwrap().items.into_iter().map(|a| a.name));
            // Another random list in between.
            folder.random_songs(10, None).await.unwrap();
        }
        orders.insert(songs.clone());
        for mut list in [songs, albums] {
            list.sort();
            assert_eq!(list, (0..30).map(name).collect::<Vec<_>>());
        }
    }
    assert!(orders.len() > 1);
}
