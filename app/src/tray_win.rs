//! Windows tray icon (`tray-icon`), same shape as the Linux `tray` module: Feishin's
//! menu (entries and commands from `tray_menu`, shared with the Linux tray: add or change an entry
//! there, not here), and a click on the icon toggles the window. The icon runs on its own thread
//! with a Win32 message loop (required on the creating thread); the app talks to it
//! through a channel.

use crate::app::Message;
use iced::Subscription;
use iced::futures::{SinkExt, Stream, StreamExt, channel::mpsc};
use std::sync::{Arc, Mutex, Once, mpsc as std_mpsc};
use std::time::Duration;
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::UI::WindowsAndMessaging as wm;

pub use crate::tray_menu::TrayCmd;
use crate::tray_menu::menu as tray_menu;

/// The 64 px app icon (rendered from `packaging/io.github.leks2205.Listen.svg`).
const ICON_PNG: &[u8] = include_bytes!("../../packaging/windows/tray-64.png");

fn icon() -> Option<tray_icon::Icon> {
    let img = image::load_from_memory_with_format(ICON_PNG, image::ImageFormat::Png).ok()?.into_rgba8();
    let (w, h) = img.dimensions();
    tray_icon::Icon::from_rgba(img.into_raw(), w, h).ok()
}

/// Handle for updating the tray from the app.
#[derive(Clone)]
pub struct TrayHandle {
    updates: std_mpsc::Sender<(bool, String)>,
    thread_id: u32,
    /// Closes when the tray thread has ended.
    ended: Arc<Mutex<std_mpsc::Receiver<()>>>,
}

impl std::fmt::Debug for TrayHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrayHandle")
    }
}

impl TrayHandle {
    pub async fn set(self, playing: bool, title: String) {
        if self.updates.send((playing, title)).is_ok() {
            // SAFETY: plain Win32 call; a thread that is gone just fails.
            unsafe { wm::PostThreadMessageW(self.thread_id, wm::WM_APP, 0, 0) };
        }
    }

    /// Takes the icon out of the tray and waits (briefly) until it is gone: Windows keeps the icon of
    /// a process that ended without removing it until the mouse passes over it.
    pub fn close(&self) {
        let ended = self.ended.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // Closed before (quitting does it twice): its id may belong to a thread of another program by now.
        if ended.try_recv() == Err(std_mpsc::TryRecvError::Disconnected) {
            return;
        }
        // SAFETY: plain Win32 call; a thread that is gone just fails.
        unsafe { wm::PostThreadMessageW(self.thread_id, wm::WM_QUIT, 0, 0) };
        let _ = ended.recv_timeout(Duration::from_millis(500));
    }
}

/// Where the icon there is now sends its clicks: the crate takes its event handlers only once per
/// process, but the icon can be switched off and on.
struct Clicks {
    commands: mpsc::UnboundedSender<TrayCmd>,
    entries: Vec<(MenuId, TrayCmd)>,
}

static CLICKS: Mutex<Option<Clicks>> = Mutex::new(None);

fn clicked(command: impl Fn(&Clicks) -> Option<TrayCmd>) {
    let clicks = CLICKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(clicks) = clicks.as_ref()
        && let Some(cmd) = command(clicks)
    {
        let _ = clicks.commands.unbounded_send(cmd);
    }
}

fn install_click_handlers() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        MenuEvent::set_event_handler(Some(|event: MenuEvent| {
            clicked(|c| c.entries.iter().find(|(id, _)| *id == event.id).map(|(_, cmd)| *cmd));
        }));
        TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                clicked(|_| Some(TrayCmd::Toggle));
            }
        }));
    });
}

#[derive(Debug, Clone)]
pub enum TrayMsg {
    Ready(TrayHandle),
    Command(TrayCmd),
    /// The tray icon couldn't be created.
    Unavailable,
}

fn run_thread(
    commands: mpsc::UnboundedSender<TrayCmd>,
    updates: std_mpsc::Receiver<(bool, String)>,
    ready: std_mpsc::Sender<Result<u32, String>>,
    // Dropped when the thread ends (see `TrayHandle::close`).
    _ended: std_mpsc::Sender<()>,
) {
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    let menu = Menu::new();
    let items: Vec<(Option<MenuItem>, Option<TrayCmd>)> = tray_menu(false)
        .into_iter()
        .map(|entry| match entry {
            Some((label, cmd)) => (Some(MenuItem::new(crate::i18n::tr(label), true, None)), Some(cmd)),
            None => (None, None),
        })
        .collect();
    for (item, _) in &items {
        let added = match item {
            Some(item) => menu.append(item),
            None => menu.append(&PredefinedMenuItem::separator()),
        };
        if let Err(e) = added {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    }
    let entries = items.iter().filter_map(|(i, c)| Some((i.as_ref()?.id().clone(), (*c)?))).collect();
    *CLICKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Clicks { commands, entries });
    install_click_handlers();
    let mut builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("Listen");
    if let Some(icon) = icon() {
        builder = builder.with_icon(icon);
    }
    let tray = match builder.build() {
        Ok(t) => t,
        Err(e) => {
            let _ = ready.send(Err(e.to_string()));
            return;
        }
    };
    // SAFETY: plain Win32 calls; creating the queue before anyone posts to it.
    let thread_id = unsafe {
        let mut msg = std::mem::zeroed();
        wm::PeekMessageW(&mut msg, std::ptr::null_mut(), wm::WM_USER, wm::WM_USER, wm::PM_NOREMOVE);
        GetCurrentThreadId()
    };
    let _ = ready.send(Ok(thread_id));
    // SAFETY: the standard message loop; `msg` is only used by these calls.
    unsafe {
        let mut msg = std::mem::zeroed();
        while wm::GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if msg.hwnd.is_null() && msg.message == wm::WM_APP {
                while let Ok((playing, title)) = updates.try_recv() {
                    // Every label: the language can change too (first-start wizard).
                    for ((item, _), entry) in items.iter().zip(tray_menu(playing)) {
                        if let (Some(item), Some((label, _))) = (item, entry) {
                            item.set_text(crate::i18n::tr(label));
                        }
                    }
                    let tip =
                        if title.is_empty() { "Listen".to_string() } else { format!("Listen\n{title}") };
                    let _ = tray.set_tooltip(Some(tip));
                }
            } else {
                wm::TranslateMessage(&msg);
                wm::DispatchMessageW(&msg);
            }
        }
    }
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
        let (update_tx, update_rx) = std_mpsc::channel();
        let (ready_tx, ready_rx) = std_mpsc::channel();
        let (ended_tx, ended_rx) = std_mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("tray".into())
            .spawn(move || run_thread(tx, update_rx, ready_tx, ended_tx));
        let ready = match spawned {
            Ok(_) => tokio::task::spawn_blocking(move || ready_rx.recv()).await.ok().and_then(Result::ok),
            Err(e) => Some(Err(e.to_string())),
        };
        match ready {
            Some(Ok(thread_id)) => {
                let handle =
                    TrayHandle { updates: update_tx, thread_id, ended: Arc::new(Mutex::new(ended_rx)) };
                let _icon = CloseOnDrop(handle.clone());
                let _ = out.send(Message::Tray(TrayMsg::Ready(handle))).await;
                while let Some(cmd) = rx.next().await {
                    if out.send(Message::Tray(TrayMsg::Command(cmd))).await.is_err() {
                        break;
                    }
                }
            }
            other => {
                tracing::info!("tray unavailable: {:?}", other.and_then(Result::err));
                let _ = out.send(Message::Tray(TrayMsg::Unavailable)).await;
            }
        }
        std::future::pending::<()>().await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::HWND;

    /// The tray icon windows of this process.
    fn icons() -> usize {
        let class: Vec<u16> = "tray_icon_app\0".encode_utf16().collect();
        let mut count = 0;
        let mut at: HWND = std::ptr::null_mut();
        loop {
            // SAFETY: `class` is a terminated string, `at` null or a window found before.
            at = unsafe { wm::FindWindowExW(std::ptr::null_mut(), at, class.as_ptr(), std::ptr::null()) };
            if at.is_null() {
                return count;
            }
            let mut pid = 0;
            // SAFETY: plain Win32 call with a valid out pointer.
            unsafe { wm::GetWindowThreadProcessId(at, &mut pid) };
            count += usize::from(pid == std::process::id());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_icon_leaves_with_its_setting_and_comes_back_once() {
        for _ in 0..2 {
            let mut stream = Box::pin(worker());
            let first = tokio::time::timeout(Duration::from_secs(10), stream.next()).await.expect("in time");
            let Some(Message::Tray(TrayMsg::Ready(kept))) = first else { panic!("{first:?}") };
            assert_eq!(icons(), 1);
            // The crate's handlers are installed once, but a click reaches the icon there is now.
            clicked(|_| Some(TrayCmd::Toggle));
            let got = tokio::time::timeout(Duration::from_secs(5), stream.next()).await.expect("in time");
            assert!(matches!(got, Some(Message::Tray(TrayMsg::Command(TrayCmd::Toggle)))), "{got:?}");
            drop(stream);
            // The shell removes it, usually at once.
            for _ in 0..50 {
                if icons() == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert_eq!(icons(), 0, "off, but an icon stays");
            drop(kept);
        }
    }
}
