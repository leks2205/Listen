//! Lyrics: the lookup chain (server / YouTube Music first, then the providers),
//! the per-song override and offset, the search and export dialogs, translation,
//! and following the active line. The view is `ui::lyrics`.

use super::*;
use listen_core::model::Lyrics;
use listen_core::settings::LyricsSettings;
use listen_lyrics::fetch::{self, Options};
use listen_lyrics::providers::{Query, SearchHit, Source};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Keys of the modals (`ui::overlay`).
pub const SEARCH_MODAL: &str = "lyrics-search";
pub const EXPORT_MODAL: &str = "lyrics-export";
pub const GLOSS_MODAL: &str = "lyrics-gloss";
pub const SETTINGS_MODAL: &str = "lyrics-settings";
const OVERRIDES_FILE: &str = "lyrics_overrides.json";
const CLEARED_FILE: &str = "lyrics_cleared.json";
/// Secret-store entry of the translation provider's API key (Azure / Google Cloud, billable).
const TRANSLATION_KEY_ENTRY: &str = "lyrics-translation-api-key";

/// The result a user picked for a song, remembered across sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Override {
    pub source: String,
    pub id: String,
    pub artist: String,
    pub name: String,
}

impl Override {
    fn hit(&self) -> Option<SearchHit> {
        Some(SearchHit {
            source: Source::from_name(&self.source)?,
            id: self.id.clone(),
            artist: self.artist.clone(),
            name: self.name.clone(),
            synced: None,
            score: 0.0,
        })
    }
}

/// The search dialog.
#[derive(Debug, Clone, Default)]
pub struct SearchState {
    /// The song it was opened for: the result is its, whatever plays by then.
    song: Option<Song>,
    pub name: String,
    pub artist: String,
    pub loading: bool,
    pub searched: bool,
    pub hits: Vec<SearchHit>,
    /// The providers that did not answer, when nothing was found.
    pub unreachable: Vec<Source>,
    pub selected: Option<usize>,
    pub preview: Option<Lyrics>,
    pub preview_loading: bool,
    /// Tells a stale answer from the current search / preview.
    pub token: u64,
}

/// The export dialog.
#[derive(Debug, Clone)]
pub struct ExportState {
    pub lyrics: Lyrics,
    pub name: String,
    pub artist: String,
    pub synced: bool,
    pub offset_ms: i32,
    pub offset_text: String,
}

impl ExportState {
    /// The file's text.
    pub fn text(&self) -> String {
        if self.synced && self.lyrics.synced {
            listen_lyrics::export::to_lrc(&self.lyrics, &self.name, &self.artist, self.offset_ms)
        } else {
            listen_lyrics::export::to_txt(&self.lyrics)
        }
    }

    pub fn file_name(&self) -> String {
        listen_lyrics::export::file_name(&self.artist, &self.name, self.synced && self.lyrics.synced)
    }
}

pub struct LyricsUi {
    overrides: HashMap<String, Override>,
    /// Songs whose lyrics the user cleared.
    cleared: BTreeSet<String>,
    /// Where both are kept.
    dir: Option<PathBuf>,
    /// The song the state below belongs to (`server:id`).
    pub key: String,
    /// Session offsets per song (the setting is only the default).
    offsets: HashMap<String, i32>,
    /// What the number input shows while typing (`-`, empty ...).
    pub offset_text: Option<String>,
    /// Everything found for the song; the shown lyrics are `selected`.
    pub candidates: Vec<Lyrics>,
    pub selected: usize,
    /// Online translation, line for line.
    pub translated: Vec<Option<String>>,
    pub translating: bool,
    pub show_translation: bool,
    /// The user asked for an online translation and has not hidden it since:
    /// later songs get theirs too (this session).
    pub want_translation: bool,
    /// Word glosses (Gemini) for the shown lyrics: word form → gloss.
    pub glosses: std::collections::BTreeMap<String, listen_lyrics::gemini::Gloss>,
    pub glossing: bool,
    /// Words mode: Korean words are buttons that open their gloss.
    pub words_mode: bool,
    /// The word whose gloss is open.
    pub gloss_word: Option<String>,
    /// Lute word statuses from the vocab-hub (`Listen::learn_vocab` loads it and asks again once it
    /// is older than `learnable::VOCAB_FRESH`).
    pub vocab: Option<listen_lyrics::vocab::Words>,
    /// Gemini results for the current song (`key`), mirrored to the cache dir.
    ai_cache: listen_lyrics::gemini::SongCache,
    ai_cache_key: String,
    pub search: Option<SearchState>,
    pub export: Option<ExportState>,
    /// Playback position plus offset, for the word highlight.
    pub pos_ms: u64,
    /// Size of the lyrics viewport, once the scrollable reported it.
    pub viewport: Option<iced::Size>,
    /// Bumped when the shown lyrics change (MPRIS publishes them).
    pub rev: u64,
    token: u64,
    /// The lookup whose answer is awaited: [`LyricsMsg::Loaded`] of an older one is dropped.
    pub lookup: u64,
    /// The translation provider's API key, as kept in the secret store (`Listen::translation_api_key`).
    translation_key: String,
}

impl LyricsUi {
    /// `data_dir` makes the overrides and what was cleared persistent; `None` keeps them in memory.
    pub fn new(data_dir: Option<&Path>) -> Self {
        fn read<T: Default + serde::de::DeserializeOwned>(dir: Option<&Path>, name: &str) -> T {
            dir.and_then(|d| std::fs::read_to_string(d.join(name)).ok())
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default()
        }
        Self {
            overrides: read(data_dir, OVERRIDES_FILE),
            cleared: read(data_dir, CLEARED_FILE),
            dir: data_dir.map(Path::to_path_buf),
            key: String::new(),
            offsets: HashMap::new(),
            offset_text: None,
            candidates: Vec::new(),
            selected: 0,
            translated: Vec::new(),
            translating: false,
            show_translation: true,
            want_translation: false,
            glosses: Default::default(),
            glossing: false,
            words_mode: false,
            gloss_word: None,
            vocab: None,
            ai_cache: Default::default(),
            ai_cache_key: String::new(),
            search: None,
            export: None,
            pos_ms: 0,
            viewport: None,
            rev: 0,
            token: 0,
            lookup: 0,
            translation_key: String::new(),
        }
    }

    pub fn override_for(&self, key: &str) -> Option<&Override> {
        self.overrides.get(key)
    }

    fn set_override(&mut self, key: &str, o: Option<Override>) {
        match o {
            Some(o) => self.overrides.insert(key.to_string(), o),
            None => self.overrides.remove(key),
        };
        self.save(OVERRIDES_FILE, &self.overrides);
    }

    /// Whether the user cleared the song's lyrics: they are not looked up until a refresh or a pick.
    pub fn is_cleared(&self, key: &str) -> bool {
        self.cleared.contains(key)
    }

    fn set_cleared(&mut self, key: &str, cleared: bool) {
        let changed = if cleared { self.cleared.insert(key.to_string()) } else { self.cleared.remove(key) };
        if changed {
            self.save(CLEARED_FILE, &self.cleared);
        }
    }

    fn save(&self, name: &str, value: &impl Serialize) {
        let Some(dir) = &self.dir else { return };
        let _ = std::fs::create_dir_all(dir);
        let saved = serde_json::to_string_pretty(value).map_err(|e| e.to_string()).and_then(|j| {
            listen_core::files::write_atomic(&dir.join(name), j.as_ref()).map_err(|e| e.to_string())
        });
        if let Err(e) = saved {
            tracing::warn!("saving {name}: {e}");
        }
    }

    /// The offset of the current song, ms.
    pub fn offset_ms(&self, settings: &LyricsSettings) -> i32 {
        self.offsets.get(&self.key).copied().unwrap_or(settings.delay_ms)
    }

    fn shown_translation<'a>(&'a self, line: &'a listen_core::model::LyricLine, i: usize) -> Option<&'a str> {
        if !self.show_translation {
            return None;
        }
        line.translation.as_deref().or_else(|| self.translated.get(i).and_then(|t| t.as_deref()))
    }

    /// The translation to show under line `i` of `lyrics`.
    pub fn translation_of<'a>(&'a self, lyrics: &'a Lyrics, i: usize) -> Option<&'a str> {
        lyrics.lines.get(i).and_then(|l| self.shown_translation(l, i))
    }

    /// Whether the translation button shows as on: a translation is there and shown.
    pub fn translation_on(&self, lyrics: Option<&Lyrics>) -> bool {
        self.show_translation && lyrics.is_some_and(|l| self.has_translation(l))
    }

    /// Whether the lyrics have a translation to toggle (from the provider or online).
    pub fn has_translation(&self, lyrics: &Lyrics) -> bool {
        listen_lyrics::has_translation(lyrics) || self.translated.iter().any(Option::is_some)
    }

    fn next_token(&mut self) -> u64 {
        self.token += 1;
        self.token
    }
}

/// A change in the lyrics settings.
#[derive(Debug, Clone, PartialEq)]
pub enum LyricsSetting {
    Follow(bool),
    PreferLocal(bool),
    Romaji(bool),
    Furigana(bool),
    NeteaseTranslation(bool),
    AutoTranslation(bool),
    TranslationProvider(String),
    TranslationKey(String),
    TranslationLanguage(String),
    VocabHubUrl(String),
    DelayMs(i32),
    Alignment(String),
    FontSize(f32),
    FontSizeUnsync(f32),
    Gap(f32),
    GapUnsync(f32),
    PaddingLeft(f32),
    PaddingRight(f32),
    FollowAlignment(i32),
    LeadMs(u32),
    Opacity(f32),
    Scale(f32),
    ShowMatch(bool),
    ShowProvider(bool),
    /// A provider on or off (turning on appends it to the order).
    Source(String, bool),
    /// A provider one place up (-1) or down (1) in the order.
    MoveSource(String, i32),
}

impl LyricsSetting {
    pub fn apply(self, s: &mut LyricsSettings) {
        match self {
            Self::Follow(v) => s.follow = v,
            Self::PreferLocal(v) => s.prefer_local = v,
            Self::Romaji(v) => {
                s.enable_romaji = v;
                if v {
                    listen_lyrics::furigana::warm_up();
                }
            }
            Self::Furigana(v) => {
                s.enable_furigana = v;
                if v {
                    listen_lyrics::furigana::warm_up();
                }
            }
            Self::NeteaseTranslation(v) => s.enable_netease_translation = v,
            Self::AutoTranslation(v) => s.enable_auto_translation = v,
            Self::TranslationProvider(v) => s.translation_api_provider = v,
            Self::TranslationKey(_) => {
                unreachable!(
                    "the translation key goes to the secret store (Listen::set_translation_key), not here"
                )
            }
            Self::TranslationLanguage(v) => s.translation_target_language = v,
            Self::VocabHubUrl(v) => s.vocab_hub_url = v.trim().to_string(),
            Self::DelayMs(v) => s.delay_ms = v.clamp(-10_000, 10_000),
            Self::Alignment(v) => s.alignment = v,
            Self::FontSize(v) => s.font_size = v.clamp(8.0, 72.0).round(),
            Self::FontSizeUnsync(v) => s.font_size_unsync = v.clamp(8.0, 72.0).round(),
            Self::Gap(v) => s.gap = v.clamp(0.0, 50.0).round(),
            Self::GapUnsync(v) => s.gap_unsync = v.clamp(0.0, 50.0).round(),
            Self::PaddingLeft(v) => s.padding_left = v.clamp(0.0, 50.0).round(),
            Self::PaddingRight(v) => s.padding_right = v.clamp(0.0, 50.0).round(),
            Self::FollowAlignment(v) => s.follow_scroll_alignment = v.clamp(-50, 50),
            Self::LeadMs(v) => s.line_lead_time_ms = v.min(3000),
            Self::Opacity(v) => s.opacity_non_active = (v.clamp(0.0, 1.0) * 100.0).round() / 100.0,
            Self::Scale(v) => s.scale_non_active = (v.clamp(0.5, 1.0) * 100.0).round() / 100.0,
            Self::ShowMatch(v) => s.show_match = v,
            Self::ShowProvider(v) => s.show_provider = v,
            Self::Source(name, on) => {
                s.sources.retain(|n| *n != name);
                if on && Source::from_name(&name).is_some() {
                    s.sources.push(name);
                }
            }
            Self::MoveSource(name, by) => {
                if let Some(i) = s.sources.iter().position(|n| *n == name) {
                    let j = (i as i32 + by).clamp(0, s.sources.len() as i32 - 1) as usize;
                    s.sources.swap(i, j);
                }
            }
        }
    }
}

/// The lyrics view's messages.
#[derive(Debug, Clone)]
pub enum LyricsMsg {
    /// A lookup ([`LyricsUi::lookup`]) finished: what it found, the shown one first.
    Loaded(u64, Vec<Lyrics>),
    /// Offset buttons: ±50 ms.
    OffsetStep(i32),
    OffsetInput(String),
    /// The lyrics scrollable's size.
    Viewport(iced::Size),
    /// Remove the override and the lyrics, and look for none until a refresh.
    Clear,
    /// Look the song up again.
    Refresh,
    /// Pick one of the found lyrics (the language / version picker).
    Version(usize),
    /// The Translation button.
    Translation,
    /// The online translation of the lyrics shown at that revision ([`LyricsUi::rev`]); like the next two, it
    /// is dropped when others are shown by then.
    Translated(u64, Option<Vec<Option<String>>>),
    /// Gemini translation for (revision, language): cached on success.
    GeminiTranslated(u64, String, Result<Vec<Option<String>>, String>),
    /// The WORDS button: Korean words become buttons with their gloss.
    WordsMode,
    Glossed(u64, String, Result<std::collections::BTreeMap<String, listen_lyrics::gemini::Gloss>, String>),
    /// A word was clicked in words mode.
    Word(String),
    SearchOpen,
    SearchClose,
    SearchName(String),
    SearchArtist(String),
    SearchRun,
    SearchResults(u64, Vec<SearchHit>),
    /// Nothing was found, and these providers could not be reached.
    SearchFailed(u64, Vec<Source>),
    SearchPick(usize),
    Preview(u64, Option<Lyrics>),
    SearchApply,
    /// Export the previewed result.
    SearchExport,
    ExportOpen,
    ExportSynced(bool),
    ExportOffset(String),
    ExportSave,
    SettingsOpen,
}

/// Where exports go: the user's Downloads folder.
fn export_dir() -> PathBuf {
    directories::UserDirs::new()
        .and_then(|d| d.download_dir().map(Path::to_path_buf))
        .or_else(|| directories::UserDirs::new().map(|d| d.home_dir().to_path_buf()))
        .unwrap_or_else(std::env::temp_dir)
}

/// Writes `text` as `dir/name`, or `name (2)` etc. when it exists.
pub fn write_export(dir: &Path, name: &str, text: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let (stem, ext) = name.rsplit_once('.').unwrap_or((name, ""));
    let mut path = dir.join(name);
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{stem} ({n}).{ext}"));
        n += 1;
    }
    listen_core::files::write_atomic(path.as_ref(), text.as_ref())?;
    Ok(path)
}

impl Listen {
    /// `server:id`: one exact song on one server (lyrics, vocal maps, word lists and other per-song
    /// caches). Not to be confused with `listen_core::versions::song_key`, which folds every version
    /// of a song (radio edit, MV, live) into one key for the DJs' dedupe and exclusions.
    pub fn server_song_key(song: &Song) -> String {
        format!("{}:{}", song.server_id.0, song.id)
    }

    /// Looks the playing song's lyrics up, unless that already happened.
    pub(crate) fn load_lyrics(&mut self) -> Task<Message> {
        self.lyric_active = None;
        let Some(song) = self.queue.current().map(|i| i.song.clone()) else {
            self.lyrics_song = None;
            self.lyrics_ui.candidates.clear();
            self.drop_shown_lyrics();
            self.drop_lyrics_lookup();
            return Task::none();
        };
        let key = Self::server_song_key(&song);
        if self.lyrics_song.as_ref() == Some(&key) {
            return Task::none();
        }
        self.lyrics_song = Some(key);
        self.lookup_lyrics(song)
    }

    /// An answer still on its way is not wanted any more. Returns the number of the next lookup.
    fn drop_lyrics_lookup(&mut self) -> u64 {
        self.lyrics_loading = false;
        self.lyrics_ui.lookup = self.lyrics_ui.next_token();
        self.lyrics_ui.lookup
    }

    /// Shows no lyrics. A translation or word meanings still on their way belong to what was shown.
    fn drop_shown_lyrics(&mut self) {
        self.lyrics = None;
        self.lyric_active = None;
        let ui = &mut self.lyrics_ui;
        ui.translated.clear();
        ui.translating = false;
        ui.glosses.clear();
        ui.glossing = false;
        ui.gloss_word = None;
        ui.rev += 1;
    }

    fn lookup_lyrics(&mut self, song: Song) -> Task<Message> {
        let lookup = self.drop_lyrics_lookup();
        self.drop_shown_lyrics();
        let key = Self::server_song_key(&song);
        let ui = &mut self.lyrics_ui;
        if ui.key != key {
            ui.key = key.clone();
            ui.offset_text = None;
            ui.show_translation = true;
        }
        ui.candidates.clear();
        ui.selected = 0;
        let s = &self.config.settings.lyrics;
        let ovr = ui.override_for(&key).cloned();
        if self.demo || (ovr.is_none() && (!s.fetch || ui.is_cleared(&key))) {
            return Task::none();
        }
        self.lyrics_loading = true;
        let fetch_on = s.fetch;
        let opts = Options {
            sources: Source::parse_list(&s.sources),
            netease_translation: s.enable_netease_translation,
        };
        let prefer_local = s.prefer_local;
        let source = self.sources.get(&song.server_id).cloned();
        let http = self.http.clone();
        Task::perform(
            async move {
                if let Some(hit) = ovr.as_ref().and_then(Override::hit)
                    && let Some(l) = fetch::get(&http, &hit, &opts).await
                {
                    return vec![l];
                }
                let server = match source {
                    Some(s) => s.lyrics(&song).await.ok().flatten().filter(|l| !l.lines.is_empty()),
                    None => None,
                };
                if !fetch_on || opts.sources.is_empty() || fetch::local_settles(server.as_ref(), prefer_local)
                {
                    return server.into_iter().collect();
                }
                let remote = fetch::auto(&http, &song, &opts).await;
                let mut found = Vec::new();
                if let Some(chosen) = fetch::choose(server.clone(), remote.clone(), prefer_local) {
                    found.push(chosen.clone());
                    found.extend([server, remote].into_iter().flatten().filter(|l| *l != chosen));
                }
                found
            },
            move |found| Message::Lyrics(LyricsMsg::Loaded(lookup, found)),
        )
    }

    /// The song playing now, if any.
    pub(crate) fn lyrics_song_now(&self) -> Option<Song> {
        self.queue.current().map(|i| i.song.clone())
    }

    /// Whether the lyrics are on screen (the full-screen tab; the panels add theirs).
    pub(crate) fn lyrics_visible(&self) -> bool {
        self.fullscreen && self.fullscreen_tab == FullscreenTab::Lyrics
    }

    /// Scrolls the lyrics so the active line sits where the settings say, in
    /// the full-screen tab and in the sidebar panel (both use `ui::lyrics`).
    pub(crate) fn scroll_lyrics(&self) -> Task<Message> {
        let s = &self.config.settings.lyrics;
        let Some(i) = self.lyric_active.filter(|_| s.follow) else { return Task::none() };
        let Some(y) = ui::lyrics::follow_offset(self, i) else { return Task::none() };
        let to = |id: &'static str| {
            iced::widget::operation::scroll_to(
                iced::widget::Id::new(id),
                scrollable::AbsoluteOffset { x: 0.0, y },
            )
        };
        let mut tasks = Vec::new();
        if self.lyrics_visible() {
            tasks.push(to(ui::lyrics::LYRICS_ID));
        }
        if self.queue_panel_lyrics_shown() {
            tasks.push(to(ui::queue::PANEL_LYRICS_ID));
        }
        Task::batch(tasks)
    }

    /// Follows the playback position: the active line, the word highlight.
    pub(crate) fn lyrics_tick(&mut self, pos: Duration) -> Option<Task<Message>> {
        let lyrics = self.lyrics.as_ref()?;
        let s = &self.config.settings.lyrics;
        let offset = self.lyrics_ui.offset_ms(s);
        let lead = Duration::from_millis(s.line_lead_time_ms.into());
        let pos = if offset >= 0 {
            pos + Duration::from_millis(offset as u64)
        } else {
            pos.saturating_sub(Duration::from_millis(offset.unsigned_abs().into()))
        };
        if listen_lyrics::has_word_sync(lyrics) {
            self.lyrics_ui.pos_ms = pos.as_millis() as u64;
        }
        let active = listen_lyrics::active_line(lyrics, pos, lead);
        if active == self.lyric_active {
            return None;
        }
        self.lyric_active = active;
        Some(self.scroll_lyrics())
    }

    /// The lyrics as one text for MPRIS (`xesam:asText`): LRC when synchronized.
    pub fn lyrics_mpris_text(&self) -> Option<String> {
        let l = self.lyrics.as_ref()?;
        let offset = self.lyrics_ui.offset_ms(&self.config.settings.lyrics);
        let song = self.queue.current().map(|i| &i.song);
        let (name, artist) = song
            .map(|s| (s.title.as_str(), s.artists.first().map(|a| a.name.as_str()).unwrap_or_default()))
            .unwrap_or_default();
        Some(if l.synced {
            listen_lyrics::export::to_lrc(l, name, artist, offset)
        } else {
            listen_lyrics::export::to_txt(l)
        })
    }

    /// Shows one of the found lyrics, with the translation and word meanings the user wants: asked for when
    /// `ask`, else only the stored ones.
    fn show_candidate(&mut self, i: usize, ask: bool) -> Task<Message> {
        self.drop_shown_lyrics();
        self.lyrics_ui.selected = i;
        self.lyrics = self.lyrics_ui.candidates.get(i).cloned();
        let auto = self.config.settings.lyrics.enable_auto_translation;
        let inline = self.lyrics.as_ref().is_some_and(listen_lyrics::has_translation);
        let mut tasks = vec![self.scroll_lyrics()];
        let translate = (auto || self.lyrics_ui.want_translation) && !inline;
        let words = self.lyrics_ui.words_mode && self.glosses_available();
        if !ask {
            let _ = translate && self.stored_translation();
            let _ = words && self.stored_glosses();
            return Task::batch(tasks);
        }
        if translate {
            tasks.push(self.translate_lyrics());
        }
        if words {
            tasks.push(self.load_glosses());
        }
        tasks.push(self.learn_record_shown());
        Task::batch(tasks)
    }

    /// Whether the Translation button can translate: a provider with its key (Gemini uses the
    /// AI DJ's key).
    pub(crate) fn translation_configured(&self) -> bool {
        let s = &self.config.settings.lyrics;
        if s.translation_api_provider == listen_lyrics::gemini::PROVIDER {
            return self.gemini_key().is_some();
        }
        !s.translation_api_provider.is_empty() && !self.translation_api_key().is_empty()
    }

    /// The translation provider's API key: the secret store's copy, else one still in the settings (written
    /// by an older version or imported from Feishin, moved by `translation_key_migrate`).
    pub(crate) fn translation_api_key(&self) -> &str {
        match self.lyrics_ui.translation_key.trim() {
            "" => self.config.settings.lyrics.translation_api_key.trim(),
            kept => kept,
        }
    }

    /// Start-up: the key from the secret store, and a key still in config.toml moved there.
    pub(super) fn translation_key_boot(&mut self) {
        if self.demo {
            return;
        }
        let id = listen_core::model::ServerId(TRANSLATION_KEY_ENTRY.into());
        if let Some(key) = self.secrets.as_ref().and_then(|s| s.get(&id)) {
            self.lyrics_ui.translation_key = key;
        }
        self.translation_key_migrate();
    }

    /// Moves a key found in the settings into the secret store and blanks the field, because config.toml is
    /// not private. When the store refuses it, the field keeps the key so translation goes on working.
    pub(super) fn translation_key_migrate(&mut self) {
        let legacy = self.config.settings.lyrics.translation_api_key.trim().to_string();
        if legacy.is_empty() || self.demo || self.ephemeral {
            return;
        }
        let Some(secrets) = &self.secrets else { return };
        if secrets.set(&listen_core::model::ServerId(TRANSLATION_KEY_ENTRY.into()), &legacy) {
            self.lyrics_ui.translation_key = legacy;
            self.config.settings.lyrics.translation_api_key.clear();
            self.save_config();
            tracing::info!("moved the lyrics translation API key from config.toml into the secret store");
        } else {
            tracing::warn!("could not store the lyrics translation API key; it stays in config.toml");
        }
    }

    /// The key typed in the settings: kept in the secret store, never in config.toml (the caller saves the
    /// config, which drops a key an older version left there).
    pub(super) fn set_translation_key(&mut self, key: String) {
        let trimmed = key.trim().to_string();
        self.lyrics_ui.translation_key = key;
        self.config.settings.lyrics.translation_api_key.clear();
        if self.demo || self.ephemeral {
            return;
        }
        let Some(secrets) = &self.secrets else { return };
        let id = listen_core::model::ServerId(TRANSLATION_KEY_ENTRY.into());
        if trimmed.is_empty() {
            secrets.delete(&id);
        } else if !secrets.set(&id, &trimmed) {
            // Kept where it worked before rather than lost at the next start.
            self.config.settings.lyrics.translation_api_key = trimmed;
        }
    }

    pub(crate) fn gemini_key(&self) -> Option<String> {
        self.dj.key.clone().filter(|k| !k.trim().is_empty())
    }

    /// Whether words mode can be offered: Hangul in the lyrics and a Gemini key.
    pub(crate) fn glosses_available(&self) -> bool {
        !self.demo
            && self.gemini_key().is_some()
            && self.lyrics.as_ref().is_some_and(|l| {
                listen_lyrics::gemini::has_hangul(&l.lines.iter().map(|l| l.text.clone()).collect::<Vec<_>>())
            })
    }

    fn ai_cache_dir(&self) -> Option<PathBuf> {
        self.paths.as_ref().map(|p| p.cache_dir.join("lyrics-ai"))
    }

    /// The song's Gemini cache, loaded from disk when the song changed.
    fn ai_cache(&mut self) -> &mut listen_lyrics::gemini::SongCache {
        let key = self.lyrics_ui.key.clone();
        if self.lyrics_ui.ai_cache_key != key {
            self.lyrics_ui.ai_cache = match self.ai_cache_dir() {
                Some(dir) => listen_lyrics::gemini::SongCache::load(&dir, &key),
                None => Default::default(),
            };
            self.lyrics_ui.ai_cache_key = key;
        }
        &mut self.lyrics_ui.ai_cache
    }

    fn save_ai_cache(&self) {
        if let Some(dir) = self.ai_cache_dir()
            && let Err(e) = self.lyrics_ui.ai_cache.save(&dir, &self.lyrics_ui.ai_cache_key)
        {
            tracing::warn!("lyrics cache not saved: {e}");
        }
    }

    fn shown_lines(&self) -> Vec<String> {
        self.lyrics.as_ref().map(|l| l.lines.iter().map(|l| l.text.clone()).collect()).unwrap_or_default()
    }

    /// The glosses' language: the app language (German or English).
    fn gloss_language() -> (&'static str, &'static str) {
        if crate::i18n::language() == "de" { ("de", "German") } else { ("en", "English") }
    }

    /// Lays Gemini's stored translation of the shown lyrics over them; whether there is one.
    fn stored_translation(&mut self) -> bool {
        let s = &self.config.settings.lyrics;
        if s.translation_api_provider != listen_lyrics::gemini::PROVIDER {
            return false;
        }
        let lang = s.translation_target_language.clone();
        let lines = self.shown_lines();
        let Some(hit) = self.ai_cache().translation(&lang, &lines).cloned() else { return false };
        tracing::info!("Gemini lyric translation ({lang}) from the cache");
        self.lyrics_ui.translated = hit;
        true
    }

    /// Takes the stored word meanings of the shown lyrics; whether there are any.
    fn stored_glosses(&mut self) -> bool {
        let lang = Self::gloss_language().0;
        let lines = self.shown_lines();
        let Some(hit) = self.ai_cache().glossary(lang, &lines).cloned() else { return false };
        tracing::info!("Gemini lyric glosses ({lang}) from the cache");
        self.lyrics_ui.glosses = hit;
        true
    }

    fn translate_with_gemini(&mut self) -> Task<Message> {
        let Some(key) = self.gemini_key() else { return Task::none() };
        if self.stored_translation() {
            self.lyrics_ui.show_translation = true;
            return Task::none();
        }
        let lang = self.config.settings.lyrics.translation_target_language.clone();
        let lines = self.shown_lines();
        let language = listen_lyrics::translate::LANGUAGES
            .iter()
            .find(|(c, _)| *c == lang)
            .map_or("English", |(_, n)| *n)
            .to_string();
        let model = self.config.settings.ai_dj.text_model.clone();
        let http = self.http.clone();
        let rev = self.lyrics_ui.rev;
        self.lyrics_ui.translating = true;
        Task::perform(
            async move {
                listen_lyrics::gemini::translate(&http, &key, &model, &language, &lines)
                    .await
                    .map_err(|e| e.to_string())
            },
            move |r| Message::Lyrics(LyricsMsg::GeminiTranslated(rev, lang.clone(), r)),
        )
    }

    fn load_glosses(&mut self) -> Task<Message> {
        let Some(key) = self.gemini_key() else { return Task::none() };
        if self.lyrics_ui.glossing || !self.lyrics_ui.glosses.is_empty() {
            return Task::none();
        }
        if self.stored_glosses() {
            return self.learn_record_shown();
        }
        let (lang, language) = Self::gloss_language();
        let lines = self.shown_lines();
        let model = self.config.settings.ai_dj.text_model.clone();
        let http = self.http.clone();
        let rev = self.lyrics_ui.rev;
        self.lyrics_ui.glossing = true;
        Task::perform(
            async move {
                listen_lyrics::gemini::glosses(&http, &key, &model, language, &lines)
                    .await
                    .map_err(|e| e.to_string())
            },
            move |r| Message::Lyrics(LyricsMsg::Glossed(rev, lang.to_string(), r)),
        )
    }

    /// The word list arrives as `LearnMsg::Vocab` (`app/learnable.rs` owns its loading and freshness).
    fn load_vocab(&mut self) -> Task<Message> {
        self.learn_vocab()
    }

    fn translate_lyrics(&mut self) -> Task<Message> {
        if self.lyrics.is_none() || self.demo || !self.translation_configured() || self.lyrics_ui.translating
        {
            return Task::none();
        }
        if self.config.settings.lyrics.translation_api_provider == listen_lyrics::gemini::PROVIDER {
            return self.translate_with_gemini();
        }
        let Some(lyrics) = &self.lyrics else { return Task::none() };
        let s = &self.config.settings.lyrics;
        let (provider, key, target) = (
            s.translation_api_provider.clone(),
            self.translation_api_key().to_string(),
            s.translation_target_language.clone(),
        );
        let lines: Vec<String> = lyrics.lines.iter().map(|l| l.text.clone()).collect();
        let http = self.http.clone();
        let rev = self.lyrics_ui.rev;
        self.lyrics_ui.translating = true;
        Task::perform(
            async move { listen_lyrics::translate::translate(&http, &provider, &key, &target, &lines).await },
            move |r| Message::Lyrics(LyricsMsg::Translated(rev, r)),
        )
    }

    pub(crate) fn on_lyrics(&mut self, msg: LyricsMsg) -> Task<Message> {
        match msg {
            LyricsMsg::Loaded(lookup, found) => {
                if self.lyrics_ui.lookup != lookup {
                    return Task::none();
                }
                self.lyrics_loading = false;
                self.lyrics_ui.candidates = found;
                return self.show_candidate(0, true);
            }
            LyricsMsg::OffsetStep(delta) => {
                let cur = self.lyrics_ui.offset_ms(&self.config.settings.lyrics);
                let key = self.lyrics_ui.key.clone();
                self.lyrics_ui.offsets.insert(key, cur.saturating_add(delta).clamp(-60_000, 60_000));
                self.lyrics_ui.offset_text = None;
            }
            LyricsMsg::OffsetInput(text) => {
                let t = text.trim();
                if let Ok(v) = t.parse::<i32>() {
                    let key = self.lyrics_ui.key.clone();
                    self.lyrics_ui.offsets.insert(key, v.clamp(-60_000, 60_000));
                }
                if t.is_empty() || t == "-" || t.parse::<i32>().is_ok() {
                    self.lyrics_ui.offset_text = Some(text);
                }
            }
            LyricsMsg::Viewport(size) => self.lyrics_ui.viewport = Some(size),
            LyricsMsg::Clear => {
                let Some(song) = self.lyrics_song_now() else { return Task::none() };
                let key = Self::server_song_key(&song);
                self.lyrics_ui.set_override(&key, None);
                self.lyrics_ui.set_cleared(&key, true);
                self.lyrics_song = Some(key);
                return self.lookup_lyrics(song);
            }
            LyricsMsg::Refresh => {
                let Some(song) = self.lyrics_song_now() else { return Task::none() };
                let key = Self::server_song_key(&song);
                self.lyrics_ui.set_cleared(&key, false);
                self.lyrics_song = Some(key);
                return self.lookup_lyrics(song);
            }
            LyricsMsg::Version(i) => {
                if i != self.lyrics_ui.selected && i < self.lyrics_ui.candidates.len() {
                    return self.show_candidate(i, false);
                }
            }
            LyricsMsg::Translation => {
                let ui = &mut self.lyrics_ui;
                let has = self.lyrics.as_ref().is_some_and(|l| ui.has_translation(l));
                if has {
                    ui.show_translation = !ui.show_translation;
                    if !ui.translated.is_empty() {
                        ui.want_translation = ui.show_translation;
                    }
                } else if self.translation_configured() {
                    self.lyrics_ui.show_translation = true;
                    self.lyrics_ui.want_translation = true;
                    return self.translate_lyrics();
                } else {
                    self.toast_info(
                        "Choose a translation provider and enter its API key under Settings > Playback > Lyrics."
                            .into(),
                    );
                }
            }
            LyricsMsg::Translated(rev, result) => {
                if self.lyrics_ui.rev != rev {
                    return Task::none();
                }
                self.lyrics_ui.translating = false;
                match result {
                    Some(lines) if lines.len() == self.lyrics.as_ref().map_or(0, |l| l.lines.len()) => {
                        self.lyrics_ui.translated = lines;
                        self.lyrics_ui.show_translation = true;
                    }
                    _ => self.toast_error(
                        "The translation did not work. Check the provider and the API key.".into(),
                    ),
                }
            }
            LyricsMsg::GeminiTranslated(rev, lang, result) => {
                if self.lyrics_ui.rev != rev {
                    return Task::none();
                }
                self.lyrics_ui.translating = false;
                let lines = self.shown_lines();
                match result {
                    Ok(out) if out.len() == lines.len() => {
                        self.ai_cache().put_translation(&lang, &lines, out.clone());
                        self.save_ai_cache();
                        self.lyrics_ui.translated = out;
                        self.lyrics_ui.show_translation = true;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!("Gemini lyric translation failed: {e}");
                        self.toast_error(crate::i18n::trf("The translation did not work: {}", &[&e]));
                    }
                }
            }
            LyricsMsg::WordsMode => {
                let ui = &mut self.lyrics_ui;
                ui.words_mode = !ui.words_mode;
                if ui.words_mode {
                    return Task::batch([self.load_glosses(), self.load_vocab(), self.learn_shown_words()]);
                }
            }
            LyricsMsg::Glossed(rev, lang, result) => {
                if self.lyrics_ui.rev != rev {
                    return Task::none();
                }
                self.lyrics_ui.glossing = false;
                match result {
                    Ok(words) => {
                        let lines = self.shown_lines();
                        self.ai_cache().put_glosses(&lang, &lines, words.clone());
                        self.save_ai_cache();
                        self.lyrics_ui.glosses = words;
                        return self.learn_record_shown();
                    }
                    Err(e) => {
                        tracing::warn!("Gemini lyric glosses failed: {e}");
                        self.lyrics_ui.words_mode = false;
                        self.toast_error(crate::i18n::trf("The word meanings did not load: {}", &[&e]));
                    }
                }
            }
            LyricsMsg::Word(w) => {
                self.lyrics_ui.gloss_word = Some(w);
                self.open_modal(GLOSS_MODAL);
                return Task::batch([self.load_glosses(), self.load_vocab()]);
            }
            LyricsMsg::SearchOpen => {
                let song = self.lyrics_song_now();
                let (name, artist) = song
                    .as_ref()
                    .map(|s| (s.title.clone(), s.artists.first().map(|a| a.name.clone()).unwrap_or_default()))
                    .unwrap_or_default();
                self.lyrics_ui.search = Some(SearchState { song, name, artist, ..SearchState::default() });
                self.open_modal(SEARCH_MODAL);
                return self.run_lyrics_search();
            }
            LyricsMsg::SearchClose => {
                self.lyrics_ui.search = None;
                self.lyrics_ui.export = None;
                self.close_modal();
            }
            LyricsMsg::SearchName(v) => {
                if let Some(s) = &mut self.lyrics_ui.search {
                    s.name = v;
                }
            }
            LyricsMsg::SearchArtist(v) => {
                if let Some(s) = &mut self.lyrics_ui.search {
                    s.artist = v;
                }
            }
            LyricsMsg::SearchRun => return self.run_lyrics_search(),
            LyricsMsg::SearchResults(token, hits) => {
                if let Some(s) = self.lyrics_ui.search.as_mut().filter(|s| s.token == token) {
                    s.loading = false;
                    s.searched = true;
                    s.hits = hits;
                    s.selected = None;
                    s.preview = None;
                }
            }
            LyricsMsg::SearchFailed(token, sources) => {
                if let Some(s) = self.lyrics_ui.search.as_mut().filter(|s| s.token == token) {
                    s.loading = false;
                    s.searched = true;
                    s.unreachable = sources;
                }
            }
            LyricsMsg::SearchPick(i) => {
                let Some(s) = self.lyrics_ui.search.as_mut() else { return Task::none() };
                let Some(hit) = s.hits.get(i).cloned() else { return Task::none() };
                s.selected = Some(i);
                s.preview = None;
                s.preview_loading = !self.demo;
                if self.demo {
                    return Task::none();
                }
                let token = self.lyrics_ui.next_token();
                if let Some(s) = self.lyrics_ui.search.as_mut() {
                    s.token = token;
                }
                let http = self.http.clone();
                let opts = Options {
                    sources: vec![],
                    netease_translation: self.config.settings.lyrics.enable_netease_translation,
                };
                return Task::perform(async move { fetch::get(&http, &hit, &opts).await }, move |l| {
                    Message::Lyrics(LyricsMsg::Preview(token, l))
                });
            }
            LyricsMsg::Preview(token, lyrics) => {
                if let Some(s) = self.lyrics_ui.search.as_mut().filter(|s| s.token == token) {
                    s.preview_loading = false;
                    s.preview = lyrics;
                }
            }
            LyricsMsg::SearchApply => {
                let Some(s) = self.lyrics_ui.search.take() else { return Task::none() };
                let (Some(hit), Some(song)) = (s.selected.and_then(|i| s.hits.get(i)).cloned(), s.song)
                else {
                    return Task::none();
                };
                let key = Self::server_song_key(&song);
                self.lyrics_ui.set_cleared(&key, false);
                self.lyrics_ui.set_override(
                    &key,
                    Some(Override {
                        source: hit.source.name().to_string(),
                        id: hit.id,
                        artist: hit.artist,
                        name: hit.name,
                    }),
                );
                self.close_modal();
                if self.lyrics_song_now().is_none_or(|now| Self::server_song_key(&now) != key) {
                    return Task::none();
                }
                self.lyrics_song = Some(key);
                // The preview is already the lyrics: show it right away.
                if let Some(l) = s.preview {
                    self.drop_lyrics_lookup();
                    self.lyrics_ui.candidates = vec![l];
                    return self.show_candidate(0, true);
                }
                return self.lookup_lyrics(song);
            }
            LyricsMsg::SearchExport => {
                let Some(s) = &self.lyrics_ui.search else { return Task::none() };
                let (Some(l), Some(hit)) = (s.preview.clone(), s.selected.and_then(|i| s.hits.get(i))) else {
                    return Task::none();
                };
                let offset_ms = self.config.settings.lyrics.delay_ms;
                self.lyrics_ui.export = Some(ExportState {
                    synced: l.synced,
                    lyrics: l,
                    name: hit.name.clone(),
                    artist: hit.artist.clone(),
                    offset_ms,
                    offset_text: offset_ms.to_string(),
                });
                self.open_modal(EXPORT_MODAL);
            }
            LyricsMsg::ExportOpen => {
                let (Some(l), Some(song)) = (self.lyrics.clone(), self.lyrics_song_now()) else {
                    return Task::none();
                };
                let offset_ms = self.lyrics_ui.offset_ms(&self.config.settings.lyrics);
                // Left with Escape: only the export of a search result goes back to the search.
                self.lyrics_ui.search = None;
                self.lyrics_ui.export = Some(ExportState {
                    synced: l.synced,
                    lyrics: l,
                    name: song.title.clone(),
                    artist: song.artists.first().map(|a| a.name.clone()).unwrap_or_default(),
                    offset_ms,
                    offset_text: offset_ms.to_string(),
                });
                self.open_modal(EXPORT_MODAL);
            }
            LyricsMsg::ExportSynced(v) => {
                if let Some(e) = &mut self.lyrics_ui.export {
                    e.synced = v;
                }
            }
            LyricsMsg::ExportOffset(text) => {
                if let Some(e) = &mut self.lyrics_ui.export {
                    if let Ok(v) = text.trim().parse::<i32>() {
                        e.offset_ms = v;
                    }
                    e.offset_text = text;
                }
            }
            LyricsMsg::ExportSave => {
                let Some(e) = self.lyrics_ui.export.take() else { return Task::none() };
                let dir = if self.demo { std::env::temp_dir() } else { export_dir() };
                match write_export(&dir, &e.file_name(), &e.text()) {
                    Ok(path) => self.toast_success(format!("Saved {}", path.display())),
                    Err(err) => self.toast_error(format!("Could not save the lyrics: {err}")),
                }
                // Back to the search dialog when the export came from there.
                if self.lyrics_ui.search.is_some() {
                    self.open_modal(SEARCH_MODAL);
                } else {
                    self.close_modal();
                }
            }
            LyricsMsg::SettingsOpen => self.open_modal(SETTINGS_MODAL),
        }
        Task::none()
    }

    fn run_lyrics_search(&mut self) -> Task<Message> {
        let token = self.lyrics_ui.next_token();
        let Some(s) = self.lyrics_ui.search.as_mut() else { return Task::none() };
        s.token = token;
        s.hits.clear();
        s.unreachable.clear();
        s.selected = None;
        s.preview = None;
        s.loading = !self.demo;
        s.searched = self.demo;
        if self.demo {
            return Task::none();
        }
        let q = Query {
            name: s.name.trim().to_string(),
            artist: s.artist.trim().to_string(),
            ..Query::default()
        };
        let sources = Source::parse_list(&self.config.settings.lyrics.sources);
        let http = self.http.clone();
        Task::perform(
            async move { fetch::search_sources(&http, &q, &sources).await },
            move |(hits, silent)| {
                Message::Lyrics(if hits.is_empty() && !silent.is_empty() {
                    LyricsMsg::SearchFailed(token, silent)
                } else {
                    LyricsMsg::SearchResults(token, hits)
                })
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translation_key_lives_in_the_secret_store_not_in_config_toml() {
        let dir = std::env::temp_dir().join(format!("listen-translation-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ..crate::Args::default() });
        s.demo = false;
        s.ephemeral = false;
        s.paths = Some(listen_core::config::Paths {
            config_dir: dir.clone(),
            cache_dir: dir.join("cache"),
            data_dir: dir.join("data"),
        });
        s.secrets = Some(crate::secrets::Secrets::with_store(&dir, listen_core::config::SecretStore::File));
        // A config written by an older version holds the key.
        s.config.settings.lyrics.translation_api_provider = "Google Cloud".into();
        s.config.settings.lyrics.translation_api_key = "key-from-config".into();
        s.translation_key_boot();
        assert_eq!(s.translation_api_key(), "key-from-config", "existing users keep translating");
        assert!(s.config.settings.lyrics.translation_api_key.is_empty());
        let config = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(!config.contains("key-from-config"), "blanked in config.toml");
        let stored = std::fs::read_to_string(dir.join("credentials.toml")).unwrap();
        assert!(stored.contains("key-from-config"), "moved into the secret store");
        // The next start reads it from there; a new key typed in the settings replaces it there.
        s.lyrics_ui.translation_key.clear();
        s.translation_key_boot();
        assert_eq!(s.translation_api_key(), "key-from-config");
        s.set_translation_key("typed-key".into());
        assert!(s.translation_configured());
        assert!(std::fs::read_to_string(dir.join("credentials.toml")).unwrap().contains("typed-key"));
        assert!(s.config.settings.lyrics.translation_api_key.is_empty());
        s.set_translation_key(String::new());
        assert!(!s.translation_configured());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn source_toggle_and_order() {
        let mut s = LyricsSettings::default();
        assert_eq!(s.sources, ["NetEase", "lrclib.net"]);
        LyricsSetting::Source("Genius".into(), true).apply(&mut s);
        assert_eq!(s.sources, ["NetEase", "lrclib.net", "Genius"]);
        LyricsSetting::MoveSource("Genius".into(), -1).apply(&mut s);
        assert_eq!(s.sources, ["NetEase", "Genius", "lrclib.net"]);
        LyricsSetting::MoveSource("NetEase".into(), -1).apply(&mut s);
        assert_eq!(s.sources, ["NetEase", "Genius", "lrclib.net"]);
        LyricsSetting::MoveSource("lrclib.net".into(), 1).apply(&mut s);
        assert_eq!(s.sources, ["NetEase", "Genius", "lrclib.net"]);
        LyricsSetting::Source("NetEase".into(), false).apply(&mut s);
        assert_eq!(s.sources, ["Genius", "lrclib.net"]);
        LyricsSetting::Source("Nonsense".into(), true).apply(&mut s);
        assert_eq!(s.sources, ["Genius", "lrclib.net"]);
        // Turning an enabled one on again does not duplicate it.
        LyricsSetting::Source("Genius".into(), true).apply(&mut s);
        assert_eq!(s.sources, ["lrclib.net", "Genius"]);
    }

    #[test]
    fn display_settings_are_clamped() {
        let mut s = LyricsSettings::default();
        LyricsSetting::FontSize(200.0).apply(&mut s);
        LyricsSetting::Gap(-5.0).apply(&mut s);
        LyricsSetting::Opacity(0.456).apply(&mut s);
        LyricsSetting::Scale(0.1).apply(&mut s);
        LyricsSetting::FollowAlignment(99).apply(&mut s);
        LyricsSetting::LeadMs(99_999).apply(&mut s);
        assert_eq!((s.font_size, s.gap, s.opacity_non_active, s.scale_non_active), (72.0, 0.0, 0.46, 0.5));
        assert_eq!((s.follow_scroll_alignment, s.line_lead_time_ms), (50, 3000));
    }

    #[test]
    fn overrides_persist_per_song() {
        let dir = std::env::temp_dir().join(format!("listen-lyrics-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ui = LyricsUi::new(Some(&dir));
        let o = Override { source: "NetEase".into(), id: "7".into(), artist: "A".into(), name: "T".into() };
        ui.set_override("srv:1", Some(o.clone()));
        let again = LyricsUi::new(Some(&dir));
        assert_eq!(again.override_for("srv:1"), Some(&o));
        assert_eq!(again.override_for("srv:2"), None);
        assert_eq!(o.hit().map(|h| h.source), Some(Source::NetEase));
        let mut ui = again;
        ui.set_override("srv:1", None);
        assert_eq!(LyricsUi::new(Some(&dir)).override_for("srv:1"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exports_never_overwrite() {
        let dir = std::env::temp_dir().join(format!("listen-lyrics-export-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = write_export(&dir, "A - T.lrc", "one").unwrap();
        let b = write_export(&dir, "A - T.lrc", "two").unwrap();
        assert_eq!(a.file_name().unwrap(), "A - T.lrc");
        assert_eq!(b.file_name().unwrap(), "A - T (2).lrc");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "one");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offsets_default_to_the_setting() {
        let mut ui = LyricsUi::new(None);
        let mut s = LyricsSettings { delay_ms: 120, ..LyricsSettings::default() };
        ui.key = "a:1".into();
        assert_eq!(ui.offset_ms(&s), 120);
        ui.offsets.insert("a:1".into(), -50);
        assert_eq!(ui.offset_ms(&s), -50);
        ui.key = "a:2".into();
        assert_eq!(ui.offset_ms(&s), 120);
        s.delay_ms = 0;
        assert_eq!(ui.offset_ms(&s), 0);
    }

    use crate::app::test_server::{Server, connected, notices, run, song};
    use std::sync::atomic::Ordering;

    /// Song "1" plays, "2" is next.
    fn playing() -> (Listen, Arc<Server>) {
        let (mut s, server) = connected(&[]);
        s.queue.set(vec![song("1"), song("2")], 0);
        (s, server)
    }

    fn play(s: &mut Listen, row: usize) {
        s.queue.set(vec![song("1"), song("2")], row);
    }

    fn shown(s: &Listen) -> Option<&str> {
        s.lyrics.as_ref().map(|l| l.lines[0].text.as_str())
    }

    fn say(s: &mut Listen, msg: LyricsMsg) -> Task<Message> {
        s.update(Message::Lyrics(msg))
    }

    /// The search dialog of the playing song with a result picked, and its preview when `previewed`.
    fn picked(s: &mut Listen, previewed: bool) {
        let _ = say(s, LyricsMsg::SearchOpen);
        let hit = SearchHit {
            source: Source::NetEase,
            id: "42".into(),
            artist: "A".into(),
            name: "T".into(),
            synced: Some(true),
            score: 0.1,
        };
        let lyrics = fetch::lyrics_from_text("[00:01.00]picked", &hit);
        let token = |s: &Listen| s.lyrics_ui.search.as_ref().unwrap().token;
        let _ = say(s, LyricsMsg::SearchResults(token(s), vec![hit]));
        let _ = say(s, LyricsMsg::SearchPick(0));
        if previewed {
            let _ = say(s, LyricsMsg::Preview(token(s), Some(lyrics)));
        }
    }

    #[test]
    fn a_picked_result_belongs_to_the_song_the_search_was_opened_for() {
        for previewed in [true, false] {
            let (mut s, _) = playing();
            let lookup = s.load_lyrics();
            run(&mut s, lookup);
            picked(&mut s, previewed);
            play(&mut s, 1);
            let lookup = s.load_lyrics();
            run(&mut s, lookup);
            let lookup = say(&mut s, LyricsMsg::SearchApply);
            run(&mut s, lookup);
            assert!(s.lyrics_ui.override_for("nd:1").is_some(), "previewed: {previewed}");
            assert!(s.lyrics_ui.override_for("nd:2").is_none(), "previewed: {previewed}");
            assert_eq!(shown(&s), Some("words of 2"), "the playing song keeps its own");
            assert!(s.lyrics_ui.search.is_none() && s.overlay.modal.is_none());
        }
        // Still playing: it is shown at once.
        let (mut s, _) = playing();
        picked(&mut s, true);
        let _ = say(&mut s, LyricsMsg::SearchApply);
        assert_eq!(shown(&s), Some("picked"));
    }

    #[test]
    fn a_slow_lookup_does_not_replace_what_was_chosen_meanwhile() {
        let (mut s, _) = playing();
        let slow = s.load_lyrics();
        picked(&mut s, true);
        let _ = say(&mut s, LyricsMsg::SearchApply);
        assert!(!s.lyrics_loading);
        run(&mut s, slow);
        assert_eq!(shown(&s), Some("picked"));

        let (mut s, _) = playing();
        let slow = s.load_lyrics();
        s.queue.clear();
        let _ = s.load_lyrics();
        run(&mut s, slow);
        assert_eq!((shown(&s), s.lyrics_loading), (None, false), "nothing plays any more");
    }

    #[test]
    fn cleared_lyrics_stay_away_until_they_are_asked_for_again() {
        let dir = std::env::temp_dir().join(format!("listen-lyrics-cleared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (mut s, server) = playing();
        s.lyrics_ui = LyricsUi::new(Some(&dir));
        let first = s.load_lyrics();
        run(&mut s, first);
        assert_eq!(shown(&s), Some("words of 1"));
        let again = say(&mut s, LyricsMsg::Refresh);
        let cleared = say(&mut s, LyricsMsg::Clear);
        assert_eq!((shown(&s), s.lyrics_loading), (None, false));
        run(&mut s, Task::batch([again, cleared]));
        assert_eq!(shown(&s), None, "the answer to the lookup before it does not bring them back");

        // The next start.
        let (mut s, server_2) = playing();
        s.lyrics_ui = LyricsUi::new(Some(&dir));
        let lookup = s.load_lyrics();
        run(&mut s, lookup);
        assert_eq!((shown(&s), s.lyrics_loading), (None, false));
        assert_eq!(server_2.lyrics_asked.load(Ordering::SeqCst), 0);
        play(&mut s, 1);
        let other = s.load_lyrics();
        run(&mut s, other);
        assert_eq!(shown(&s), Some("words of 2"));
        play(&mut s, 0);
        let _ = s.load_lyrics();
        let refresh = say(&mut s, LyricsMsg::Refresh);
        run(&mut s, refresh);
        assert_eq!(shown(&s), Some("words of 1"));
        assert_eq!(server.lyrics_asked.load(Ordering::SeqCst), 2);

        let (mut s, _) = playing();
        s.lyrics_ui = LyricsUi::new(Some(&dir));
        let lookup = s.load_lyrics();
        run(&mut s, lookup);
        assert_eq!(shown(&s), Some("words of 1"), "after a refresh and a restart");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_translation_for_other_lyrics_is_dropped() {
        type Change = fn(&mut Listen);
        let changes: [(&str, Change); 5] = [
            ("another result", |s| {
                picked(s, true);
                let _ = say(s, LyricsMsg::SearchApply);
            }),
            ("CLEAR", |s| drop(say(s, LyricsMsg::Clear))),
            ("REFRESH", |s| {
                let lookup = say(s, LyricsMsg::Refresh);
                run(s, lookup);
            }),
            ("the next song", |s| {
                play(s, 1);
                let lookup = s.load_lyrics();
                run(s, lookup);
            }),
            ("an empty queue", |s| {
                s.queue.clear();
                let _ = s.load_lyrics();
            }),
        ];
        for (name, change) in changes {
            let (mut s, _) = playing();
            s.paths = None; // nothing is kept on disk
            s.dj.key = Some("k".into());
            s.config.settings.lyrics.translation_api_provider = listen_lyrics::gemini::PROVIDER.into();
            let lookup = s.load_lyrics();
            run(&mut s, lookup);
            let _ = s.translate_lyrics(); // asked for once, not for all that follow
            let _ = s.load_glosses();
            assert!(s.lyrics_ui.translating && s.lyrics_ui.glossing);
            let asked = s.lyrics_ui.rev;
            change(&mut s);
            (s.lyrics_ui.translating, s.lyrics_ui.glossing) = (true, true); // of the new ones
            s.lyrics_ui.words_mode = true;
            let old = || vec![Some("old".to_string())];
            for answer in [
                LyricsMsg::GeminiTranslated(asked, "de".into(), Ok(old())),
                LyricsMsg::GeminiTranslated(asked, "de".into(), Err("quota".into())),
                LyricsMsg::Translated(asked, Some(old())),
                LyricsMsg::Translated(asked, None),
                LyricsMsg::Glossed(asked, "en".into(), Ok(Default::default())),
                LyricsMsg::Glossed(asked, "en".into(), Err("quota".into())),
            ] {
                let _ = say(&mut s, answer);
            }
            let lines = s.shown_lines();
            assert!(s.lyrics_ui.translated.is_empty(), "{name}");
            assert_eq!(s.ai_cache().translation("de", &lines), None, "{name}");
            assert!(notices(&s).iter().all(|n| !n.contains("not")), "{name}: {:?}", notices(&s));
            assert!(s.lyrics_ui.translating && s.lyrics_ui.glossing, "{name}: the new requests go on");
            assert!(s.lyrics_ui.words_mode, "{name}");
        }
    }

    #[test]
    fn picked_lyrics_are_translated_like_the_ones_found_by_themselves() {
        let (mut s, _) = playing();
        s.paths = None; // nothing is kept on disk
        s.dj.key = Some("k".into());
        s.config.settings.lyrics.translation_api_provider = listen_lyrics::gemini::PROVIDER.into();
        s.config.settings.lyrics.enable_auto_translation = true;
        s.lyrics_ui.words_mode = true;
        picked(&mut s, true);
        s.lyrics_ui.search.as_mut().unwrap().preview = Some(listen_lyrics::parse_lrc("[00:01.00]사랑"));
        let _ = say(&mut s, LyricsMsg::SearchApply);
        assert!(s.lyrics_ui.translating && s.lyrics_ui.glossing, "a search result");
    }

    #[test]
    fn switching_versions_asks_for_no_translation() {
        // Counts what would go out, and refuses it.
        let counter = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = reqwest::Proxy::all(format!("http://{}", counter.local_addr().unwrap())).unwrap();
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        std::thread::spawn(move || {
            for request in counter.incoming() {
                count.fetch_add(1, Ordering::SeqCst);
                drop(request);
            }
        });
        let (mut s, _) = playing();
        let client = reqwest::Client::builder().user_agent(listen_core::USER_AGENT);
        s.http = client.redirect(listen_source::redirect_policy()).proxy(proxy).build().unwrap();
        s.paths = None; // nothing is kept on disk
        s.dj.key = Some("k".into());
        s.config.settings.lyrics.translation_api_provider = listen_lyrics::gemini::PROVIDER.into();
        s.config.settings.lyrics.enable_auto_translation = true;
        let lookup = s.load_lyrics();
        s.lyrics_ui.words_mode = true;
        // Only the first version's translation and word meanings are stored.
        let lang = s.config.settings.lyrics.translation_target_language.clone();
        let (first, one) = (["하나".to_string()], vec![Some("one".to_string())]);
        let gloss = listen_lyrics::gemini::Gloss::default();
        let words = std::collections::BTreeMap::from([(first[0].clone(), gloss)]);
        s.ai_cache().put_translation(&lang, &first, one.clone());
        s.ai_cache().put_glosses(Listen::gloss_language().0, &first, words.clone());
        drop(lookup);
        let found = ["[00:01.00]하나", "[00:01.00]둘"].map(listen_lyrics::parse_lrc).to_vec();
        let lookup = s.lyrics_ui.lookup;
        let act = |s: &mut Listen, msg: LyricsMsg| {
            let task = say(s, msg);
            run(s, task);
            asked.swap(0, Ordering::SeqCst)
        };
        assert_eq!(act(&mut s, LyricsMsg::Loaded(lookup, found)), 0);
        for _ in 0..2 {
            assert_eq!((&s.lyrics_ui.translated, &s.lyrics_ui.glosses), (&one, &words));
            assert!(s.lyrics_ui.translation_on(s.lyrics.as_ref()));
            assert_eq!(act(&mut s, LyricsMsg::Version(1)), 0);
            assert!(s.lyrics_ui.translated.is_empty() && s.lyrics_ui.glosses.is_empty());
            assert!(!s.lyrics_ui.translating && !s.lyrics_ui.glossing);
            assert!(!s.lyrics_ui.translation_on(s.lyrics.as_ref()), "the button is not lit");
            assert_eq!(act(&mut s, LyricsMsg::Version(0)), 0);
        }
        // The button asks for the version on screen.
        assert_eq!(act(&mut s, LyricsMsg::Version(1)), 0);
        assert_eq!(act(&mut s, LyricsMsg::Translation), 1);
        // So does a pick in the search.
        s.lyrics_ui.words_mode = false;
        picked(&mut s, true);
        s.lyrics_ui.search.as_mut().unwrap().preview = Some(listen_lyrics::parse_lrc("[00:01.00]셋"));
        assert_eq!(act(&mut s, LyricsMsg::SearchApply), 1);
    }

    #[test]
    fn the_same_id_on_another_server_is_another_song() {
        let (mut s, _) = playing();
        let lookup = s.load_lyrics();
        run(&mut s, lookup);
        assert_eq!(shown(&s), Some("words of 1"));
        s.queue.set(vec![Song { server_id: ServerId("other".into()), ..song("1") }], 0);
        let lookup = s.load_lyrics();
        run(&mut s, lookup);
        assert_eq!(shown(&s), None);
    }

    #[test]
    fn exporting_the_shown_lyrics_does_not_bring_an_old_search_back() {
        let (mut s, _) = playing();
        let lookup = s.load_lyrics();
        run(&mut s, lookup);
        picked(&mut s, true);
        // Escape.
        s.close_modal();
        let _ = say(&mut s, LyricsMsg::ExportOpen);
        s.demo = true; // saves into the temporary folder
        let _ = say(&mut s, LyricsMsg::ExportSave);
        assert!(s.overlay.modal.is_none(), "{:?}", s.overlay.modal);
        s.demo = false;
        // The export of a search result does go back to the search.
        picked(&mut s, true);
        let _ = say(&mut s, LyricsMsg::SearchExport);
        s.demo = true;
        let _ = say(&mut s, LyricsMsg::ExportSave);
        assert!(matches!(s.overlay.modal, Some(overlay::Modal::Custom(SEARCH_MODAL))));
        // The saved files are named in the notices.
        let saved = notices(&s);
        let saved: Vec<&str> = saved.iter().filter_map(|n| n.strip_prefix("Saved ")).collect();
        assert_eq!(saved.len(), 2);
        saved.iter().for_each(|file| std::fs::remove_file(file).unwrap());
    }
}
