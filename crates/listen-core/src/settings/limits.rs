//! What a setting may be set to where its type allows more: the range of every number and the choices of every
//! text that is not free. An import and the MCP server refuse the rest (`import_json`). `Config::load` does not
//! look at this table, so older files keep loading. A test fails for a setting that has no entry here.

use super::*;

/// The allowed values of one setting.
enum Limit {
    /// A number from the first to the second.
    Range(f32, f32),
    /// One of these; numbers are written out.
    OneOf(fn() -> Vec<&'static str>),
    /// A text the function accepts, with an example of one.
    Like(fn(&str) -> bool, &'static str),
    /// A built-in theme or one from the user's themes folder.
    Theme,
}

use Limit::{Like, OneOf, Range, Theme};

/// Setting → allowed values, in the order of the names. `*` is any entry of a list or a map.
const LIMITS: &[(&str, Limit)] = &[
    ("advanced.update_remind_after", Range(0.0, 1e12)),
    ("ai_dj.language", OneOf(app_languages)),
    // Not used any more.
    ("ai_dj.max_voiced_per_day", Range(0.0, 1e6)),
    ("ai_dj.persona", OneOf(|| vec!["late_night", "morning", "calm", "hamburg_duo"])),
    ("ai_dj.set_max", Range(2.0, 8.0)),
    ("ai_dj.set_min", Range(1.0, 8.0)),
    ("ai_dj.talk_every", Range(1.0, 5.0)),
    ("ai_dj.tts_model", OneOf(|| vec!["gemini-3.8-flash-lite-tts", "gemini-3.8-flash-tts"])),
    ("ai_dj.voice_gain_db", Range(-12.0, 12.0)),
    ("analysis.threads", Range(0.0, 1024.0)),
    ("appearance.accent.*", Range(0.0, 255.0)),
    ("appearance.album_background_blur", Range(0.0, 6.0)),
    ("appearance.artist_background_blur", Range(0.0, 6.0)),
    ("appearance.language", OneOf(app_languages)),
    ("appearance.primary_shade", Range(0.0, 9.0)),
    ("appearance.scroll_speed", Range(0.25, 2.0)),
    ("appearance.theme", Theme),
    ("appearance.theme_dark", Theme),
    ("appearance.theme_light", Theme),
    ("appearance.zoom", Range(ZOOM_MIN as f32, ZOOM_MAX as f32)),
    ("artist.items.*.id", OneOf(|| ArtistSection::ALL.map(ArtistSection::id).to_vec())),
    ("artist.radio_count", Range(1.0, 100.0)),
    ("artist.release_types.*.id", OneOf(|| RELEASE_TYPES.map(|(id, ..)| id).to_vec())),
    ("auto_dj.item_count", Range(1.0, 50.0)),
    // The last one is an older word for `random`.
    ("auto_dj.strategy", OneOf(|| vec!["similar", "random", "library_random"])),
    ("auto_dj.timing", Range(0.0, 100.0)),
    ("fullscreen.auto_open_minutes", Range(0.0, 120.0)),
    ("fullscreen.cover_size", Range(55.0, 100.0)),
    ("fullscreen.image_blur", Range(0.0, 6.0)),
    ("fullscreen.opacity", Range(0.0, 100.0)),
    ("fullscreen.title_lines", Range(1.0, 10.0)),
    ("home.sections.*", OneOf(home_sections)),
    ("hotkeys_global.*", OneOf(|| HOTKEY_ACTIONS.iter().filter(|a| a.allow_global).map(|a| a.id).collect())),
    ("integrations.mcp.port", Range(1024.0, 65535.0)),
    ("integrations.remote.bind", Like(|s| s.parse::<std::net::IpAddr>().is_ok(), "0.0.0.0")),
    ("integrations.remote.port", Range(1.0, 65535.0)),
    ("lists.album_group.image_size", Range(0.0, 256.0)),
    ("lists.collections.*.sort", OneOf(sorts)),
    ("lists.collections.*.year_max", Range(0.0, 5000.0)),
    ("lists.collections.*.year_min", Range(0.0, 5000.0)),
    ("lists.lists.*.grid.items_per_row", Range(1.0, 20.0)),
    ("lists.lists.*.items_per_page", Range(10.0, 1000.0)),
    ("lists.lists.*.table.columns.*.width", Range(1.0, 10_000.0)),
    ("lists.saved_queries.*.sort", OneOf(sorts)),
    ("lists.saved_queries.*.year_max", Range(0.0, 5000.0)),
    ("lists.saved_queries.*.year_min", Range(0.0, 5000.0)),
    ("lyrics.alignment", OneOf(|| vec!["left", "center", "right"])),
    ("lyrics.delay_ms", Range(-10_000.0, 10_000.0)),
    ("lyrics.follow_scroll_alignment", Range(-50.0, 50.0)),
    ("lyrics.font_size", Range(8.0, 72.0)),
    ("lyrics.font_size_unsync", Range(8.0, 72.0)),
    ("lyrics.gap", Range(0.0, 50.0)),
    ("lyrics.gap_unsync", Range(0.0, 50.0)),
    ("lyrics.line_lead_time_ms", Range(0.0, 3000.0)),
    ("lyrics.opacity_non_active", Range(0.0, 1.0)),
    ("lyrics.padding_left", Range(0.0, 50.0)),
    ("lyrics.padding_right", Range(0.0, 50.0)),
    ("lyrics.scale_non_active", Range(0.5, 1.0)),
    ("lyrics.sources.*", OneOf(|| vec!["NetEase", "lrclib.net", "Genius", "SimpMusic"])),
    ("lyrics.translation_api_provider", OneOf(|| vec!["", "Microsoft Azure", "Google Cloud", "Gemini"])),
    ("lyrics.translation_target_language", Like(language_code, "pt-BR")),
    ("milkdrop.blend_time", Range(0.0, 10.0)),
    ("milkdrop.cycle_time", Range(1.0, 300.0)),
    ("milkdrop.max_fps", Range(0.0, MilkdropSettings::FPS_RANGE.1 as f32)),
    ("milkdrop.opacity", Range(0.0, 1.0)),
    ("mixing.bridge_chance_pct", Range(10.0, 100.0)),
    ("mixing.fallback_fade_secs", Range(3.0, 6.0)),
    ("mixing.long_blend_bars", OneOf(|| vec!["8", "16"])),
    ("mixing.max_tempo_pct", Range(2.0, 8.0)),
    ("playback.audio_format", OneOf(|| vec!["", "s16", "s32", "float", "u8"])),
    ("playback.compressor.params.attack", Range(0.1, 2000.0)),
    ("playback.compressor.params.knee", Range(1.0, 8.0)),
    ("playback.compressor.params.makeup", Range(0.0, 30.0)),
    ("playback.compressor.params.ratio", Range(1.0, 20.0)),
    ("playback.compressor.params.release", Range(1.0, 9000.0)),
    ("playback.compressor.params.threshold", Range(-60.0, 0.0)),
    // Not used any more.
    ("playback.crossfade_secs", Range(0.0, 60.0)),
    ("playback.custom_compressor_presets.*.attack", Range(0.1, 2000.0)),
    ("playback.custom_compressor_presets.*.knee", Range(1.0, 8.0)),
    ("playback.custom_compressor_presets.*.makeup", Range(0.0, 30.0)),
    ("playback.custom_compressor_presets.*.ratio", Range(1.0, 20.0)),
    ("playback.custom_compressor_presets.*.release", Range(1.0, 9000.0)),
    ("playback.custom_compressor_presets.*.threshold", Range(-60.0, 0.0)),
    ("playback.custom_eq_presets.*.*.freq", Range(1.0, 48_000.0)),
    ("playback.custom_eq_presets.*.*.gain", Range(-12.0, 12.0)),
    ("playback.equalizer.*.freq", Range(1.0, 48_000.0)),
    ("playback.equalizer.*.gain", Range(-12.0, 12.0)),
    ("playback.equalizer_preamp", Range(-12.0, 12.0)),
    ("playback.gapless", OneOf(|| vec!["weak", "yes", "no"])),
    ("playback.headphone_profiles.*.filters.*.freq", within(&crate::peq::FREQ_RANGE)),
    ("playback.headphone_profiles.*.filters.*.gain", within(&crate::peq::GAIN_RANGE)),
    ("playback.headphone_profiles.*.filters.*.q", within(&crate::peq::Q_RANGE)),
    ("playback.headphone_profiles.*.preamp", within(&crate::peq::GAIN_RANGE)),
    ("playback.replay_gain_fallback_db", Range(-15.0, 15.0)),
    ("playback.replay_gain_preamp_db", Range(-15.0, 15.0)),
    ("playback.sample_rate_hz", Range(0.0, 768_000.0)),
    ("playback.scrobble_at_percent", Range(25.0, 90.0)),
    ("playback.scrobble_at_secs", Range(0.0, 1200.0)),
    ("playback.track_fade_secs", Range(0.0, 10.0)),
    ("playback.transcode.bitrate", Range(0.0, 4000.0)),
    ("playback.transcode.max_sample_rate", Range(0.0, 768_000.0)),
    ("playback.volume", Range(0.0, 100.0)),
    ("player_bar.button_size", Range(15.0, 30.0)),
    ("player_bar.info_items.*", OneOf(|| BADGES.iter().map(|(id, _)| *id).collect())),
    ("player_bar.right_controls.*.id", OneOf(|| RIGHT_CONTROLS.iter().map(|(id, _)| *id).collect())),
    ("player_bar.skip_backward_secs", Range(0.0, 86_400.0)),
    ("player_bar.skip_forward_secs", Range(0.0, 86_400.0)),
    ("player_bar.volume_wheel_step", Range(1.0, 20.0)),
    ("player_bar.volume_width", Range(25.0, 300.0)),
    ("player_bar.waveform_bar_width", Range(0.0, 20.0)),
    ("player_bar.waveform_delay_secs", Range(0.0, 60.0)),
    ("player_bar.waveform_gap", Range(0.0, 20.0)),
    ("player_bar.waveform_radius", Range(0.0, 20.0)),
    ("query_builder.tags.*.kind", OneOf(query_kinds)),
    ("queue.autosave_every", Range(1.0, 20.0)),
    ("queue.height", Range(160.0, 5000.0)),
    ("queue.panel_height", Range(100.0, 5000.0)),
    ("ripping.picker_timeout_secs", Range(5.0, 120.0)),
    ("ripping.read_offset", Range(-3000.0, 3000.0)),
    ("sharing.expiration.amount", Range(1.0, 99_999.0)),
    ("sidebar.folder_tree_indent", Range(0.0, 64.0)),
    ("sidebar.folder_tree_line_color", Like(|s| s.trim().is_empty() || hex_color(s, &[6, 8]), "#3574fc")),
    ("sidebar.items.*.id", OneOf(sidebar_items)),
    ("sidebar.panel_order.*", OneOf(|| vec!["queue", "lyrics", "visualizer"])),
    ("sidebar.queue_width", Range(300.0, 900.0)),
    ("sidebar.width", Range(260.0, 400.0)),
    // The ranges of `Visualizer::sanitize`.
    ("visualizer.bar_space", Range(0.0, 100.0)),
    ("visualizer.custom_gradients.*.colorStops.*.color", Like(gradient_color, "#3574fc")),
    ("visualizer.custom_gradients.*.colorStops.*.level", Range(0.0, 1.0)),
    ("visualizer.custom_gradients.*.colorStops.*.pos", Range(0.0, 1.0)),
    ("visualizer.fft_size", OneOf(|| vec!["1024", "2048", "4096", "8192", "16384", "32768"])),
    ("visualizer.fill_alpha", Range(0.0, 1.0)),
    ("visualizer.gravity", Range(0.1, 100.0)),
    ("visualizer.line_width", Range(0.0, 10.0)),
    ("visualizer.linear_boost", Range(1.0, 5.0)),
    ("visualizer.max_db", Range(-119.0, 0.0)),
    ("visualizer.max_fps", Range(0.0, 240.0)),
    ("visualizer.max_freq", Range(2.0, 22_050.0)),
    ("visualizer.min_db", Range(-120.0, -10.0)),
    ("visualizer.min_freq", Range(1.0, 22_049.0)),
    ("visualizer.mirror", Range(-1.0, 1.0)),
    ("visualizer.mode", OneOf(|| vec!["0", "1", "2", "3", "4", "5", "6", "7", "8", "10"])),
    ("visualizer.opacity", Range(0.0, 1.0)),
    ("visualizer.peak_fade_time", Range(0.0, 60_000.0)),
    ("visualizer.peak_hold_time", Range(0.0, 60_000.0)),
    ("visualizer.radius", Range(0.1, 1.0)),
    ("visualizer.reflex_alpha", Range(0.0, 1.0)),
    ("visualizer.reflex_bright", Range(0.0, 2.0)),
    ("visualizer.reflex_ratio", Range(0.0, 0.9)),
    ("visualizer.smoothing", Range(0.0, 0.99)),
    ("visualizer.spin_speed", Range(-60.0, 60.0)),
    ("visualizer.volume", Range(0.0, 4.0)),
    ("window.state.height", Range(1.0, 100_000.0)),
    ("window.state.width", Range(1.0, 100_000.0)),
    ("window.state.x", Range(-1e6, 1e6)),
    ("window.state.y", Range(-1e6, 1e6)),
];

const fn within(r: &std::ops::RangeInclusive<f32>) -> Limit {
    Range(*r.start(), *r.end())
}

/// Empty: the one of the system (the interface) or of the app (the AI DJ).
fn app_languages() -> Vec<&'static str> {
    vec![
        "", "en", "ar", "bn", "de", "es", "fr", "hi", "it", "ko", "nl", "pl", "pt", "ro", "ru", "uk", "ur",
        "zh-Hans",
    ]
}

/// `en`, `pt-BR`, `zh-Hans`: Feishin's list is longer than Listen's, and the translation services know more too.
fn language_code(s: &str) -> bool {
    let mut parts = s.split('-');
    parts.next().is_some_and(|p| (2..=3).contains(&p.len()) && p.chars().all(|c| c.is_ascii_lowercase()))
        && parts.all(|p| (2..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn home_sections() -> Vec<&'static str> {
    vec!["genres", "mostPlayed", "random", "recentlyAdded", "recentlyPlayed", "recentlyReleased", "playlists"]
}

fn query_kinds() -> Vec<&'static str> {
    vec!["string", "number", "boolean", "date", "dateRange", "playlist"]
}

fn sidebar_items() -> Vec<&'static str> {
    vec![
        "Now Playing",
        "Search",
        "Home",
        "Favorites",
        "Albums",
        "Tracks",
        "Artists",
        "Artists-all",
        "Genres",
        "Folders",
        "Playlists",
        "Collections",
        "Recently Played",
        "Statistics",
        "Mixes",
        "Radio",
        "Settings",
    ]
}

/// The sorts of the album and song lists; empty: the list's own order. Which of them a list has depends on the
/// server, and a list takes its usual order for one it doesn't have.
fn sorts() -> Vec<&'static str> {
    vec![
        "",
        "Album",
        "AlbumArtist",
        "Artist",
        "Bpm",
        "Channels",
        "Comment",
        "CommunityRating",
        "CriticRating",
        "Duration",
        "Favorited",
        "Genre",
        "Id",
        "MostPlayed",
        "Name",
        "Random",
        "Rating",
        "RecentlyAdded",
        "RecentlyPlayed",
        "ReleaseDate",
        "ReleaseYear",
        "SongCount",
        "Year",
    ]
}

fn hex_color(s: &str, digits: &[usize]) -> bool {
    s.trim()
        .strip_prefix('#')
        .is_some_and(|h| digits.contains(&h.len()) && h.chars().all(|c| c.is_ascii_hexdigit()))
}

/// A colour of a gradient: a hex colour or a name such as `orangered`.
fn gradient_color(s: &str) -> bool {
    hex_color(s, &[3, 6, 8]) || (!s.is_empty() && s.chars().all(|c| c.is_ascii_alphabetic()))
}

fn limit_of(path: &[String]) -> Option<&'static Limit> {
    let fits = |pattern: &str| {
        let mut parts = pattern.split('.');
        path.iter().all(|k| parts.next().is_some_and(|p| p == "*" || p == k)) && parts.next().is_none()
    };
    LIMITS.iter().find(|(pattern, _)| fits(pattern)).map(|(_, limit)| limit)
}

/// The choices of the setting at `path` (`ai_dj.persona`), written out. Empty when it has none.
pub fn setting_choices(path: &str) -> Vec<&'static str> {
    let path: Vec<String> = path.split('.').map(String::from).collect();
    match limit_of(&path) {
        Some(OneOf(choices)) => choices(),
        Some(Theme) => crate::theme::theme_names().map(|(id, _)| id).collect(),
        _ => Vec::new(),
    }
}

/// Why `value` cannot be the setting at `path`: the setting, the value and what is allowed. Looks into lists and
/// objects. `themes` are the ids of the themes that are not built in.
pub(super) fn refusal(path: &mut Vec<String>, value: &Value, themes: &[String]) -> Option<String> {
    let mut entry = |key: String, value: &Value| {
        path.push(key);
        let reason = refusal(path, value, themes);
        path.pop();
        reason
    };
    match value {
        Value::Object(map) => return map.iter().find_map(|(k, v)| entry(k.clone(), v)),
        Value::Array(list) => {
            return list.iter().enumerate().find_map(|(i, v)| entry(i.to_string(), v));
        }
        Value::Null | Value::Bool(_) => return None,
        Value::Number(_) | Value::String(_) => {}
    }
    let written = value.as_str().map_or_else(|| value.to_string(), String::from);
    let one_of = |choices: Vec<&str>| {
        let quoted = |c: &&str| if value.is_string() { format!("{c:?}") } else { c.to_string() };
        (!choices.contains(&written.as_str()))
            .then(|| choices.iter().map(quoted).collect::<Vec<_>>().join(", "))
    };
    let allowed = match limit_of(path)? {
        Range(from, to) => {
            // As the settings hold it: 0.1 is not below 0.1.
            let fits = value.as_f64().is_some_and(|v| (*from..=*to).contains(&(v as f32)));
            (!fits).then(|| format!("{from} – {to}"))
        }
        OneOf(choices) => one_of(choices()),
        Like(accepts, example) => (!accepts(&written)).then(|| format!("{example:?}, …")),
        Theme if themes.contains(&written) => None,
        Theme => one_of(crate::theme::theme_names().map(|(id, _)| id).collect()),
    }?;
    Some(format!("{}: {value} ({allowed})", path.join(".")))
}

/// Brings what is not the same as in `old` into the limits: a number to the nearest allowed one, anything else
/// back to the old value. An entry of a list that is not allowed goes; a list keeps its old entries when none is.
pub(super) fn keep_within(path: &mut Vec<String>, value: &mut Value, old: Option<&Value>) {
    if Some(&*value) == old {
        return;
    }
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                path.push(k.clone());
                keep_within(path, v, old.and_then(|o| o.get(k)));
                path.pop();
            }
        }
        Value::Array(list) if !list.is_empty() => {
            list.retain_mut(|v| {
                path.push("0".into());
                keep_within(path, v, None);
                let allowed = refusal(path, v, &[]).is_none();
                path.pop();
                allowed
            });
            if let (true, Some(old)) = (list.is_empty(), old) {
                *value = old.clone();
            }
        }
        _ if refusal(path, value, &[]).is_none() => {}
        _ => match (value.as_f64(), limit_of(path), old) {
            (Some(v), Some(Range(from, to)), _) => {
                let v = v.clamp(f64::from(*from), f64::from(*to));
                *value = if value.is_f64() { v.into() } else { (v as i64).into() };
            }
            (_, _, Some(old)) => *value = old.clone(),
            _ => {}
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Texts the user writes or picks among things only they have. A setting with fixed choices belongs in
    /// [`LIMITS`] instead.
    const FREE: &[&str] = &[
        "advanced.skipped_version",
        "ai_dj.location",
        "ai_dj.location_pronunciation",
        "ai_dj.notes",
        "ai_dj.text_model",
        "analysis.shared_dir",
        "appearance.font",
        "appearance.font_path",
        "global_hotkeys.*",
        "history.sync_server",
        "hotkeys.*",
        "integrations.discord.lastfm_key",
        "integrations.lastfm.api_key",
        "integrations.lastfm.user",
        "integrations.remote.username",
        "lists.collections.*.artists.*.*",
        "lists.collections.*.genres.*",
        "lists.collections.*.name",
        "lists.collections.*.search",
        "lists.collections.*.tags.*.*",
        "lists.collections.*.tags.*.*.*",
        "lists.saved_queries.*.artists.*.*",
        "lists.saved_queries.*.genres.*",
        "lists.saved_queries.*.name",
        "lists.saved_queries.*.search",
        "lists.saved_queries.*.tags.*.*",
        "lists.saved_queries.*.tags.*.*.*",
        "lyrics.translation_api_key",
        "lyrics.vocab_hub_url",
        "milkdrop.current_preset",
        "milkdrop.ignored.*",
        "milkdrop.preset_dir",
        "milkdrop.selected.*",
        "playback.audio_device",
        // The name shown for the bands and values, which are what counts.
        "playback.compressor_preset",
        "playback.equalizer_preset",
        "playback.headphone_profiles.*.name",
        "playback.headphone_profiles.*.source",
        "playback.heart_rate_sensor.id",
        "playback.heart_rate_sensor.name",
        "playback.mpv_extra_args.*",
        "playback.mpv_path",
        // Whatever the server can make.
        "playback.transcode.format",
        "query_builder.tags.*.label",
        "query_builder.tags.*.tag",
        "queue.filters.*.value",
        "ripping.destination",
        "ripping.gnudb_email",
        "sidebar.items.*.label",
        "sidebar.playlist_filter_regex",
        "sidebar.playlist_folder_separator",
        "sidebar.playlist_order.*.*",
        // `h` is across, anything else down.
        "visualizer.custom_gradients.*.dir",
        "visualizer.custom_gradients.*.name",
        // Also the user's own.
        "visualizer.gradient",
        "visualizer.gradient_left",
        "visualizer.gradient_right",
        "visualizer.presets.*.name",
        "visualizer.presets.*.value",
        "window.discord_client_id",
    ];

    /// Settings with something in every list, map and optional value. The keys of maps are called `*`.
    fn full() -> Value {
        let mut s = Settings::default();
        let query = Collection {
            favorite: Some(true),
            rated: Some(true),
            compilation: Some(true),
            genres: vec!["Jazz".into()],
            artists: vec![("1".into(), "One".into())],
            year_min: Some(1990),
            year_max: Some(1999),
            tags: vec![("mood".into(), vec!["calm".into()])],
            ..Collection::default()
        };
        let any = || "*".to_string();
        s.hotkeys = BTreeMap::from([(any(), "space".into())]);
        s.global_hotkeys = BTreeMap::from([(any(), "CTRL+m".into())]);
        s.hotkeys_global.insert("playPause".into());
        let mut list = ListKind::Songs.default_config();
        list.table.columns.iter_mut().for_each(|c| c.pinned = Some(Pin::Left));
        s.lists.lists.insert(any(), list);
        s.lists.saved_queries.insert(any(), query.clone());
        s.lists.collections.push(query);
        s.milkdrop.current_preset = Some("a".into());
        s.milkdrop.selected.push("a".into());
        s.milkdrop.ignored.push("b".into());
        let p = &mut s.playback;
        p.mpv_extra_args.push("--no-config".into());
        p.custom_eq_presets.insert(any(), p.equalizer.clone());
        p.custom_compressor_presets.insert(any(), CompressorPreset::default());
        p.heart_rate_sensor = Some(HeartRateSensor { id: "1".into(), name: "Belt".into() });
        let kind = crate::peq::FilterKind::Peak;
        let filters = vec![crate::peq::Filter { kind, freq: 100.0, gain: 3.0, q: 0.7 }];
        let profile = crate::peq::Profile { name: "A".into(), source: "B".into(), preamp: -6.0, filters };
        p.headphone_profiles.insert(any(), profile);
        let tag = QueryTag { label: "Mood".into(), kind: "string".into(), tag: "mood".into() };
        s.query_builder.tags.push(tag);
        s.queue.filters.push(PlayerFilter::default());
        s.ripping.read_offset = Some(48);
        s.sidebar.playlist_order.insert(any(), vec!["1".into()]);
        let stop = GradientStop { color: "#fff".into(), pos: Some(0.5), level: Some(0.5) };
        s.visualizer
            .custom_gradients
            .push(CustomGradient { color_stops: vec![stop], ..CustomGradient::default() });
        s.visualizer.gradient_left = Some("prism".into());
        s.visualizer.gradient_right = Some("prism".into());
        s.visualizer.presets.push(VisualizerPreset { name: "A".into(), value: "{}".into() });
        s.window.state = Some(WindowState { x: Some(0.0), y: Some(0.0), ..WindowState::default() });
        serde_json::to_value(s).unwrap()
    }

    /// The numbers and texts in `v`, each with the way there.
    fn leaves(v: &Value, path: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
        let mut entry = |k: String, v: &Value| {
            path.push(k);
            leaves(v, path, out);
            path.pop();
        };
        match v {
            Value::Object(m) if !m.is_empty() => m.iter().for_each(|(k, v)| entry(k.clone(), v)),
            Value::Array(a) if !a.is_empty() => {
                a.iter().enumerate().for_each(|(i, v)| entry(i.to_string(), v))
            }
            Value::Bool(_) => {}
            Value::Number(_) | Value::String(_) => out.push(path.clone()),
            _ => panic!("{}: `full` must put something there, or its values are not checked", path.join(".")),
        }
    }

    #[test]
    fn every_setting_with_a_limited_range_or_choice_is_in_the_table() {
        let full = full();
        let mut all = Vec::new();
        leaves(&full, &mut Vec::new(), &mut all);
        let mut seen = BTreeSet::new();
        for path in all {
            // A name that holds the digits of a list's place is `*` in the tables.
            let name: Vec<&str> =
                path.iter().map(|k| if k.parse::<usize>().is_ok() { "*" } else { k }).collect();
            let name = name.join(".");
            let at = format!("/{}", path.join("/"));
            let is_text = full.pointer(&at).unwrap().is_string();
            let limited = limit_of(&path).is_some();
            let free = FREE.contains(&name.as_str());
            assert!(!(limited && free), "{name} is in LIMITS and in FREE");
            let mut odd = full.clone();
            *odd.pointer_mut(&at).unwrap() = "no such choice".into();
            // An enum: its type refuses other names.
            let typed = is_text && serde_json::from_value::<Settings>(odd).is_err();
            assert!(
                limited || typed || (is_text && free),
                "{name}: add its range or choices to LIMITS (or, a text the user may choose freely, to FREE)"
            );
            seen.insert(name);
        }
        for name in LIMITS.iter().map(|(p, _)| *p).chain(FREE.iter().copied()) {
            assert!(seen.contains(name), "there is no setting {name}");
        }
        assert_eq!(refusal(&mut Vec::new(), &full, &[]), None);
    }

    #[test]
    fn the_apps_own_values_are_allowed() {
        let mut s = Settings::default();
        for (name, _) in EQ_PRESETS {
            s.playback.custom_eq_presets.insert(name.into(), s.playback.eq_preset(name).unwrap());
        }
        for (name, preset) in COMPRESSOR_PRESETS {
            s.playback.custom_compressor_presets.insert(name.into(), preset);
        }
        for entry in crate::peq::index() {
            s.playback.headphone_profiles.insert(entry.name.clone(), entry.profile.clone());
        }
        assert_eq!(refusal(&mut Vec::new(), &serde_json::to_value(&s).unwrap(), &[]), None);
        for preset in builtin_presets() {
            s.visualizer.apply_json(&preset.value).unwrap();
            assert_eq!(refusal(&mut Vec::new(), &serde_json::to_value(&s).unwrap(), &[]), None);
        }
        let items = Sidebar::default().items;
        assert_eq!(items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), sidebar_items());
    }
}
