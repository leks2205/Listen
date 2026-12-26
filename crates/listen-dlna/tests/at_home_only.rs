//! `plain_http_at_home_only`: the proxy fetches nothing from a public address over plain http. A file of its own,
//! because it holds for the whole process.

use listen_dlna::{Proxy, Source};

#[tokio::test]
async fn the_proxy_fetches_plain_http_only_at_home() {
    listen_source::plain_http_at_home_only();
    let start = || async { Proxy::start("127.0.0.1:0".parse().unwrap()).await.unwrap() };
    let (origin, proxy) = (start().await, start().await);
    let path = std::env::temp_dir().join(format!("listen-at-home-{}.mp3", std::process::id()));
    std::fs::write(&path, [7u8; 1000]).unwrap();
    let home = origin.register(Source::File { path: path.clone() }, "song.mp3");
    let get = |url: String| {
        let url = proxy.register(Source::Remote { url, headers: Vec::new() }, "song.mp3");
        async move { reqwest::Client::new().get(url).send().await.unwrap() }
    };
    assert_eq!(get(home).await.bytes().await.unwrap().len(), 1000);
    let started = std::time::Instant::now();
    assert_eq!(get("http://192.0.2.1/song.mp3?t=secret".into()).await.status(), 502);
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "nothing was tried");
    let _ = std::fs::remove_file(path);
}
