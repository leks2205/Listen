//! Drives a real mpv (with `--ao=null`) through the two-slot model.
//! Without an mpv binary each test prints `SKIPPED <test>` and passes (`LISTEN_MPV` overrides the path).

use listen_player::{MpvOptions, Player, PlayerEvent, Track};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::mpsc::UnboundedReceiver;

fn mpv_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("LISTEN_MPV") {
        return Some(p.into());
    }
    std::process::Command::new("mpv").arg("--version").output().ok()?;
    Some("mpv".into())
}

/// Writes a mono 16-bit PCM WAV with a sine tone.
fn write_wav(path: &Path, secs: f32, freq: f32) {
    let rate = 8000u32;
    let n = (secs * rate as f32) as u32;
    let mut data = Vec::with_capacity(44 + n as usize * 2);
    let push32 = |d: &mut Vec<u8>, v: u32| d.extend_from_slice(&v.to_le_bytes());
    data.extend_from_slice(b"RIFF");
    push32(&mut data, 36 + n * 2);
    data.extend_from_slice(b"WAVEfmt ");
    push32(&mut data, 16);
    data.extend_from_slice(&1u16.to_le_bytes()); // PCM
    data.extend_from_slice(&1u16.to_le_bytes()); // mono
    push32(&mut data, rate);
    push32(&mut data, rate * 2);
    data.extend_from_slice(&2u16.to_le_bytes());
    data.extend_from_slice(&16u16.to_le_bytes());
    data.extend_from_slice(b"data");
    push32(&mut data, n * 2);
    for i in 0..n {
        let s = (i as f32 / rate as f32 * freq * std::f32::consts::TAU).sin();
        data.extend_from_slice(&((s * 8000.0) as i16).to_le_bytes());
    }
    std::fs::write(path, data).unwrap();
}

async fn wait_for(rx: &mut UnboundedReceiver<PlayerEvent>, want: &PlayerEvent) -> Vec<PlayerEvent> {
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let ev = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {want:?}; saw {seen:?}"))
            .expect("player events closed");
        let done = &ev == want;
        seen.push(ev);
        if done {
            return seen;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn two_slot_gapless_playback() {
    let Some(binary) = mpv_binary() else {
        eprintln!("SKIPPED two_slot_gapless_playback: mpv not found");
        return;
    };
    let dir = std::env::temp_dir().join(format!("listen-player-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let files: Vec<PathBuf> = (0..3).map(|i| dir.join(format!("t{i}.wav"))).collect();
    for (i, f) in files.iter().enumerate() {
        write_wav(f, 1.0, 330.0 + 110.0 * i as f32);
    }
    let track = |i: usize| Track::url(files[i].to_string_lossy());

    let opts = MpvOptions { binary, null_audio: true, ..Default::default() };
    let (player, mut rx) = Player::spawn(&opts).await.expect("mpv starts");

    player.play(&track(0), Some(&track(1))).await.unwrap();
    wait_for(&mut rx, &PlayerEvent::Paused(false)).await;

    // mpv moves to the prefetched second file on its own…
    let seen = wait_for(&mut rx, &PlayerEvent::Advanced).await;
    let whole =
        |e: &PlayerEvent| matches!(e, PlayerEvent::Finished { length: Some(l), .. } if l.as_secs() == 1);
    assert!(seen.iter().any(whole), "{seen:?}");
    // …and the app then rotates the slots, queueing the third file.
    player.advanced(Some(&track(2))).await.unwrap();
    wait_for(&mut rx, &PlayerEvent::Advanced).await;
    player.advanced(None).await.unwrap();

    // After the last file the queue ends.
    wait_for(&mut rx, &PlayerEvent::Ended).await;

    player.mpv().command(serde_json::json!(["quit"])).await.ok();
    std::fs::remove_dir_all(dir).ok();
}

/// A failed load gives one Error, no advance to the prefetched entry, and `play` works after it.
#[tokio::test(flavor = "multi_thread")]
async fn failed_track_is_reported_once_without_advancing() {
    let Some(binary) = mpv_binary() else {
        eprintln!("SKIPPED failed_track_is_reported_once_without_advancing: mpv not found");
        return;
    };
    let dir = std::env::temp_dir().join(format!("listen-player-fail-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let good = dir.join("good.wav");
    write_wav(&good, 1.0, 440.0);
    let bad = Track::url(dir.join("missing.mp3").to_string_lossy());
    let good = Track::url(good.to_string_lossy());

    let opts = MpvOptions { binary, null_audio: true, ..Default::default() };
    let (player, mut rx) = Player::spawn(&opts).await.expect("mpv starts");
    player.play(&bad, Some(&good)).await.unwrap();

    // Collect everything for a few seconds (the good file would have ended by then).
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        seen.push(ev);
    }
    let errors = seen.iter().filter(|e| matches!(e, PlayerEvent::Error(_))).count();
    assert_eq!(errors, 1, "one error expected: {seen:?}");
    assert!(!seen.contains(&PlayerEvent::Advanced), "no advance after a failure: {seen:?}");
    assert!(!seen.contains(&PlayerEvent::Ended), "no 'ended' after a failure: {seen:?}");

    // The app's retry/skip: a new play works and advances normally.
    let other = dir.join("other.wav");
    write_wav(&other, 1.0, 550.0);
    player.play(&good, Some(&Track::url(other.to_string_lossy()))).await.unwrap();
    wait_for(&mut rx, &PlayerEvent::Advanced).await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A voice clip (other sample rate, per-file options) in the next slot advances like a track.
#[tokio::test(flavor = "multi_thread")]
async fn voice_clip_between_songs() {
    let Some(binary) = mpv_binary() else {
        eprintln!("SKIPPED voice_clip_between_songs: mpv not found");
        return;
    };
    let dir = std::env::temp_dir().join(format!("listen-player-clip-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (a, clip, b) = (dir.join("a.wav"), dir.join("clip.wav"), dir.join("b.wav"));
    write_wav(&a, 1.0, 330.0);
    write_wav(&clip, 0.8, 200.0);
    write_wav(&b, 1.0, 440.0);

    let opts = MpvOptions { binary, null_audio: true, ..Default::default() };
    let (player, mut rx) = Player::spawn(&opts).await.expect("mpv starts");
    player.play(&Track::url(a.to_string_lossy()), None).await.unwrap();
    wait_for(&mut rx, &PlayerEvent::Paused(false)).await;
    // Arm the clip while the song plays, then the next song once it airs.
    player.set_next(Some(&Track::voice_clip(clip.to_string_lossy()))).await.unwrap();
    wait_for(&mut rx, &PlayerEvent::Advanced).await;
    let path = player.mpv().get_property("path").await.unwrap();
    assert!(path.as_str().is_some_and(|p| p.ends_with("clip.wav")), "clip airs: {path}");
    player.advanced(Some(&Track::url(b.to_string_lossy()))).await.unwrap();
    wait_for(&mut rx, &PlayerEvent::Advanced).await;
    // The filter chain is back after the clip (per-file options are local).
    let path = player.mpv().get_property("path").await.unwrap();
    assert!(path.as_str().is_some_and(|p| p.ends_with("b.wav")), "song after clip: {path}");
    player.advanced(None).await.unwrap();
    wait_for(&mut rx, &PlayerEvent::Ended).await;
    player.mpv().command(serde_json::json!(["quit"])).await.ok();
    std::fs::remove_dir_all(dir).ok();
}

/// Clearing the next slot right after a gapless switch (before `advanced`) keeps the new song.
#[tokio::test(flavor = "multi_thread")]
async fn clearing_the_next_slot_right_after_a_switch_keeps_the_new_song() {
    let Some(binary) = mpv_binary() else {
        eprintln!("SKIPPED clearing_the_next_slot_right_after_a_switch_keeps_the_new_song: mpv not found");
        return;
    };
    let dir = std::env::temp_dir().join(format!("listen-player-race-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (a, b) = (dir.join("a.wav"), dir.join("b.wav"));
    write_wav(&a, 0.6, 330.0);
    write_wav(&b, 3.0, 440.0);
    let opts = MpvOptions { binary, null_audio: true, ..Default::default() };
    let (player, mut rx) = Player::spawn(&opts).await.expect("mpv starts");
    player.play(&Track::url(a.to_string_lossy()), Some(&Track::url(b.to_string_lossy()))).await.unwrap();
    wait_for(&mut rx, &PlayerEvent::Advanced).await;
    // The "set_next(None)" lands before `advanced` dropped entry 0.
    player.set_next(None).await.unwrap();
    player.advanced(None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let path = player.mpv().get_property("path").await.unwrap();
    assert!(path.as_str().is_some_and(|p| p.ends_with("b.wav")), "b keeps playing: {path}");
    wait_for(&mut rx, &PlayerEvent::Ended).await;
    player.mpv().command(serde_json::json!(["quit"])).await.ok();
    std::fs::remove_dir_all(dir).ok();
}

/// A stop right after a play (its events still queued) is no "queue ended"; a natural end still is.
#[tokio::test(flavor = "multi_thread")]
async fn stop_right_after_play_is_no_queue_end() {
    let Some(binary) = mpv_binary() else {
        eprintln!("SKIPPED stop_right_after_play_is_no_queue_end: mpv not found");
        return;
    };
    let dir = std::env::temp_dir().join(format!("listen-player-stop-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let long = dir.join("long.wav");
    write_wav(&long, 5.0, 440.0);
    let short = dir.join("short.wav");
    write_wav(&short, 0.5, 550.0);

    let opts = MpvOptions { binary, null_audio: true, ..Default::default() };
    let (player, mut rx) = Player::spawn(&opts).await.expect("mpv starts");
    for _ in 0..5 {
        player.play(&Track::url(long.to_string_lossy()), None).await.unwrap();
        player.stop().await.unwrap();
    }
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1500);
    while let Ok(Some(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        seen.push(ev);
    }
    assert!(!seen.contains(&PlayerEvent::Ended), "a stop is no 'ended': {seen:?}");

    player.play(&Track::url(short.to_string_lossy()), None).await.unwrap();
    wait_for(&mut rx, &PlayerEvent::Ended).await;

    player.mpv().command(serde_json::json!(["quit"])).await.ok();
    std::fs::remove_dir_all(dir).ok();
}

/// The device list is mpv's `audio-device-list`: more than the `auto` entry where the machine has outputs.
#[tokio::test(flavor = "multi_thread")]
async fn audio_devices_come_from_mpv() {
    let Some(binary) = mpv_binary() else {
        eprintln!("SKIPPED audio_devices_come_from_mpv: mpv not found");
        return;
    };
    let opts = MpvOptions { binary, null_audio: true, ..Default::default() };
    let (player, _rx) = Player::spawn(&opts).await.expect("mpv starts");
    let devices = player.audio_devices().await.expect("the list is readable");
    eprintln!("devices: {devices:?}");
    assert!(devices.iter().any(|(n, _)| n == "auto"), "auto is always listed: {devices:?}");
    player.mpv().command(serde_json::json!(["quit"])).await.ok();
}

/// How a [`server`] answers its first requests.
#[derive(Clone, Copy)]
enum Cut {
    /// The audio stops in the middle and the connection is closed. No length was given.
    Audio,
    /// Text comes instead of audio.
    Text,
}

/// A server that sends no length, as for a transcoded song: the first `cuts` answers are cut, the rest is
/// complete. Returns its address and how often it was asked.
fn server(audio: Vec<u8>, cut: Cut, cuts: usize) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/song", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let asked = requests.clone();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(mut client) = client else { return };
            let n = asked.fetch_add(1, Ordering::SeqCst);
            let mut lines = BufReader::new(client.try_clone().unwrap()).lines();
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            let body: &[u8] = match cut {
                _ if n >= cuts => &audio,
                Cut::Audio => &audio[..audio.len() / 2],
                Cut::Text => b"no such song",
            };
            let head = "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n";
            let _ = client.write_all(head.as_bytes()).and_then(|()| client.write_all(body));
        }
    });
    (url, requests)
}

/// An answer without a length that ends early must not be asked for again and again.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_without_a_length_is_asked_for_once() {
    let Some(binary) = mpv_binary() else {
        eprintln!("SKIPPED a_stream_without_a_length_is_asked_for_once: mpv not found");
        return;
    };
    let wav = std::env::temp_dir().join(format!("listen-player-cut-{}.wav", std::process::id()));
    write_wav(&wav, 4.0, 440.0);
    let audio = std::fs::read(&wav).unwrap();
    std::fs::remove_file(&wav).ok();
    let opts = MpvOptions { binary, null_audio: true, ..Default::default() };
    let (player, mut rx) = Player::spawn(&opts).await.expect("mpv starts");

    let (url, requests) = server(audio.clone(), Cut::Text, usize::MAX);
    player.play(&Track::url(&url), None).await.unwrap();
    let error = async { while !matches!(rx.recv().await, Some(PlayerEvent::Error(_))) {} };
    tokio::time::timeout(Duration::from_secs(10), error).await.expect("reported as a failure");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    let (url, requests) = server(audio, Cut::Audio, 1);
    player.play(&Track::url(&url), None).await.unwrap();
    let seen = wait_for(&mut rx, &PlayerEvent::Ended).await;
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let guessed =
        |e: &PlayerEvent| matches!(e, PlayerEvent::Finished { at, length: None } if at.as_secs() < 3);
    assert!(seen.iter().any(guessed), "its length is a guess: {seen:?}");

    // Asked again from there, it goes on there although the server cannot start in the middle.
    player.play_from(&Track::url(&url), None, Some(Duration::from_secs(2))).await.unwrap();
    let seen = wait_for(&mut rx, &PlayerEvent::Ended).await;
    let first = seen.iter().find_map(|e| if let PlayerEvent::Position(p) = e { Some(*p) } else { None });
    assert!(first.is_some_and(|p| p >= Duration::from_millis(1900)), "{seen:?}");
    player.mpv().command(serde_json::json!(["quit"])).await.ok();
}

/// mpv tells of `idle-active` only what it finds when it looks: a stop with a load right behind it can go by
/// without a word. The end of the new song still has to be reported.
#[tokio::test(flavor = "multi_thread")]
async fn the_end_is_reported_after_a_stop_with_a_new_song_right_behind_it() {
    let Some(binary) = mpv_binary() else {
        eprintln!("SKIPPED the_end_is_reported_after_a_stop_with_a_new_song_right_behind_it: mpv not found");
        return;
    };
    let dir = std::env::temp_dir().join(format!("listen-player-restart-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (long, short) = (dir.join("long.wav"), dir.join("short.wav"));
    write_wav(&long, 20.0, 330.0);
    write_wav(&short, 0.5, 440.0);
    let (long, short) = (Track::url(long.to_string_lossy()), Track::url(short.to_string_lossy()));

    let opts = MpvOptions { binary, null_audio: true, ..Default::default() };
    let (player, mut rx) = Player::spawn(&opts).await.expect("mpv starts");
    for round in 0..5 {
        eprintln!("round {round}");
        player.play(&long, None).await.unwrap();
        wait_for(&mut rx, &PlayerEvent::Restarted).await;
        player.stop().await.unwrap();
        player.play(&short, None).await.unwrap();
        wait_for(&mut rx, &PlayerEvent::Ended).await;
        assert!(player.is_idle());
    }
    let _ = std::fs::remove_dir_all(&dir);
}
