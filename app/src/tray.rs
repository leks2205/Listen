//! System tray icon (StatusNotifierItem via `ksni`; GNOME needs the AppIndicator extension), with
//! Feishin's menu. The entries and their commands come from `tray_menu`, shared with the Windows tray
//! (`tray_win.rs`, not compiled on Linux): add or change an entry there, not here.

use crate::app::Message;
use iced::Subscription;
use iced::futures::{SinkExt, Stream, StreamExt, channel::mpsc};
use ksni::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};

pub use crate::tray_menu::TrayCmd;
use crate::tray_menu::menu;

/// The app icon (rendered from `packaging/io.github.leks2205.Listen.svg`) at 64 and
/// 32 px, as ARGB32 in network byte order.
fn tray_pixmaps() -> &'static Vec<ksni::Icon> {
    static ICONS: std::sync::OnceLock<Vec<ksni::Icon>> = std::sync::OnceLock::new();
    ICONS.get_or_init(|| {
        let Ok(img) = image::load_from_memory(include_bytes!("../../packaging/windows/tray-64.png")) else {
            return Vec::new();
        };
        let img = img.to_rgba8();
        [64, 32]
            .into_iter()
            .map(|size| {
                let px = image::imageops::resize(&img, size, size, image::imageops::FilterType::Lanczos3);
                let data = px.pixels().flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
                ksni::Icon { width: size as i32, height: size as i32, data }
            })
            .collect()
    })
}

enum Event {
    Command(TrayCmd),
    /// Whether the desktop has a tray: it can start after Listen, or start anew with the desktop's shell.
    Host(bool),
}

struct ListenTray {
    tx: mpsc::UnboundedSender<Event>,
    playing: bool,
    title: String,
}

impl ksni::Tray for ListenTray {
    fn id(&self) -> String {
        listen_core::config::APP_ID.into()
    }
    fn title(&self) -> String {
        "Listen".into()
    }
    // A pixmap, not a theme icon name: Plasma caches theme icons until re-login.
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        tray_pixmaps().clone()
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip { title: "Listen".into(), description: self.title.clone(), ..Default::default() }
    }
    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.tx.unbounded_send(Event::Command(TrayCmd::Toggle));
    }
    fn watcher_online(&self) {
        let _ = self.tx.unbounded_send(Event::Host(true));
    }
    fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
        tracing::info!("no tray on this desktop for now: {reason:?}");
        let _ = self.tx.unbounded_send(Event::Host(false));
        true
    }
    fn menu(&self) -> Vec<MenuItem<Self>> {
        let item = |label: &str, cmd: TrayCmd| -> MenuItem<Self> {
            StandardItem {
                label: crate::i18n::tr(label).into(),
                activate: Box::new(move |t: &mut Self| {
                    let _ = t.tx.unbounded_send(Event::Command(cmd));
                }),
                ..Default::default()
            }
            .into()
        };
        menu(self.playing)
            .into_iter()
            .map(|entry| match entry {
                Some((label, cmd)) => item(label, cmd),
                None => MenuItem::Separator,
            })
            .collect()
    }
}

/// Handle for updating the tray from the app.
#[derive(Clone)]
pub struct TrayHandle(ksni::Handle<ListenTray>);

impl std::fmt::Debug for TrayHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrayHandle")
    }
}

impl TrayHandle {
    pub async fn set(self, playing: bool, title: String) {
        self.0
            .update(move |t| {
                t.playing = playing;
                t.title = title;
            })
            .await;
    }

    /// Takes the icon out of the tray.
    pub fn close(&self) {
        drop(self.0.shutdown());
    }
}

#[derive(Debug, Clone)]
pub enum TrayMsg {
    Ready(TrayHandle),
    Command(TrayCmd),
    /// No tray host on the desktop. `Ready` follows when one starts.
    Unavailable,
}

pub fn subscription() -> Subscription<Message> {
    Subscription::run(worker)
}

/// Ends the icon with its subscription (the "Tray icon" setting switched off).
struct CloseOnDrop(TrayHandle);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

fn worker() -> impl Stream<Item = Message> {
    iced::stream::channel(16, async move |mut out: mpsc::Sender<Message>| {
        let (tx, mut rx) = mpsc::unbounded();
        let tray = ListenTray { tx, playing: false, title: String::new() };
        // A desktop that is still starting has no tray yet: the icon waits for it.
        match tray.assume_sni_available(true).spawn().await {
            Ok(handle) => {
                let handle = TrayHandle(handle);
                let _icon = CloseOnDrop(handle.clone());
                // An event before this says that there is no tray.
                let mut next = rx.try_recv().ok().or(Some(Event::Host(true)));
                while let Some(event) = next {
                    let msg = match event {
                        Event::Command(cmd) => TrayMsg::Command(cmd),
                        Event::Host(true) => TrayMsg::Ready(handle.clone()),
                        Event::Host(false) => TrayMsg::Unavailable,
                    };
                    if out.send(Message::Tray(msg)).await.is_err() {
                        break;
                    }
                    next = rx.next().await;
                }
            }
            Err(e) => {
                tracing::info!("tray unavailable: {e}");
                let _ = out.send(Message::Tray(TrayMsg::Unavailable)).await;
            }
        }
        std::future::pending::<()>().await;
    })
}
