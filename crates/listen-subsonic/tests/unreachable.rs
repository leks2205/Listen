//! Why a server can't be reached is said in the error, without its address or a secret; a redirect is
//! followed unless it leaves the encryption.

use listen_core::model::ServerId;
use listen_source::{MusicSource, SourceError};
use listen_subsonic::Subsonic;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The text of a failed sign-in at `url`.
async fn refusal(url: &str) -> String {
    let s = Subsonic::new(ServerId("s".into()), url, "tester", "geheim").unwrap();
    let result = s.ping().await;
    let Err(e @ SourceError::Network(_)) = result else { panic!("{result:?}") };
    let text = e.to_string();
    let secrets = ["127.0.0.1", "://", "tester", "geheim"];
    assert!(!secrets.iter().any(|s| text.contains(s)), "{text}");
    text
}

/// A server that answers every request with `answer`.
async fn server(answer: String) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut buf = [0u8; 8192];
            let _ = socket.read(&mut buf).await;
            let _ = socket.write_all(answer.as_bytes()).await;
        }
    });
    port
}

/// A port nobody listens on.
async fn closed() -> u16 {
    tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port()
}

fn redirect(to: &str) -> String {
    format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )
}

#[tokio::test]
async fn the_error_says_why_the_server_is_not_reached() {
    let refused = "network error: error sending request: Connection refused";
    assert_eq!(refusal(&format!("http://127.0.0.1:{}", closed().await)).await, refused);
    // https at an address that speaks http.
    let plain = server("HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n".into()).await;
    let text = refusal(&format!("https://127.0.0.1:{plain}")).await;
    assert_eq!(
        text,
        "network error: error sending request: received corrupt message of type InvalidContentType"
    );
    // It hangs up without an answer.
    let silent = server(String::new()).await;
    let text = refusal(&format!("http://127.0.0.1:{silent}")).await;
    assert!(text.starts_with("network error: error sending request: "), "{text}");
}

#[tokio::test]
async fn redirects_of_an_http_server_are_followed() {
    // To another http address, and to https: there nobody listens.
    for scheme in ["http", "https"] {
        let from = server(redirect(&format!("{scheme}://127.0.0.1:{}/", closed().await))).await;
        let text = refusal(&format!("http://127.0.0.1:{from}")).await;
        assert_eq!(text, "network error: error sending request: Connection refused");
    }
}
