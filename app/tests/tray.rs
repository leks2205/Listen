//! The Linux tray icon: it leaves the tray with its setting, comes back once, and appears when the desktop's
//! tray starts after Listen. Runs on a D-Bus
//! daemon and a tray host of its own, so the desktop's tray is never touched.
#![cfg(target_os = "linux")]

use iced::futures::StreamExt;
use listen::app::Message;
use listen::tray::{TrayHandle, TrayMsg};
use std::io::BufRead;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Ended with the test, also when that fails.
struct Daemon(std::process::Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The part of a tray host an icon talks to.
struct Watcher(Arc<Mutex<Vec<String>>>);

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    fn register_status_notifier_item(&self, service: String) {
        self.0.lock().unwrap().push(service);
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }
}

type Icon = (iced::futures::stream::BoxStream<'static, Message>, TrayHandle);

/// What the app does with the setting on: runs the subscription until the icon is there.
async fn switch_on() -> Icon {
    let recipe = iced::advanced::subscription::into_recipes(listen::tray::subscription()).remove(0);
    let mut stream = recipe.stream(iced::futures::stream::pending().boxed());
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next()).await.expect("no tray in time");
    let Some(Message::Tray(TrayMsg::Ready(handle))) = first else { panic!("{first:?}") };
    (stream, handle)
}

async fn next(stream: &mut (impl StreamExt<Item = Message> + Unpin)) -> Message {
    let next = tokio::time::timeout(Duration::from_secs(5), stream.next()).await;
    next.expect("no answer in time").expect("the tray ended")
}

/// The registered icons whose program end still answers.
async fn icons(bus: &zbus::fdo::DBusProxy<'_>, registered: &Mutex<Vec<String>>) -> Vec<String> {
    let names = registered.lock().unwrap().clone();
    let mut alive = Vec::new();
    for name in names {
        if bus.name_has_owner(name.as_str().try_into().unwrap()).await.unwrap() {
            alive.push(name);
        }
    }
    alive
}

#[tokio::test(flavor = "multi_thread")]
async fn the_icon_leaves_with_its_setting_and_comes_back_once() {
    let mut daemon = Daemon(
        std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("dbus-daemon"),
    );
    let mut address = String::new();
    std::io::BufReader::new(daemon.0.stdout.take().unwrap()).read_line(&mut address).unwrap();
    // SAFETY: the only test of this binary, and nothing reads the environment yet.
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", address.trim()) };
    let registered = Arc::new(Mutex::new(Vec::new()));
    let host = zbus::connection::Builder::session()
        .unwrap()
        .name("org.kde.StatusNotifierWatcher")
        .unwrap()
        .serve_at("/StatusNotifierWatcher", Watcher(registered.clone()))
        .unwrap()
        .build()
        .await
        .unwrap();
    let bus = zbus::fdo::DBusProxy::new(&host).await.unwrap();

    // The app keeps the handle it got; only the subscription ends with the setting.
    let (stream, _kept) = switch_on().await;
    assert_eq!(icons(&bus, &registered).await.len(), 1);
    drop(stream);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(icons(&bus, &registered).await, Vec::<String>::new(), "off, but an icon stays");
    let (mut stream, _kept) = switch_on().await;
    assert_eq!(icons(&bus, &registered).await.len(), 1, "one icon after off and on");

    // The desktop's tray ends (a new desktop shell) and starts again.
    const NAME: &str = "org.kde.StatusNotifierWatcher";
    for started_without in [false, true] {
        if started_without {
            drop(stream);
            let recipe = iced::advanced::subscription::into_recipes(listen::tray::subscription()).remove(0);
            stream = recipe.stream(iced::futures::stream::pending().boxed());
        } else {
            host.release_name(NAME).await.unwrap();
        }
        let gone = next(&mut stream).await;
        assert!(matches!(gone, Message::Tray(TrayMsg::Unavailable)), "{gone:?}");
        registered.lock().unwrap().clear();
        host.request_name(NAME).await.unwrap();
        let back = next(&mut stream).await;
        assert!(matches!(back, Message::Tray(TrayMsg::Ready(_))), "{back:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(icons(&bus, &registered).await.len(), 1, "started without a tray: {started_without}");
        host.release_name(NAME).await.unwrap();
        if !started_without {
            let gone = next(&mut stream).await;
            assert!(matches!(gone, Message::Tray(TrayMsg::Unavailable)), "{gone:?}");
        }
    }
}
