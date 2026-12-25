//! Starting Listen while it already runs: it hands over and leaves, and the running one keeps its log.
#![cfg(unix)]

use listen::single_instance::socket_path;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::process::Command;

#[test]
fn a_second_start_leaves_the_log_of_the_running_listen_alone() {
    let home = std::env::temp_dir().join(format!("listen-second-start-{}", std::process::id()));
    let (runtime, logs) = (home.join("run"), home.join("data/listen/logs"));
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("listen.log"), "the running one").unwrap();
    std::fs::write(logs.join("mpv.log"), "its player").unwrap();
    // The running Listen.
    let running = UnixListener::bind(socket_path(&runtime)).unwrap();
    let asked = std::thread::spawn(move || {
        let (mut stream, _) = running.accept().unwrap();
        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).unwrap();
        stream.write_all(b"ok\n").unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    });

    let second = Command::new(env!("CARGO_BIN_EXE_listen"))
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .output()
        .unwrap();

    assert!(second.status.success(), "{second:?}");
    assert_eq!(asked.join().unwrap(), "show\n");
    assert_eq!(std::fs::read_to_string(logs.join("listen.log")).unwrap(), "the running one");
    assert_eq!(std::fs::read_to_string(logs.join("mpv.log")).unwrap(), "its player");
    assert_eq!(std::fs::read_dir(&logs).unwrap().count(), 2, "no other log file");
    std::fs::remove_dir_all(home).ok();
}
