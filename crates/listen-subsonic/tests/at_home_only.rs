//! `plain_http_at_home_only`: an http server in the home network works, a public address gets nothing. A file of
//! its own, because it holds for the whole process.

use listen_core::model::ServerId;
use listen_source::MusicSource;
use listen_subsonic::Subsonic;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const PING: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1"}}"#;
/// An address of a network that exists only in documents.
const PUBLIC: &str = "192.0.2.1";

/// A server that sends every request on to `to`, if there is one. Counts its requests.
async fn server(to: Arc<Mutex<Option<String>>>) -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (port, seen) = (listener.local_addr().unwrap().port(), Arc::new(AtomicUsize::new(0)));
    let count = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 8192];
            let _ = socket.read(&mut buf).await;
            count.fetch_add(1, SeqCst);
            let answer = match &*to.lock().unwrap() {
                Some(to) => format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                None => format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PING}",
                    PING.len()
                ),
            };
            let _ = socket.write_all(answer.as_bytes()).await;
        }
    });
    (port, seen)
}

async fn ping(url: &str) -> Result<(), String> {
    let s = Subsonic::new(ServerId("s".into()), url, "tester", "secret").map_err(|e| e.to_string())?;
    s.ping().await.map_err(|e| e.to_string())
}

#[tokio::test]
async fn plain_http_stays_at_home() {
    listen_source::plain_http_at_home_only();
    let to = Arc::new(Mutex::new(None));
    let (port, seen) = server(to.clone()).await;
    // By address and by name.
    for host in ["127.0.0.1", "localhost"] {
        assert_eq!(ping(&format!("http://{host}:{port}")).await, Ok(()), "{host}");
    }
    assert_eq!(seen.load(SeqCst), 2);

    let started = std::time::Instant::now();
    let refused = |r: Result<(), String>| {
        let e = r.unwrap_err();
        assert!(e.contains(listen_source::PUBLIC_HTTP), "{e}");
    };
    refused(ping(&format!("http://{PUBLIC}/")).await);
    refused(ping("http://3221225985/").await); // the same address in another spelling
    // The server at home sends the request on to a public address.
    *to.lock().unwrap() = Some(format!("http://{PUBLIC}/rest/ping"));
    refused(ping(&format!("http://127.0.0.1:{port}")).await);
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "nothing was tried");
    // Inside the network it may.
    let (other, seen) = server(Arc::default()).await;
    *to.lock().unwrap() = Some(format!("http://localhost:{other}/rest/ping"));
    assert_eq!(ping(&format!("http://127.0.0.1:{port}")).await, Ok(()));
    assert_eq!(seen.load(SeqCst), 1);
}
