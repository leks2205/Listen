//! Advanced tab: updates, log level and settings export / import. Secrets live in the app's secret store
//! (keyring or its private fallback file), not in `Settings`; the exceptions are the public Last.fm API keys
//! and the legacy `lyrics.translation_api_key` (see `settings_hold_no_secret_fields_beyond_the_known_ones`).
//! Export and import skip every settings field that looks like a secret; names the user chose (presets,
//! playlist ids) are kept whatever they are called.

use super::*;

/// Which releases the updater offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    /// Only full releases.
    #[default]
    Stable,
    /// Also pre-releases (GitHub "pre-release").
    Beta,
}

impl UpdateChannel {
    pub const ALL: [Self; 2] = [Self::Stable, Self::Beta];

    pub fn label(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::Beta => "Beta",
        }
    }
}

impl std::fmt::Display for UpdateChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// How much `listen.log` records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Info,
    /// Everything Listen's own crates say (the default, to help with bug reports).
    #[default]
    Debug,
}

impl LogLevel {
    pub const ALL: [Self; 2] = [Self::Info, Self::Debug];

    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Debug => "Debug",
        }
    }
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdvancedSettings {
    /// Look for a new version when Listen starts.
    pub update_check_on_start: bool,
    pub update_channel: UpdateChannel,
    /// A version (tag) the user chose to skip.
    pub skipped_version: String,
    /// No automatic update dialog before this time (unix seconds): "Remind later".
    pub update_remind_after: i64,
    pub log_level: LogLevel,
}

impl Default for AdvancedSettings {
    fn default() -> Self {
        Self {
            update_check_on_start: true,
            update_channel: UpdateChannel::Stable,
            skipped_version: String::new(),
            update_remind_after: 0,
            log_level: LogLevel::Debug,
        }
    }
}

/// `format` marker of an exported file.
pub const EXPORT_FORMAT: &str = "listen-settings";

/// Whether a settings key holds a secret.
pub fn is_secret_key(key: &str) -> bool {
    let k = key.to_lowercase();
    ["password", "passwd", "secret", "token", "cookie", "api_key", "apikey", "credential", "lastfm_key"]
        .iter()
        .any(|s| k.contains(s))
}

/// Drops the secret-named settings fields from `v`. `shape` is the same spot in the default settings: a key it
/// does not have is a name the user chose (an EQ preset, a playlist id, a device) and stays whatever it is
/// called; where the shape is unknown (`None`: list items, a map's values) every secret-named key goes.
fn strip_secrets(v: &mut Value, shape: Option<&Value>) {
    match v {
        Value::Object(map) => {
            let fields = shape.and_then(Value::as_object);
            map.retain(|k, _| !is_secret_key(k) || fields.is_some_and(|f| !f.contains_key(k)));
            for (k, child) in map.iter_mut() {
                strip_secrets(child, fields.and_then(|f| f.get(k)));
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|item| strip_secrets(item, None)),
        _ => {}
    }
}

/// The default settings as JSON: which keys are fields (see [`strip_secrets`]).
fn settings_shape() -> Value {
    serde_json::to_value(Settings::default()).unwrap_or(Value::Null)
}

/// The settings as a JSON export file (without secrets).
pub fn export_json(settings: &Settings, app_version: &str) -> String {
    let mut value = serde_json::to_value(settings).unwrap_or(Value::Null);
    strip_secrets(&mut value, Some(&settings_shape()));
    let file = serde_json::json!({ "format": EXPORT_FORMAT, "version": app_version, "settings": value });
    serde_json::to_string_pretty(&file).unwrap_or_default()
}

/// What an import did.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportReport {
    pub settings: Settings,
    /// Number of values taken over.
    pub applied: usize,
    /// One line per value that was refused: `path: reason`.
    pub issues: Vec<String>,
}

/// Merges `incoming` into `root` at `path` key by key: objects are walked into (so a partial section keeps
/// its other keys), anything else replaces the value there if the settings still load with it and the
/// limits allow it (`limits.rs`; `themes` are the user's own). A value that doesn't fit and a key the
/// settings don't know are reported as `path: reason` and skipped.
fn apply(
    root: &mut Value,
    path: &mut Vec<String>,
    incoming: &Value,
    themes: &[String],
    report: &mut (usize, Vec<String>),
) {
    let current = path.iter().try_fold(&*root, |c, k| c.get(k.as_str()));
    if let (Some(Value::Object(_)), Value::Object(inc)) = (current, incoming) {
        for (k, v) in inc {
            path.push(k.clone());
            apply(root, path, v, themes, report);
            path.pop();
        }
        return;
    }
    if current == Some(incoming) {
        report.0 += 1;
        return;
    }
    let mut candidate = root.clone();
    let Some((last, parents)) = path.split_last() else { return };
    let mut slot = &mut candidate;
    for k in parents {
        match slot.get_mut(k.as_str()) {
            Some(next) => slot = next,
            None => return,
        }
    }
    let Value::Object(map) = slot else { return };
    map.insert(last.clone(), incoming.clone());
    match serde_json::from_value::<Settings>(candidate) {
        Ok(settings) => {
            // Re-serialise so an unknown key (dropped by serde) doesn't linger or count.
            let Ok(loaded) = serde_json::to_value(&settings) else { return };
            let Some(value) = path.iter().try_fold(&loaded, |c, k| c.get(k.as_str())) else {
                report.1.push(format!("{}: unknown setting", path.join(".")));
                return;
            };
            // Both as written and as read: a number too large for its type is read as none, a list may stand
            // for an object.
            let refused =
                limits::refusal(path, incoming, themes).or_else(|| limits::refusal(path, value, themes));
            match refused {
                Some(issue) => report.1.push(issue),
                None => {
                    *root = loaded;
                    report.0 += 1;
                }
            }
        }
        Err(e) => report.1.push(format!("{}: {e}", path.join("."))),
    }
}

/// Imports a settings export onto `base` key by key; values that don't fit are reported and skipped.
pub fn import_json(base: &Settings, json: &str) -> Result<ImportReport, String> {
    import_json_with_themes(base, json, &[])
}

/// [`import_json`] where `themes` (ids) can be chosen besides the built-in ones.
pub fn import_json_with_themes(
    base: &Settings,
    json: &str,
    themes: &[String],
) -> Result<ImportReport, String> {
    let file: Value = serde_json::from_str(json).map_err(|e| format!("not valid JSON: {e}"))?;
    let Value::Object(top) = &file else { return Err("not a settings file".into()) };
    let incoming = match top.get("settings") {
        Some(s) if top.get("format").and_then(Value::as_str) == Some(EXPORT_FORMAT) => s,
        _ if top.get("format").is_some() => return Err("not a Listen settings export".into()),
        _ if top.contains_key("general") && top.contains_key("playback") => {
            return Err("this is a Feishin export; use \"Import from Feishin\"".into());
        }
        _ => &file,
    };
    let Value::Object(incoming) = incoming else { return Err("\"settings\" is not an object".into()) };
    let mut root = serde_json::to_value(base).map_err(|e| e.to_string())?;
    let mut report = (0usize, Vec::new());
    let shape = settings_shape();
    for (k, v) in incoming {
        if is_secret_key(k) {
            report.1.push(format!("{k}: secrets are not imported"));
            continue;
        }
        if root.get(k).is_none() {
            report.1.push(format!("{k}: unknown setting"));
            continue;
        }
        let mut v = v.clone();
        strip_secrets(&mut v, shape.get(k));
        apply(&mut root, &mut vec![k.clone()], &v, themes, &mut report);
    }
    let mut settings: Settings = serde_json::from_value(root).map_err(|e| e.to_string())?;
    settings.sidebar.add_missing_items();
    settings.playback.normalize_equalizer();
    settings.lists.album_group.normalize();
    for (action, key) in Settings::default().hotkeys {
        settings.hotkeys.entry(action).or_insert(key);
    }
    Ok(ImportReport { settings, applied: report.0, issues: report.1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_import_round_trip() {
        let mut s = Settings::default();
        s.advanced.update_channel = UpdateChannel::Beta;
        s.advanced.log_level = LogLevel::Info;
        s.history.enabled = false;
        let text = export_json(&s, "0.28.0");
        let r = import_json(&Settings::default(), &text).unwrap();
        assert!(r.issues.is_empty(), "{:?}", r.issues);
        assert_eq!(r.settings, s);
    }

    #[test]
    fn bad_value_is_reported_and_the_rest_is_kept() {
        let json = r#"{"format":"listen-settings","version":"1","settings":{
            "history":{"enabled":"banana","retention":"oneyear"},
            "advanced":{"update_channel":"beta"},
            "nonsense":1}}"#;
        let r = import_json(&Settings::default(), json).unwrap();
        assert_eq!(r.settings.advanced.update_channel, UpdateChannel::Beta);
        assert_eq!(r.settings.history.retention, HistoryRetention::OneYear);
        assert!(r.settings.history.enabled, "bad value keeps the old one");
        assert!(r.issues.iter().any(|i| i.starts_with("history.enabled")), "{:?}", r.issues);
        assert!(r.issues.iter().any(|i| i.starts_with("nonsense")), "{:?}", r.issues);
    }

    fn with_profile() -> Settings {
        let mut s = Settings::default();
        s.playback.volume = 56;
        s.playback.headphone_eq = true;
        let profile = crate::peq::Profile {
            name: "HD 600".into(),
            source: "oratory1990".into(),
            preamp: -6.0,
            filters: vec![crate::peq::Filter {
                kind: crate::peq::FilterKind::Peak,
                freq: 100.0,
                gain: 3.0,
                q: 0.7,
            }],
        };
        s.playback.headphone_profiles.insert("auto".into(), profile);
        s
    }

    #[test]
    fn partial_section_keeps_untouched_keys() {
        let base = with_profile();
        let r = import_json(&base, r#"{"playback":{"headphone_eq":false}}"#).unwrap();
        assert!(r.issues.is_empty(), "{:?}", r.issues);
        assert_eq!(r.applied, 1);
        assert!(!r.settings.playback.headphone_eq);
        assert_eq!(r.settings.playback.volume, 56);
        assert_eq!(r.settings.playback.headphone_profiles, base.playback.headphone_profiles);
        let mut want = base.clone();
        want.playback.headphone_eq = false;
        assert_eq!(r.settings, want, "nothing else moved");

        let mut mixing = Settings::default();
        mixing.mixing.long_blend_bars = 32;
        mixing.mixing.bass_swap = false;
        let r = import_json(&mixing, r#"{"mixing":{"max_tempo_pct":4.0}}"#).unwrap();
        assert_eq!(r.settings.mixing.max_tempo_pct, 4.0);
        assert_eq!(r.settings.mixing.long_blend_bars, 32);
        assert!(!r.settings.mixing.bass_swap);
    }

    #[test]
    fn nested_map_entries_merge_and_change_one_field() {
        let base = with_profile();
        // One field of an existing profile, and a new profile next to it.
        let json = r#"{"playback":{"headphone_profiles":{
            "auto":{"preamp":-3.0},
            "usb":{"name":"DT 770","source":"crinacle","preamp":-2.0,"filters":[]}}}}"#;
        let r = import_json(&base, json).unwrap();
        assert!(r.issues.is_empty(), "{:?}", r.issues);
        let profiles = &r.settings.playback.headphone_profiles;
        assert_eq!(profiles["auto"].preamp, -3.0);
        assert_eq!(profiles["auto"].name, "HD 600");
        assert_eq!(profiles["auto"].filters.len(), 1);
        assert_eq!(profiles["usb"].name, "DT 770");
        assert_eq!(r.settings.playback.volume, 56);
    }

    #[test]
    fn bad_leaf_in_a_partial_section_is_refused_alone() {
        let base = with_profile();
        let json = r#"{"playback":{"volume":"banana","headphone_eq":false,"no_such_key":1},
            "lyrics":{"font_size":31.0}}"#;
        let r = import_json(&base, json).unwrap();
        assert_eq!(r.settings.playback.volume, 56, "bad value keeps the old one");
        assert!(!r.settings.playback.headphone_eq);
        assert_eq!(r.settings.lyrics.font_size, 31.0);
        assert_eq!(r.issues.len(), 2, "{:?}", r.issues);
        assert!(r.issues.iter().any(|i| i.starts_with("playback.volume")), "{:?}", r.issues);
        assert!(r.issues.contains(&"playback.no_such_key: unknown setting".to_string()), "{:?}", r.issues);
        assert_eq!(r.applied, 2, "the unknown key is not counted");
        assert_eq!(r.settings.playback.headphone_profiles, base.playback.headphone_profiles);
    }

    /// Each of these is refused by name, and nothing is changed.
    #[test]
    fn values_out_of_range_and_unknown_choices_are_refused() {
        let base = Settings::default();
        let refused = [
            (r#"{"playback":{"gapless":"maybe"}}"#, r#"playback.gapless: "maybe" ("weak", "yes", "no")"#),
            (r#"{"playback":{"track_fade_secs":-5}}"#, "playback.track_fade_secs: -5 (0 – 10)"),
            (r#"{"playback":{"track_fade_secs":1e300}}"#, "playback.track_fade_secs: "),
            (r#"{"playback":{"volume":200}}"#, "playback.volume: 200 (0 – 100)"),
            (r#"{"playback":{"equalizer":[{"freq":31.5,"gain":40}]}}"#, "playback.equalizer.0.gain: 40"),
            (
                r#"{"playback":{"compressor":{"params":[-24,99,20,250,6,3]}}}"#,
                "playback.compressor.params.ratio",
            ),
            (
                r#"{"playback":{"custom_eq_presets":{"x":[{"freq":100,"gain":99}]}}}"#,
                "playback.custom_eq_presets",
            ),
            (r#"{"appearance":{"zoom":9999}}"#, "appearance.zoom: 9999 (50 – 300)"),
            (r#"{"appearance":{"theme":"nope"}}"#, r#"appearance.theme: "nope" ("#),
            (r#"{"appearance":{"language":"xx"}}"#, "appearance.language: "),
            (r#"{"player_bar":{"volume_width":60000}}"#, "player_bar.volume_width: 60000 (25 – 300)"),
            (r#"{"sidebar":{"width":1e9}}"#, "sidebar.width: "),
            (r#"{"ai_dj":{"set_max":99}}"#, "ai_dj.set_max: 99 (2 – 8)"),
            (r#"{"ai_dj":{"persona":"nobody"}}"#, "ai_dj.persona: "),
            (r#"{"mixing":{"long_blend_bars":9}}"#, "mixing.long_blend_bars: 9 (8, 16)"),
            (r#"{"home":{"sections":["random","nope"]}}"#, r#"home.sections.1: "nope" ("#),
            (r#"{"integrations":{"remote":{"bind":"abc"}}}"#, "integrations.remote.bind: "),
            (r#"{"integrations":{"mcp":{"port":0}}}"#, "integrations.mcp.port: 0 (1024 – 65535)"),
            (r#"{"playback":{"volum":5}}"#, "playback.volum: unknown setting"),
            (r#"{"lyrics":{"sources":["nobody"]}}"#, "lyrics.sources.0: "),
        ];
        for (json, issue) in refused {
            let r = import_json(&base, json).unwrap();
            assert!(r.settings == base, "{json} changed something");
            assert_eq!(r.applied, 0, "{json}");
            assert!(matches!(&r.issues[..], [i] if i.starts_with(issue)), "{json}: {:?}", r.issues);
        }
        // The user's own themes are known to the app only.
        let r =
            import_json_with_themes(&base, r#"{"appearance":{"theme":"mine"}}"#, &["mine".into()]).unwrap();
        assert_eq!((r.settings.appearance.theme.as_str(), r.issues.len()), ("mine", 0));
        // A value that is already set was not chosen here.
        let mut old = base.clone();
        old.mixing.long_blend_bars = 32;
        assert_eq!(import_json(&old, &export_json(&old, "1")).unwrap().settings, old);
    }

    #[test]
    fn an_old_config_still_moves_to_another_computer() {
        let old: Settings = toml::from_str(include_str!("golden_v0_23.toml")).unwrap();
        let r = import_json(&Settings::default(), &export_json(&old, "0.23.0")).unwrap();
        assert!(r.issues.is_empty(), "{:?}", r.issues);
    }

    #[test]
    fn full_export_round_trips_onto_changed_settings() {
        let s = with_profile();
        let r = import_json(&Settings::default(), &export_json(&s, "1")).unwrap();
        assert!(r.issues.is_empty(), "{:?}", r.issues);
        assert_eq!(r.settings, s);
    }

    #[test]
    fn bare_object_and_wrong_files() {
        let r = import_json(&Settings::default(), r#"{"advanced":{"log_level":"info"}}"#).unwrap();
        assert_eq!(r.settings.advanced.log_level, LogLevel::Info);
        assert!(import_json(&Settings::default(), "[1]").is_err());
        assert!(import_json(&Settings::default(), "nope").is_err());
        let feishin = import_json(&Settings::default(), r#"{"general":{},"playback":{}}"#).unwrap_err();
        assert!(feishin.contains("Feishin"));
        assert!(import_json(&Settings::default(), r#"{"format":"other","settings":{}}"#).is_err());
    }

    #[test]
    fn secrets_are_neither_exported_nor_imported() {
        assert!(is_secret_key("github_token") && is_secret_key("ApiKey") && !is_secret_key("theme"));
        assert!(is_secret_key("lastfm_key") && is_secret_key("translation_api_key"));
        let mut v =
            serde_json::json!({"a": {"api_key": "x", "ok": 1}, "password": "p", "l": [{"token": "t"}]});
        strip_secrets(&mut v, None);
        assert_eq!(v, serde_json::json!({"a": {"ok": 1}, "l": [{}]}));
        let r = import_json(&Settings::default(), r#"{"token":"abc","history":{"enabled":false}}"#).unwrap();
        assert!(!r.settings.history.enabled);
        assert!(r.issues.iter().any(|i| i.contains("secrets")));
        let text = export_json(&Settings::default(), "1");
        assert!(!text.to_lowercase().contains("password"));
    }

    #[test]
    fn user_named_presets_survive_export_even_when_named_like_a_secret() {
        let mut s = Settings::default();
        s.playback.save_eq_preset("Secret Sauce");
        s.playback.save_eq_preset("Tokyo Tokens");
        s.sidebar.playlist_order.insert("token-mix".into(), vec!["a".into()]);
        s.lyrics.translation_api_key = "k".into();
        let text = export_json(&s, "1");
        assert!(!text.contains("translation_api_key"), "a secret field is still dropped");
        let r = import_json(&Settings::default(), &text).unwrap();
        assert!(r.issues.is_empty(), "{:?}", r.issues);
        let presets = &r.settings.playback.custom_eq_presets;
        assert!(presets.contains_key("Secret Sauce") && presets.contains_key("Tokyo Tokens"));
        assert_eq!(r.settings.sidebar.playlist_order, s.sidebar.playlist_order);
        assert_eq!(r.settings.lyrics.translation_api_key, "");
    }

    #[test]
    fn old_config_without_advanced_loads_with_defaults() {
        let s: Settings = toml::from_str("[history]\nenabled = false\n").unwrap();
        assert_eq!(s.advanced, AdvancedSettings::default());
        assert!(s.advanced.update_check_on_start);
    }
}
