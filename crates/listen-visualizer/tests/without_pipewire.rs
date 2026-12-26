#![cfg(target_os = "linux")]
//! Without PipeWire's programs the capture ends with a reason instead of waiting for a stream for ever.
use listen_visualizer::capture;
use std::time::Duration;

/// One test only: it empties `PATH` for the whole process.
#[tokio::test]
async fn capture_says_that_its_helper_programs_are_missing() {
    // SAFETY: the only test of this program, on the only thread that has started anything yet.
    unsafe { std::env::set_var("PATH", "") };
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let ended = tokio::time::timeout(Duration::from_secs(5), capture::pipewire_many(&["Listen"], tx)).await;
    let reason = ended.expect("it waits for ever").unwrap_err();
    assert!(reason.contains("pw-dump") && reason.contains("pipewire-utils"), "{reason}");
    assert_eq!(capture::find_stream("Listen").await, None);
}
