//! `plain_http_at_home_only`: no password and no token goes to a public address over plain http. A file of its
//! own, because it holds for the whole process.

use listen_core::model::ServerId;
use listen_jellyfin::{Jellyfin, Options, TOKEN_PREFIX, quick_connect};

#[tokio::test]
async fn no_sign_in_goes_to_a_public_address_over_plain_http() {
    listen_source::plain_http_at_home_only();
    let started = std::time::Instant::now();
    // An address of a network that exists only in documents.
    let (url, options) = ("http://192.0.2.1:8096", Options::default());
    let sign_in = |secret: String| async move {
        Jellyfin::connect(ServerId("j".into()), url, "tester", &secret).await.err()
    };
    let refused = [
        sign_in("secret".into()).await,
        sign_in(format!("{TOKEN_PREFIX}token")).await,
        quick_connect::initiate(url, "d", options).await.err(),
        quick_connect::is_approved(url, "d", "s", options).await.err(),
        quick_connect::authenticate(url, "d", "s", options).await.err(),
    ];
    for e in refused {
        let e = e.expect("refused").to_string();
        assert!(e.contains(listen_source::PUBLIC_HTTP), "{e}");
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "nothing was tried");
}
