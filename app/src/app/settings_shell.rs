//! The settings page shell: remembered tab, search, reset to default, the restart-required toast, and the
//! small controls without a feature of their own. Rendering is in `ui::settings`.

use super::overlay::{Confirm, Toast};
use super::play_mode::PlayMode;
use super::{Listen, Message};
use iced::Task;
use listen_core::settings::{HomeFeatureStyle, Settings, SettingsTab};
use std::ffi::OsString;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub enum ShellMsg {
    Tab(SettingsTab),
    /// Settings on the General tab, where the server list is (app menu and palette "Manage servers").
    ManageServers,
    Search(String),
    /// "Reset to default": opens the confirm dialog.
    ResetAsk,
    ResetConfirmed,
    /// Start Listen again with the same arguments and quit this instance.
    Relaunch,
    ButtonSize(u16),
    SkipButtons(bool),
    SkipBack(u32),
    SkipForward(u32),
    VolumeWidth(u16),
    VolumeWheelStep(u8),
    /// Move the sidebar entry at this index up (-1) or down (+1).
    SidebarMove(usize, i8),
    SidebarVisible(usize, bool),
    HomeFeature(bool),
    HomeFeatureStyle(HomeFeatureStyle),
    HomeNewReleases(bool),
    TitleBarTrackInfo(bool),
    DiscordIdInput(String),
    DiscordIdSave,
}

/// Program and arguments that restart Listen: this executable (or the AppImage) with the same arguments.
pub fn relaunch_command(
    exe: PathBuf,
    appimage: Option<OsString>,
    args: impl IntoIterator<Item = OsString>,
) -> (PathBuf, Vec<OsString>) {
    let program = appimage.map(PathBuf::from).unwrap_or_else(|| {
        // Linux marks an executable replaced by an update as "... (deleted)".
        let text = exe.to_string_lossy();
        text.strip_suffix(" (deleted)").map_or(exe.clone(), PathBuf::from)
    });
    (program, args.into_iter().skip(1).collect())
}

impl Listen {
    /// A toast that stays until closed and offers "Relaunch" (Feishin's restart-required toast).
    pub fn toast_restart_required(&mut self, message: &str) {
        self.toast(
            Toast::warning(message)
                .titled("Restart required")
                .persistent()
                .action("Relaunch", Message::Shell(ShellMsg::Relaunch)),
        );
    }

    pub(super) fn on_shell(&mut self, msg: ShellMsg) -> Task<Message> {
        let s = &mut self.config.settings;
        match msg {
            ShellMsg::Tab(tab) => {
                s.settings_tab = tab;
                self.settings_search.clear();
                if tab == SettingsTab::Playback {
                    self.save_config();
                    return self.refresh_devices();
                }
            }
            ShellMsg::ManageServers => {
                s.settings_tab = SettingsTab::General;
                self.settings_search.clear();
                return self.navigate(super::Route::Settings);
            }
            ShellMsg::Search(text) => {
                self.settings_search = text;
                return Task::none();
            }
            ShellMsg::ResetAsk => {
                self.confirm(
                    Confirm::new(
                        "Reset to default",
                        "Are you sure? Every setting goes back to its default. Your servers and sign-ins are kept.",
                        Message::Shell(ShellMsg::ResetConfirmed),
                    )
                    .labels("Reset", "Cancel")
                    .danger(),
                );
                return Task::none();
            }
            ShellMsg::ResetConfirmed => return self.reset_settings(),
            ShellMsg::Relaunch => return self.relaunch(),
            ShellMsg::ButtonSize(v) => s.player_bar.button_size = v.clamp(15, 30),
            ShellMsg::SkipButtons(v) => s.player_bar.skip_buttons = v,
            ShellMsg::SkipBack(v) => s.player_bar.skip_backward_secs = v,
            ShellMsg::SkipForward(v) => s.player_bar.skip_forward_secs = v,
            ShellMsg::VolumeWidth(v) => s.player_bar.volume_width = v.clamp(25, 300),
            ShellMsg::VolumeWheelStep(v) => s.player_bar.volume_wheel_step = v.clamp(1, 20),
            ShellMsg::SidebarMove(i, dir) => {
                let j = i.checked_add_signed(isize::from(dir)).filter(|j| *j < s.sidebar.items.len());
                if let (Some(j), true) = (j, i < s.sidebar.items.len()) {
                    s.sidebar.items.swap(i, j);
                }
            }
            ShellMsg::SidebarVisible(i, v) => {
                if let Some(item) = s.sidebar.items.get_mut(i) {
                    item.visible = v;
                }
            }
            ShellMsg::HomeFeature(v) => s.home.feature = v,
            ShellMsg::HomeFeatureStyle(v) => s.home.feature_style = v,
            ShellMsg::HomeNewReleases(v) => s.home.new_releases = v,
            ShellMsg::TitleBarTrackInfo(v) => s.window.title_bar_track_info = v,
            ShellMsg::DiscordIdInput(text) => {
                self.discord_id_input = Some(text);
                return Task::none();
            }
            ShellMsg::DiscordIdSave => {
                if let Some(text) = self.discord_id_input.take() {
                    let text = text.trim();
                    s.window.discord_client_id = if text.is_empty() {
                        Settings::default().window.discord_client_id
                    } else {
                        text.to_string()
                    };
                    self.integ.discord_dirty();
                }
            }
        }
        self.save_config();
        Task::none()
    }

    /// Everything but the servers and the sign-ins (Last.fm's account is part of `Settings`).
    fn reset_settings(&mut self) -> Task<Message> {
        let mut new = Settings::default();
        let lastfm = &self.config.settings.integrations.lastfm;
        new.integrations.lastfm.user = lastfm.user.clone();
        new.integrations.lastfm.api_key = lastfm.api_key.clone();
        let task = self.replace_settings(new);
        self.toast_success("Settings reset to default.".into());
        task
    }

    /// All settings are replaced at once (reset, both imports, an assistant's `set_settings`). What only
    /// follows a setting when its own switch is used follows here: a setting whose handler does more than
    /// store it needs its line in this function and in the test's `FOLLOWS`.
    pub(super) fn replace_settings(&mut self, mut new: Settings) -> Task<Message> {
        let old = self.config.settings.clone();
        new.settings_tab = old.settings_tab;
        // What plays keeps its volume. While casting the player's is the device's, not this computer's.
        new.playback.volume = old.playback.volume;
        // These are switched below by what else belongs to them.
        let djs = |s: &Settings| (s.ai_dj.enabled, s.auto_dj.enabled);
        let djs_changed = djs(&new) != djs(&old);
        let play_mode = if new.ai_dj.enabled {
            PlayMode::AiDj
        } else if new.auto_dj.enabled {
            PlayMode::AutoDj
        } else if self.queue.shuffle() {
            PlayMode::Shuffle
        } else {
            PlayMode::Off
        };
        new.ai_dj.enabled = old.ai_dj.enabled;
        new.auto_dj.enabled = old.auto_dj.enabled;
        let audio_player = std::mem::replace(&mut new.playback.audio_player, old.playback.audio_player);
        self.config.settings = new.clone();

        self.settings_search.clear();
        self.hotkey_recording = None;
        self.reset_typed_settings();
        self.desktop_theme = new
            .appearance
            .follow_desktop_theme
            .then(|| {
                listen_core::theme::desktop::config_dir().and_then(|d| listen_core::theme::desktop::read(&d))
            })
            .flatten();
        self.apply_theme();
        self.translation_key_migrate();
        crate::logging::set_level(new.advanced.log_level);
        self.substitutes.set_enabled(new.playback.prefer_own_servers);

        let mut tasks = vec![self.apply_audio(), self.appearance_replaced(&old.appearance)];
        if new.playback.audio_device != old.playback.audio_device {
            tasks.push(self.voice_device());
        }
        if new.window.custom_title_bar != old.window.custom_title_bar
            && let Some(id) = self.main_window
        {
            tasks.push(iced::window::toggle_decorations(id));
        }
        if djs_changed {
            tasks.push(self.set_play_mode(play_mode));
        }
        if new.playback.album_play != old.playback.album_play {
            tasks.push(self.set_album_play(new.playback.album_play));
        }
        tasks.push(self.set_audio_player(audio_player));
        if new.playback.dlna_enabled != old.playback.dlna_enabled {
            tasks.push(self.on_dlna(super::dlna::DlnaMsg::SetEnabled(new.playback.dlna_enabled)));
        }
        if new.milkdrop.preset_dir != old.milkdrop.preset_dir {
            self.milk.scanned = None;
        }
        tasks.push(self.milkdrop_boot());
        if new.history.retention != old.history.retention {
            self.set_history_retention(new.history.retention);
        }
        if new.lists.saved_queries != old.lists.saved_queries {
            tasks.push(self.queries_replaced());
        }
        let keys = |s: &Settings| (s.hotkeys.clone(), s.hotkeys_global.clone(), s.global_media_keys);
        if keys(&new) != keys(&old) {
            self.global_error = None;
            self.global_triggers.clear();
        }
        let folders =
            |s: &Settings| (s.sidebar.playlist_folder_separator.clone(), s.sidebar.playlist_folder_view);
        if folders(&new) != folders(&old) {
            self.sb.close_folders();
        }
        self.save_config();
        tasks.extend([self.remote_apply(), self.mcp_apply()]);
        Task::batch(tasks)
    }

    /// The text fields of the settings show what is set again.
    fn reset_typed_settings(&mut self) {
        let s = &self.config.settings;
        self.accent_input = s.appearance.accent.map(|c| c.css()).unwrap_or_default();
        self.audio.reset_fields(&s.playback);
        self.discord_id_input = None;
        self.analysis_dir_input = None;
        self.pending_ytm_analysis = false;
        self.sb.separator_input = None;
        self.integ.inputs = Default::default();
        self.mcp.port_input = None;
        self.lastfm.key_input = None;
        self.milk.folder_input = None;
        self.rip_reset_fields();
    }

    fn relaunch(&mut self) -> Task<Message> {
        let exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(e) => {
                self.toast_error(format!("Could not relaunch: {e}"));
                return Task::none();
            }
        };
        let (program, args) = relaunch_command(exe, std::env::var_os("APPIMAGE"), std::env::args_os());
        self.save_queue_now();
        self.save_config();
        // A short delay lets this instance release its single-instance lock and the audio device.
        let mut cmd = if cfg!(unix) {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", "sleep 0.5; exec \"$0\" \"$@\""]).arg(&program);
            c
        } else {
            // No `sh` here: the new process waits itself (see `startup_delay` in main.rs).
            let mut c = std::process::Command::new(&program);
            c.env("LISTEN_STARTUP_DELAY_MS", "700");
            c
        };
        match cmd.args(&args).spawn() {
            // The new Listen is our child on Windows: end only this process if leaving stalls.
            Ok(_) => self.leave(crate::shutdown::QUIT_GRACE, crate::shutdown::Leave::ProcessOnly, "relaunch"),
            Err(e) => {
                self.toast_error(format!("Could not relaunch {}: {e}", program.display()));
                Task::none()
            }
        }
    }
}

#[cfg(test)]
mod reset_tests {
    use super::super::integrations::{Field, IntegrationsMsg};
    use super::super::list_query::ListQueries;
    use super::super::mcp::McpMsg;
    use super::super::{Setting, advanced::AdvancedMsg};
    use super::*;
    use listen_core::settings::{FontKind, HistoryRetention, WindowBarStyle};
    use serde_json::json;

    #[test]
    fn a_settings_reset_switches_own_server_copies_back_on() {
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ephemeral: true, ..crate::Args::default() });
        let _ = s.update(Message::Setting(super::super::Setting::PreferOwnServers(false)));
        assert!(!s.substitutes.enabled());
        let _ = s.reset_settings();
        assert!(s.config.settings.playback.prefer_own_servers && s.substitutes.enabled());
    }

    const YEAR: i64 = 365 * 86_400;

    /// An app in which everything that has a copy outside the settings was changed.
    fn changed() -> Listen {
        let (mut s, _) = Listen::boot(&crate::Args { ephemeral: true, ..crate::Args::default() });
        let set = &mut s.config.settings;
        set.appearance.language = "de".into();
        set.appearance.font_kind = FontKind::Custom;
        set.appearance.font_path = "/fonts/own.ttf".into();
        set.appearance.album_background_blur = 5.0;
        set.integrations.remote.enabled = true;
        set.integrations.mcp.enabled = true;
        set.integrations.lastfm.user = "listener".into();
        set.integrations.lastfm.api_key = "key".into();
        set.milkdrop.preset_dir = "/presets".into();
        set.hotkeys.insert("play".into(), "p".into());
        set.window.set_bar_style(WindowBarStyle::Native);
        s.appearance.font_path_input = "/fonts/own.ttf".into();
        s.milk.scanned = Some("/presets".into());
        s.global_triggers = vec![("play".into(), "p".into())];
        s.images.blur_loaded("cover".into(), Some(iced::widget::image::Handle::from_rgba(1, 1, vec![0; 4])));
        let now = listen_core::history::now_secs();
        s.history.entries = listen_core::history::demo_entries(&crate::demo::album_songs(0), now);
        s.history.entries[0].ts = now - 2 * YEAR;
        s.queue.set(crate::demo::album_songs(0), 0);
        let _ = (s.remote_apply(), s.mcp_apply());
        let _ = s.update(Message::Setting(Setting::PreferOwnServers(false)));
        let _ = s.update(Message::Setting(Setting::AlbumPlay(true)));
        let _ = s.update(Message::SetPlayMode(PlayMode::Shuffle));
        let _ = s.update(Message::Volume(40.0));
        let _ = s.update(Message::Dlna(super::super::dlna::DlnaMsg::SetEnabled(false)));
        s.list_queries.albums.order = listen_source::SortOrder::Descending;
        s.save_queries();
        // Half-typed fields.
        for field in [Field::RemotePort, Field::RemoteBind, Field::RemoteUser] {
            let _ = s.update(Message::Integrations(IntegrationsMsg::Input(field, "old".into())));
        }
        s.mcp.port_input = Some("old".into());
        s.analysis_dir_input = Some("old".into());
        s.milk.folder_input = Some("old".into());
        s.rip.dest_input = "old".into();
        s.rip.offset_input = "old".into();
        s.overlay.toasts.clear();
        assert!(s.integ.remote_on() && s.mcp.on() && s.queue.shuffle());
        s
    }

    /// The four ways to replace all settings.
    fn replaced(how: &str) -> Listen {
        let mut s = changed();
        let before = s.config.settings.clone();
        // Another computer's settings.
        let mut other = Settings::default();
        other.playback.volume = 40;
        other.history.retention = HistoryRetention::OneYear;
        other.hotkeys.insert("play".into(), "o".into());
        let title = listen_core::settings::Collection { sort: "Year".into(), ..Default::default() };
        other.lists.saved_queries.insert("albums".into(), title);
        let file = listen_core::settings::export_json(&other, "1");
        match how {
            "reset" => {
                let _ = s.update(Message::Shell(ShellMsg::ResetConfirmed));
            }
            "import" => {
                s.adv.pending_import = Some(listen_core::settings::import_json(&before, &file).unwrap());
                let _ = s.update(Message::Advanced(AdvancedMsg::ImportApply));
            }
            "feishin" => {
                let path = std::env::temp_dir().join(format!("listen-feishin-{}.json", std::process::id()));
                let file = json!({
                    "general": { "albumBackgroundBlur": 1 },
                    "playback": { "mpvExtraParameters": ["--no-config"] },
                    "autoDJ": { "enabled": true },
                    "hotkeys": { "bindings": {} },
                    "remote": { "enabled": false },
                    "window": { "windowBarStyle": "windows" },
                });
                std::fs::write(&path, file.to_string()).unwrap();
                s.import_path = path.display().to_string();
                let _ = s.update(Message::Setting(Setting::ImportFeishin));
                let _ = std::fs::remove_file(&path);
            }
            "assistant" => {
                let args = json!({ "settings": serde_json::from_str::<serde_json::Value>(&file).unwrap()["settings"] });
                let (reply, mut answer) = crate::mcp::Reply::new();
                let call = crate::mcp::Call { tool: "set_settings".into(), args, reply };
                let _ = s.update(Message::Mcp(McpMsg::Call(call)));
                answer.try_recv().unwrap().unwrap();
            }
            _ => unreachable!(),
        }
        assert_ne!(s.config.settings, before, "{how}: the settings were replaced");
        s
    }

    /// One row per setting that something outside the settings follows: does it match them?
    #[allow(clippy::type_complexity)]
    const FOLLOWS: &[(&str, fn(&Listen) -> bool)] = &[
        ("the remote control", |s| s.integ.remote_on() == s.config.settings.integrations.remote.enabled),
        ("the server for assistants", |s| s.mcp.on() == s.config.settings.integrations.mcp.enabled),
        ("copies on own servers", |s| {
            s.substitutes.enabled() == s.config.settings.playback.prefer_own_servers
        }),
        ("Album Play", |s| {
            format!("{:?}", s.queue)
                .contains(&format!("album_blocks: {}", s.config.settings.playback.album_play))
        }),
        ("one play mode", |s| !(s.queue.shuffle() && s.config.settings.auto_dj.enabled)),
        ("the volume", |s| s.playback.volume == 40 && s.config.settings.playback.volume == 40),
        ("sort and filters", |s| {
            s.list_queries.albums == ListQueries::from_settings(&s.config.settings.lists).albums
        }),
        ("the language", |s| {
            let asks = s.overlay.toasts.iter().any(|t| t.message.contains("to apply the new language"));
            asks == (s.config.settings.appearance.language != "de")
        }),
        ("cast devices", |s| s.dlna.scanning == s.config.settings.playback.dlna_enabled),
        ("the presets folder", |s| {
            s.milk.scanned.is_none() == (s.config.settings.milkdrop.preset_dir != "/presets")
        }),
        ("the blurred headers", |s| s.images.blurred("cover").is_none()),
        ("old history", |s| {
            let max = s.config.settings.history.retention.max_age_days();
            let now = listen_core::history::now_secs();
            max.is_none_or(|d| s.history.entries.iter().all(|e| now - e.ts <= d * 86_400))
        }),
        ("the system-wide keys", |s| s.global_triggers.is_empty()),
        ("the font file", |s| s.appearance.font_path_input == s.config.settings.appearance.font_path),
        ("the mpv parameters", |s| {
            s.audio.args.text().trim() == s.config.settings.playback.mpv_extra_args.join("\n")
        }),
        ("typed fields", |s| {
            let i = &s.integ.inputs;
            i.port.is_none()
                && i.bind.is_none()
                && i.user.is_none()
                && s.mcp.port_input.is_none()
                && s.analysis_dir_input.is_none()
                && s.milk.folder_input.is_none()
                && s.rip.dest_input == s.config.settings.ripping.destination
                && s.rip.offset_input.is_empty()
        }),
    ];

    #[test]
    fn everything_follows_settings_that_are_replaced() {
        let mut wrong = Vec::new();
        for how in ["reset", "import", "feishin", "assistant"] {
            let s = replaced(how);
            wrong.extend(FOLLOWS.iter().filter(|(_, ok)| !ok(&s)).map(|(what, _)| format!("{how}: {what}")));
        }
        assert!(wrong.is_empty(), "does not follow:\n{}", wrong.join("\n"));
    }

    #[test]
    fn a_change_of_something_else_leaves_the_play_mode_alone() {
        for (ai_dj, shuffle) in [(true, false), (false, true), (true, true)] {
            let mut s = changed();
            s.config.settings.ai_dj.enabled = ai_dj;
            s.config.settings.auto_dj.enabled = true;
            if s.queue.shuffle() != shuffle {
                s.queue.toggle_shuffle();
            }
            let mut new = s.config.settings.clone();
            new.appearance.theme = "nord".into();
            let _ = s.replace_settings(new);
            let set = &s.config.settings;
            assert_eq!(set.appearance.theme, "nord");
            assert_eq!((set.ai_dj.enabled, set.auto_dj.enabled, s.queue.shuffle()), (ai_dj, true, shuffle));
        }
    }

    #[test]
    fn a_reset_keeps_the_last_fm_sign_in() {
        let s = replaced("reset");
        let l = &s.config.settings.integrations.lastfm;
        assert_eq!((l.user.as_str(), l.api_key.as_str()), ("listener", "key"));
    }

    #[test]
    fn imported_settings_cannot_switch_the_ai_dj_on_without_a_key() {
        let mut s = changed();
        s.dj.key = None; // the computer running the tests may have one
        let report =
            listen_core::settings::import_json(&s.config.settings, r#"{"ai_dj":{"enabled":true}}"#).unwrap();
        s.adv.pending_import = Some(report);
        let _ = s.update(Message::Advanced(AdvancedMsg::ImportApply));
        assert!(!s.config.settings.ai_dj.enabled);
        assert_eq!(s.play_mode(), PlayMode::Shuffle, "the play mode stays");
    }

    #[test]
    fn a_volume_an_assistant_sets_is_heard() {
        let mut s = changed();
        let (reply, mut answer) = crate::mcp::Reply::new();
        let args = json!({ "settings": { "playback": { "volume": 25 } } });
        let call = crate::mcp::Call { tool: "set_settings".into(), args, reply };
        let _ = s.update(Message::Mcp(McpMsg::Call(call)));
        answer.try_recv().unwrap().unwrap();
        assert_eq!((s.playback.volume, s.config.settings.playback.volume), (25, 25));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manage_servers_opens_the_general_tab() {
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ephemeral: true, ..crate::Args::default() });
        s.config.settings.settings_tab = SettingsTab::Playback;
        let _ = s.update(Message::Shell(ShellMsg::ManageServers));
        assert_eq!(s.config.settings.settings_tab, SettingsTab::General);
        assert_eq!(s.route, super::super::Route::Settings);
    }

    #[test]
    fn relaunch_keeps_the_arguments_and_prefers_the_appimage() {
        let args = ["/usr/bin/listen", "--demo", "--theme", "nord"].map(OsString::from);
        let (p, a) = relaunch_command("/usr/bin/listen".into(), None, args.clone());
        assert_eq!(p, PathBuf::from("/usr/bin/listen"));
        assert_eq!(a, ["--demo", "--theme", "nord"].map(OsString::from));
        let (p, _) =
            relaunch_command("/tmp/.mount_x/listen".into(), Some("/home/u/Listen.AppImage".into()), args);
        assert_eq!(p, PathBuf::from("/home/u/Listen.AppImage"));
        let (p, _) = relaunch_command("/usr/bin/listen (deleted)".into(), None, []);
        assert_eq!(p, PathBuf::from("/usr/bin/listen"));
    }
}
