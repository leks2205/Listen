//! Jellyfin has one token per device: a second sign-in with a password ends the first. Connecting again must
//! not break the connection that is in use.

use listen_core::model::ServerId;
use listen_jellyfin::Jellyfin;
use listen_source::{MusicSource, SourceError};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The number of sign-ins; the last one's token is the only valid one. `None`: the server is not working.
type SignIns = Arc<Mutex<Option<u32>>>;

async fn server() -> (String, SignIns) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let sign_ins: SignIns = Arc::new(Mutex::new(Some(0)));
    let state = sign_ins.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = String::new();
            let mut buf = [0u8; 4096];
            while !request.contains("\r\n\r\n") || (request.starts_with("POST") && !request.ends_with('}')) {
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                request.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            let (status, body) = {
                let mut state = state.lock().unwrap();
                match state.as_mut() {
                    None => (503, String::new()),
                    Some(n) if request.starts_with("POST /Users/AuthenticateByName") => {
                        if request.contains(r#""Pw":"right""#) {
                            *n += 1;
                            (200, format!(r#"{{"AccessToken":"tok{n}","User":{{"Id":"u"}}}}"#))
                        } else {
                            (401, String::new())
                        }
                    }
                    Some(n) if request.contains(&format!(r#"Token="tok{n}""#)) => {
                        (200, r#"{"Id":"u"}"#.into())
                    }
                    Some(_) => (401, String::new()),
                }
            };
            let answer = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(answer.as_bytes()).await;
        }
    });
    (base, sign_ins)
}

async fn connect(base: &str, password: &str) -> Result<Jellyfin, SourceError> {
    Jellyfin::connect(ServerId("jf".into()), base, "tester", password).await
}

#[tokio::test]
async fn connecting_again_keeps_the_connection_in_use() {
    let (base, sign_ins) = server().await;
    let first = connect(&base, "right").await.unwrap();
    let again = connect(&base, "right").await.unwrap();
    first.ping().await.expect("still signed in");
    again.ping().await.unwrap();
    assert_eq!(*sign_ins.lock().unwrap(), Some(1));

    // A server that does not work just now, and a wrong password, end nothing either.
    *sign_ins.lock().unwrap() = None;
    assert!(connect(&base, "right").await.is_err());
    *sign_ins.lock().unwrap() = Some(1);
    assert!(matches!(connect(&base, "wrong").await, Err(SourceError::Auth(_))));
    first.ping().await.expect("still signed in");

    // The server ended the session: the password signs in anew.
    *sign_ins.lock().unwrap() = Some(5);
    connect(&base, "right").await.unwrap().ping().await.unwrap();
    assert_eq!(*sign_ins.lock().unwrap(), Some(6));
}
