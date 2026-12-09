//! Playback: replay gain, stream quality, equaliser, audio filters.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplayGain {
    No,
    Track,
    Album,
}

impl std::fmt::Display for ReplayGain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ReplayGain::No => "Off",
            ReplayGain::Track => "Track",
            ReplayGain::Album => "Album",
        })
    }
}

/// "Volume levelling" setting: the loudness every song is brought to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Levelling {
    Off,
    /// −19 LUFS.
    Quiet,
    /// −14 LUFS (streaming convention).
    #[default]
    Normal,
    /// −11 LUFS.
    Loud,
}

impl Levelling {
    pub const ALL: [Levelling; 4] = [Levelling::Off, Levelling::Quiet, Levelling::Normal, Levelling::Loud];

    /// Target integrated loudness; `None` = levelling off.
    pub fn target_lufs(self) -> Option<f32> {
        match self {
            Levelling::Off => None,
            Levelling::Quiet => Some(-19.0),
            Levelling::Normal => Some(-14.0),
            Levelling::Loud => Some(-11.0),
        }
    }

    pub fn to_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Self {
        Self::ALL.get(usize::from(v)).copied().unwrap_or_default()
    }
}

impl std::fmt::Display for Levelling {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Levelling::Off => "Off",
            Levelling::Quiet => "Quiet",
            Levelling::Normal => "Normal",
            Levelling::Loud => "Loud",
        })
    }
}

/// How much quality to stream (lower saves bandwidth). Local files, the analysis
/// copy used for DJ mixing and playback while DJ transitions are on always stay original.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamQuality {
    /// The file as stored, i.e. the best audio.
    #[default]
    Original,
    /// Up to 320 kbit/s.
    High,
    /// Up to 192 kbit/s.
    Normal,
    /// Up to 96 kbit/s.
    Low,
}

impl StreamQuality {
    pub const ALL: [StreamQuality; 4] =
        [StreamQuality::Original, StreamQuality::High, StreamQuality::Normal, StreamQuality::Low];

    /// Bit-rate cap in kbit/s; `None` = no cap.
    pub fn max_kbps(self) -> Option<u32> {
        match self {
            StreamQuality::Original => None,
            StreamQuality::High => Some(320),
            StreamQuality::Normal => Some(192),
            StreamQuality::Low => Some(96),
        }
    }

    pub fn to_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(v: u8) -> Self {
        Self::ALL.get(usize::from(v)).copied().unwrap_or_default()
    }
}

impl std::fmt::Display for StreamQuality {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StreamQuality::Original => "Original (best)",
            StreamQuality::High => "High (320 kbit/s)",
            StreamQuality::Normal => "Normal (192 kbit/s)",
            StreamQuality::Low => "Low (96 kbit/s)",
        })
    }
}

/// Where the sound comes from (Feishin's "Audio player"): local mpv, or the server's jukebox
/// (Subsonic `jukeboxControl`, offered only when the server answers it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioPlayer {
    #[default]
    Mpv,
    Jukebox,
}

impl AudioPlayer {
    pub const ALL: [AudioPlayer; 2] = [AudioPlayer::Mpv, AudioPlayer::Jukebox];
}

impl std::fmt::Display for AudioPlayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AudioPlayer::Mpv => "mpv (this computer)",
            AudioPlayer::Jukebox => "Jukebox (the server plays)",
        })
    }
}

/// A remembered Bluetooth heart-rate sensor: the platform's device id and the name it advertises.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartRateSensor {
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqBand {
    pub freq: f32,
    pub gain: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Playback {
    /// mpv `gapless-audio`: `weak`, `yes` or `no`.
    pub gapless: String,
    /// No longer used: mpv has no crossfade (songs fade with `track_fade_secs`, DJ transitions mix); kept
    /// so existing configs round-trip.
    pub crossfade_secs: f32,
    /// Songs fade in at their start and out at their end over this many
    /// seconds (0 = off). The AI DJ turns the music down/up at this speed too.
    pub track_fade_secs: f32,
    pub replay_gain: ReplayGain,
    pub replay_gain_preamp_db: f32,
    /// `true` = lower the gain so the peak never exceeds full scale. Config key `replay_gain_clip`
    /// (Feishin's name); `listen_player::AudioSettings::properties` sends it to mpv inverted.
    #[serde(rename = "replay_gain_clip")]
    pub replay_gain_prevent_clipping: bool,
    pub audio_device: String,
    pub mpv_extra_args: Vec<String>,
    pub fade_on_pause: bool,
    pub equalizer_enabled: bool,
    pub equalizer_preamp: f32,
    pub equalizer: Vec<EqBand>,
    /// Name of the last applied equalizer preset (shown in the preset picker).
    pub equalizer_preset: String,
    /// Equalizer presets the user saved.
    pub custom_eq_presets: BTreeMap<String, Vec<EqBand>>,
    pub compressor: Compressor,
    pub compressor_preset: String,
    pub custom_compressor_presets: BTreeMap<String, CompressorPreset>,
    pub stream_quality: StreamQuality,
    /// Explicit transcoding (format, bit rate, sample rate); overrides `stream_quality`.
    pub transcode: Transcode,
    /// Path of the mpv binary; empty = `mpv` from the PATH. Needs a restart (or a reload).
    pub mpv_path: String,
    /// Keep the pitch while the speed changes (mpv `audio-pitch-correction`).
    pub preserve_pitch: bool,
    /// Pitch steps of 10 cents besides the semitone buttons (when the pitch is not preserved).
    pub microtonal_pitch: bool,
    /// mpv `replaygain-fallback`: gain in dB for songs without ReplayGain tags.
    pub replay_gain_fallback_db: f32,
    /// "Volume levelling": every song is brought to one loudness (analysis store, YouTube's
    /// loudness, ReplayGain tags), with a limiter at the end of the chain. On replaces mpv's
    /// ReplayGain.
    pub levelling: Levelling,
    /// "Headphone correction": the AutoEq profile bound to the output that plays now is applied
    /// (before the equalizer).
    pub headphone_eq: bool,
    /// Headphone correction per output device, keyed by [`crate::peq::device_key`].
    pub headphone_profiles: BTreeMap<String, crate::peq::Profile>,
    /// mpv `audio-exclusive`.
    pub audio_exclusive: bool,
    /// mpv `audio-samplerate`; below 8000 = the device's default.
    pub sample_rate_hz: u32,
    /// mpv `audio-format` (`s16`, `s32`, `float`, ...); empty = automatic.
    pub audio_format: String,
    /// Audio player choice; the jukebox needs a server that supports it.
    pub audio_player: AudioPlayer,
    /// Look for DLNA / UPnP media renderers on the network and offer the cast button.
    pub dlna_enabled: bool,
    /// Play a YouTube Music song from the user's own server when it has the same song.
    pub prefer_own_servers: bool,
    /// Heart-rate tempo: the Bluetooth heart-rate sensor last connected (tried first next time).
    pub heart_rate_sensor: Option<HeartRateSensor>,
    pub scrobble: bool,
    pub scrobble_at_percent: u8,
    pub scrobble_at_secs: u32,
    pub volume: u8,
    /// Album Play: every song a picker chooses (Auto-DJ, AI DJ, radio, a list started with Play) queues
    /// its whole album, track 1 to the last (`listen_core::album_play`). Next to any play mode.
    pub album_play: bool,
    /// Album Play leaves out singles and EPs (at most `album_play::SINGLE_MAX_TRACKS` tracks).
    pub skip_singles: bool,
}

impl Default for Playback {
    fn default() -> Self {
        Self {
            gapless: "weak".into(),
            crossfade_secs: 0.0,
            track_fade_secs: 1.5,
            replay_gain: ReplayGain::No,
            replay_gain_preamp_db: 0.0,
            replay_gain_prevent_clipping: true,
            audio_device: "auto".into(),
            mpv_extra_args: vec![],
            fade_on_pause: true,
            equalizer_enabled: false,
            equalizer_preamp: 0.0,
            equalizer: EQ_FREQS.iter().map(|&freq| EqBand { freq, gain: 0.0 }).collect(),
            equalizer_preset: String::new(),
            custom_eq_presets: BTreeMap::new(),
            compressor: Compressor::default(),
            compressor_preset: String::new(),
            custom_compressor_presets: BTreeMap::new(),
            stream_quality: StreamQuality::Original,
            transcode: Transcode::default(),
            mpv_path: String::new(),
            preserve_pitch: true,
            microtonal_pitch: false,
            replay_gain_fallback_db: 0.0,
            levelling: Levelling::Normal,
            headphone_eq: true,
            headphone_profiles: BTreeMap::new(),
            audio_exclusive: false,
            sample_rate_hz: 0,
            audio_format: String::new(),
            audio_player: AudioPlayer::Mpv,
            dlna_enabled: true,
            prefer_own_servers: true,
            heart_rate_sensor: None,
            scrobble: true,
            scrobble_at_percent: 75,
            scrobble_at_secs: 240,
            volume: 70,
            album_play: false,
            skip_singles: false,
        }
    }
}

/// mpv `af` value for the user's filter chain, as Feishin builds it (`mpv-audio-filters.ts`): the
/// equalizer (a preamp `volume` filter plus one `equalizer` per non-zero band, gains clamped to ±12 dB),
/// then the compressor ([`Compressor::filter`]). Empty = pass-through.
pub fn mpv_audio_filters(p: &Playback) -> String {
    let mut parts = Vec::new();
    if p.equalizer_enabled {
        eq_filters(p, &mut parts);
    }
    if p.compressor.enabled {
        parts.push(p.compressor.filter());
    }
    parts.join(",")
}

/// `af` label of the levelling stage (gain + limiter, last in the chain).
pub const LEVELLING_LABEL: &str = "lvl";
/// Inner name of the levelling `alimiter` (its `level_in` takes the song's gain live).
pub const LEVELLING_TARGET: &str = "alimiter@lv";
/// Limiter ceiling: −2.5 dBFS sample peak. Inter-sample peaks after heavy limiting (Loud) overshoot
/// by up to ~1.4 dB; this keeps the true peak ≤ −1 dBTP (measured on 28 store songs).
pub const LEVELLING_LIMIT: f32 = 0.75;

/// The levelling stage: an `alimiter` whose input level is the song's gain `level_in`
/// (linear; changed live with `af-command lvl level_in <factor> alimiter@lv`), auto-level off,
/// delay compensated so both DJ decks keep their timing.
pub fn levelling_filter(level_in: f32) -> String {
    let level_in = if level_in.is_finite() { level_in.clamp(0.015_625, 64.0) } else { 1.0 };
    format!(
        "@{LEVELLING_LABEL}:lavfi=[{LEVELLING_TARGET}=level_in={level_in:.6}:limit={LEVELLING_LIMIT}:attack=5:release=50:level=0:latency=1]"
    )
}

/// `chain` with the levelling stage (at gain `level_in`) appended when levelling is on.
pub fn with_levelling(p: &Playback, chain: String, level_in: f32) -> String {
    match p.levelling {
        Levelling::Off => chain,
        _ if chain.is_empty() => levelling_filter(level_in),
        _ => format!("{chain},{}", levelling_filter(level_in)),
    }
}

fn eq_filters(p: &Playback, parts: &mut Vec<String>) {
    // Feishin's per-band widths (in octaves).
    let width = |f: f32| match f {
        f if (f - 31.5).abs() < 0.1 => 1.9,
        f if (f - 63.0).abs() < 0.1 => 1.3,
        f if (f - 6300.0).abs() < 1.0 || (f - 10000.0).abs() < 1.0 => 1.2,
        f if (f - 16000.0).abs() < 1.0 => 1.5,
        _ => 1.0,
    };
    let preamp = p.equalizer_preamp.clamp(-12.0, 12.0);
    if preamp != 0.0 {
        parts.push(format!("volume={preamp}dB"));
    }
    for band in &p.equalizer {
        let gain = band.gain.clamp(-12.0, 12.0);
        if gain != 0.0 {
            parts.push(format!(
                "lavfi=[equalizer=f={}:width_type=o:w={}:g={gain}]",
                band.freq,
                width(band.freq)
            ));
        }
    }
}

/// Centre frequencies of the equalizer bands (Feishin's twelve).
pub const EQ_FREQS: [f32; 12] =
    [31.5, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 3000.0, 4000.0, 6300.0, 10000.0, 16000.0];

/// Built-in equalizer presets (Feishin's `eq-settings.tsx`): one gain per band.
pub const EQ_PRESETS: [(&str, [f32; 12]); 15] = [
    ("Acoustic", [2.0, 2.0, 3.0, 2.0, 1.0, 0.0, 1.0, 2.0, 2.0, 2.0, 2.0, 1.0]),
    ("Bass Boost", [6.0, 5.0, 4.0, 2.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ("Bass Cut", [-6.0, -5.0, -4.0, -2.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ("Classical", [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0, -1.0, 0.0, 0.0, 0.0, -3.0]),
    ("Electronic", [4.0, 3.0, 1.0, 0.0, -1.0, 0.0, 1.0, 0.0, 0.0, 2.0, 3.0, 4.0]),
    ("Flat", [0.0; 12]),
    ("Hip-Hop", [5.0, 4.0, 2.0, 1.0, 0.0, -1.0, 0.0, 1.0, 0.0, 1.0, 2.0, 3.0]),
    ("Jazz", [2.0, 1.0, 0.0, 1.0, 2.0, 2.0, 1.0, 0.0, 0.0, 1.0, 2.0, 2.0]),
    ("Loudness", [5.0, 3.0, 1.0, 0.0, -1.0, -2.0, -2.0, -1.0, 0.0, 1.0, 3.0, 6.0]),
    ("Pop", [-1.0, 0.0, 2.0, 3.0, 3.0, 2.0, 0.0, -1.0, -1.0, 0.0, 0.0, 0.0]),
    ("Rock", [3.0, 2.0, 1.0, 0.0, -1.0, 0.0, 1.0, 2.0, 2.0, 2.0, 3.0, 3.0]),
    ("Treble Boost", [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0]),
    ("Treble Cut", [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0, -2.0, -3.0, -4.0, -5.0, -6.0]),
    ("V-Shape", [5.0, 3.0, 1.0, 0.0, -1.0, -2.0, -2.0, -1.0, 0.0, 1.0, 3.0, 5.0]),
    ("Vocal Boost", [-1.0, 0.0, 1.0, 2.0, 3.0, 4.0, 4.0, 3.0, 2.0, 1.0, 0.0, -1.0]),
];

/// The gain of the preset band nearest (in octaves) to `freq`.
fn nearest_gain(preset: &[EqBand], freq: f32) -> f32 {
    preset
        .iter()
        .min_by(|a, b| {
            let d = |x: &EqBand| (x.freq.max(1.0).ln() - freq.max(1.0).ln()).abs();
            d(a).total_cmp(&d(b))
        })
        .map_or(0.0, |b| b.gain)
}

impl Playback {
    /// Brings a stored band list to [`EQ_FREQS`]: an older version saved ten bands (with 8 kHz, without
    /// 3 k, 6.3 k and 10 k), and the page offers exactly the stored ones. Each new band takes the gain of
    /// the nearest stored one, so the sound stays the same.
    pub fn normalize_equalizer(&mut self) {
        if self.equalizer.len() == EQ_FREQS.len()
            && self.equalizer.iter().zip(EQ_FREQS).all(|(b, f)| (b.freq - f).abs() < 0.01)
        {
            return;
        }
        let old = std::mem::take(&mut self.equalizer);
        self.equalizer = EQ_FREQS
            .iter()
            .map(|&freq| EqBand { freq, gain: if old.is_empty() { 0.0 } else { nearest_gain(&old, freq) } })
            .collect();
    }

    /// Sets the band gains from `preset` and the preamp to 0, as Feishin does.
    /// The bands keep their frequencies: a config from before the twelve-band
    /// layout (ten bands) takes the gain of the nearest preset band.
    pub fn apply_eq_preset(&mut self, name: &str, preset: &[EqBand]) {
        for band in &mut self.equalizer {
            band.gain = nearest_gain(preset, band.freq);
        }
        self.equalizer_preamp = 0.0;
        self.equalizer_preset = name.to_string();
    }

    /// A built-in or saved preset (saved ones first).
    pub fn eq_preset(&self, name: &str) -> Option<Vec<EqBand>> {
        self.custom_eq_presets.get(name).cloned().or_else(|| {
            EQ_PRESETS.iter().find(|(n, _)| *n == name).map(|(_, gains)| {
                EQ_FREQS.iter().zip(gains).map(|(&freq, &gain)| EqBand { freq, gain }).collect()
            })
        })
    }

    /// Saves the current band gains under `name`.
    pub fn save_eq_preset(&mut self, name: &str) {
        self.custom_eq_presets.insert(name.to_string(), self.equalizer.clone());
        self.equalizer_preset = name.to_string();
    }

    /// All bands and the preamp back to 0.
    pub fn reset_eq(&mut self) {
        self.apply_eq_preset("", &[]);
    }

    /// A built-in or saved compressor preset (saved ones first).
    pub fn compressor_preset(&self, name: &str) -> Option<CompressorPreset> {
        self.custom_compressor_presets
            .get(name)
            .copied()
            .or_else(|| COMPRESSOR_PRESETS.iter().find(|(n, _)| *n == name).map(|(_, p)| *p))
    }
}

/// The part of a compressor setting a preset holds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CompressorPreset {
    /// dB, -60..=0.
    pub threshold: f32,
    /// n:1, 1..=20.
    pub ratio: f32,
    /// ms.
    pub attack: f32,
    /// ms.
    pub release: f32,
    /// dB, 0..=30.
    pub makeup: f32,
    /// dB soft-knee width, 1..=8 (ffmpeg `acompressor`'s range; [`Compressor::filter`] clamps to it).
    pub knee: f32,
}

impl Default for CompressorPreset {
    fn default() -> Self {
        COMPRESSOR_PRESETS[1].1
    }
}

const fn cp(
    threshold: f32,
    ratio: f32,
    attack: f32,
    release: f32,
    makeup: f32,
    knee: f32,
) -> CompressorPreset {
    CompressorPreset { threshold, ratio, attack, release, makeup, knee }
}

/// Built-in compressor presets (Feishin's `eq-settings.tsx`).
pub const COMPRESSOR_PRESETS: [(&str, CompressorPreset); 8] = [
    ("Broadcast", cp(-20.0, 5.0, 15.0, 200.0, 6.0, 3.0)),
    ("Default", cp(-24.0, 4.0, 20.0, 250.0, 6.0, 2.83)),
    ("Gentle", cp(-15.0, 1.5, 50.0, 500.0, 2.0, 6.0)),
    ("Heavy", cp(-30.0, 8.0, 10.0, 150.0, 8.0, 2.0)),
    ("Light", cp(-18.0, 2.0, 30.0, 400.0, 3.0, 4.0)),
    ("Limiter", cp(-3.0, 20.0, 1.0, 100.0, 0.0, 1.0)),
    ("Loud Master", cp(-28.0, 6.0, 5.0, 100.0, 10.0, 2.0)),
    ("Moderate", cp(-24.0, 4.0, 20.0, 300.0, 5.0, 3.0)),
];

/// ffmpeg `acompressor` through mpv's `lavfi` filter.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Compressor {
    pub enabled: bool,
    pub params: CompressorPreset,
}

impl Compressor {
    /// The `af` entry, as Feishin builds it: threshold and makeup are linear
    /// amplitudes in `acompressor`, so the dB values are converted.
    pub fn filter(&self) -> String {
        let c = &self.params;
        let threshold = 10f32.powf(c.threshold.clamp(-60.0, 0.0) / 20.0);
        let makeup = 10f32.powf(c.makeup.clamp(0.0, 30.0) / 20.0);
        format!(
            "lavfi=[acompressor=threshold={threshold:.6}:ratio={}:attack={}:release={}:makeup={makeup:.6}:knee={}]",
            c.ratio.clamp(1.0, 20.0),
            c.attack.clamp(0.01, 2000.0),
            c.release.clamp(0.01, 9000.0),
            c.knee.clamp(1.0, 8.0),
        )
    }
}

/// Explicit transcoding (Feishin's "Transcode" settings).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Transcode {
    pub enabled: bool,
    /// `mp3`, `opus`, `flac`, ...; empty = the server's choice (Subsonic) or MP3 (Jellyfin).
    pub format: String,
    /// Maximum bit rate in kbit/s; 0 = the server picks.
    pub bitrate: u32,
    /// Maximum sample rate in Hz (Jellyfin); 0 = no cap.
    pub max_sample_rate: u32,
}

impl Transcode {
    /// Same as `enabled`: transcoding is switched on. An empty format and bit rate still count, since
    /// they mean the server's own choice (Subsonic) or MP3 (Jellyfin), and that replaces `stream_quality`.
    pub fn active(&self) -> bool {
        self.enabled
    }

    /// Format in lower case, if set.
    pub fn format(&self) -> Option<String> {
        let f = self.format.trim().to_lowercase();
        (!f.is_empty()).then_some(f)
    }
}

/// Parses mpv's extra parameters: one per line; blank lines are dropped and a
/// missing `--` is added (`gapless-audio=weak` -> `--gapless-audio=weak`).
pub fn parse_mpv_extra_args(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| if l.starts_with('-') { l.to_string() } else { format!("--{l}") })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levelling_is_on_by_default_and_ends_the_chain() {
        let mut p = Playback::default();
        assert_eq!(p.levelling, Levelling::Normal);
        let lim = levelling_filter(1.0);
        assert!(lim.starts_with("@lvl:lavfi=[alimiter@lv=level_in=1.000000:limit=0.75:"), "{lim}");
        assert!(lim.contains(":level=0:latency=1]"), "auto-level off, delay compensated: {lim}");
        assert!(levelling_filter(0.5).contains("level_in=0.500000:"));
        assert!(levelling_filter(f32::NAN).contains("level_in=1.000000:"));
        assert!(levelling_filter(1000.0).contains("level_in=64.000000:"), "ffmpeg's range");
        assert_eq!(with_levelling(&p, String::new(), 1.0), lim);
        assert_eq!(with_levelling(&p, "volume=2dB".into(), 1.0), format!("volume=2dB,{lim}"));
        p.levelling = Levelling::Off;
        assert_eq!(with_levelling(&p, "volume=2dB".into(), 1.0), "volume=2dB", "off: chain as before");
        // Old settings files (no field) get the default; the value round-trips.
        let old: Playback = serde_json::from_str("{\"volume\": 50}").unwrap();
        assert_eq!(old.levelling, Levelling::Normal);
        let quiet: Playback = serde_json::from_str("{\"levelling\": \"quiet\"}").unwrap();
        assert_eq!(quiet.levelling.target_lufs(), Some(-19.0));
    }

    #[test]
    fn compressor_follows_feishin_in_linear_amplitudes() {
        let mut p = Playback::default();
        assert_eq!(mpv_audio_filters(&p), "", "off by default");
        p.compressor.enabled = true;
        // Defaults: -24 dB threshold, +6 dB makeup.
        assert_eq!(
            mpv_audio_filters(&p),
            "lavfi=[acompressor=threshold=0.063096:ratio=4:attack=20:release=250:makeup=1.995262:knee=2.83]"
        );
    }

    #[test]
    fn equalizer_comes_before_the_compressor() {
        let mut p = Playback { equalizer_enabled: true, ..Default::default() };
        p.equalizer[0].gain = 2.0;
        p.compressor.enabled = true;
        let af = mpv_audio_filters(&p);
        assert!(af.starts_with("lavfi=[equalizer=f=31.5"), "{af}");
        assert!(af.contains(",lavfi=[acompressor="), "{af}");
        // The DJ decks keep the user's chain in front of the mix filters.
        let deck = deck_audio_filters(&p);
        assert!(
            deck.starts_with(&af) && deck.contains(",@mix:") && deck.ends_with("@ts:rubberband=engine=finer")
        );
    }

    #[test]
    fn compressor_presets_fit_the_filter_clamps() {
        for (name, c) in COMPRESSOR_PRESETS {
            assert!((-60.0..=0.0).contains(&c.threshold), "{name} threshold");
            assert!((1.0..=20.0).contains(&c.ratio), "{name} ratio");
            assert!((0.0..=30.0).contains(&c.makeup), "{name} makeup");
            assert!((1.0..=8.0).contains(&c.knee), "{name} knee");
        }
    }

    #[test]
    fn compressor_values_are_clamped_to_what_ffmpeg_accepts() {
        let mut p = Playback::default();
        p.compressor.enabled = true;
        p.compressor.params = CompressorPreset {
            threshold: -90.0,
            ratio: 99.0,
            attack: 0.0,
            release: 99999.0,
            makeup: 99.0,
            knee: 10.0,
        };
        let af = mpv_audio_filters(&p);
        assert!(af.contains("ratio=20:attack=0.01:release=9000:") && af.contains("knee=8]"), "{af}");
    }

    #[test]
    fn an_old_ten_band_equalizer_becomes_twelve_bands() {
        let old = [31.5, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];
        let mut p = Playback {
            equalizer: old
                .iter()
                .map(|&freq| EqBand { freq, gain: if freq == 4000.0 { 3.0 } else { 0.0 } })
                .collect(),
            ..Default::default()
        };
        p.normalize_equalizer();
        assert_eq!(p.equalizer.len(), 12);
        assert_eq!(p.equalizer.iter().map(|b| b.freq).collect::<Vec<_>>(), EQ_FREQS.to_vec());
        let at = |f: f32| p.equalizer.iter().find(|b| b.freq == f).unwrap().gain;
        assert_eq!(at(4000.0), 3.0);
        assert_eq!(at(31.5), 0.0);
        // Already current: untouched.
        let before = p.equalizer.clone();
        p.normalize_equalizer();
        assert_eq!(p.equalizer, before);
    }

    #[test]
    fn eq_presets_have_one_gain_per_band() {
        assert_eq!(EQ_FREQS.len(), 12);
        assert_eq!(Playback::default().equalizer.len(), 12);
        let mut p = Playback { equalizer_preamp: 3.0, ..Default::default() };
        let preset = p.eq_preset("Bass Boost").unwrap();
        p.apply_eq_preset("Bass Boost", &preset);
        assert_eq!(p.equalizer[0].gain, 6.0);
        assert_eq!(p.equalizer[11].gain, 0.0);
        assert_eq!(p.equalizer_preamp, 0.0, "a preset resets the preamp, as in Feishin");
        p.reset_eq();
        assert!(p.equalizer.iter().all(|b| b.gain == 0.0) && p.equalizer_preset.is_empty());
    }

    #[test]
    fn custom_presets_are_saved_and_found_before_built_in_ones() {
        let mut p = Playback::default();
        p.equalizer[2].gain = 4.0;
        p.save_eq_preset("Mine");
        assert_eq!(p.eq_preset("Mine").unwrap()[2].gain, 4.0);
        p.save_eq_preset("Flat");
        assert_eq!(p.eq_preset("Flat").unwrap()[2].gain, 4.0, "a saved preset shadows the built-in one");
        assert_eq!(p.compressor_preset("Limiter").unwrap().ratio, 20.0);
        assert!(p.compressor_preset("nope").is_none());
    }

    #[test]
    fn presets_fit_the_old_ten_band_layout_by_frequency() {
        let old = [31.5, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];
        let mut p = Playback {
            equalizer: old.iter().map(|&freq| EqBand { freq, gain: 9.0 }).collect(),
            ..Default::default()
        };
        let bass = p.eq_preset("Bass Boost").unwrap();
        p.apply_eq_preset("Bass Boost", &bass);
        assert_eq!(p.equalizer.len(), 10, "the layout is kept");
        assert_eq!(p.equalizer[0].gain, 6.0);
        assert_eq!(p.equalizer[5].gain, 0.0);
        // 8 kHz sits between 6.3 k and 10 k (both 0 here).
        assert_eq!(p.equalizer[8].gain, 0.0);
        // A saved preset of the same layout comes back unchanged.
        p.equalizer[2].gain = 3.5;
        p.save_eq_preset("Mine");
        p.reset_eq();
        let mine = p.eq_preset("Mine").unwrap();
        p.apply_eq_preset("Mine", &mine);
        assert_eq!(p.equalizer[2].gain, 3.5);
        // The old config file still reads (and keeps its ten bands).
        let toml = toml::to_string(&p).unwrap();
        assert_eq!(toml::from_str::<Playback>(&toml).unwrap().equalizer.len(), 10);
        assert!(p.preserve_pitch && !p.transcode.enabled && p.mpv_path.is_empty());
    }

    #[test]
    fn extra_parameters_are_one_per_line() {
        assert_eq!(
            parse_mpv_extra_args("--gapless-audio=weak\n\n  prefetch-playlist=yes \r\n-v"),
            ["--gapless-audio=weak", "--prefetch-playlist=yes", "-v"]
        );
        assert!(parse_mpv_extra_args("  \n").is_empty());
    }

    #[test]
    fn transcode_switched_on_is_active_even_with_nothing_set() {
        assert!(Transcode { enabled: true, ..Default::default() }.active());
        assert!(
            !Transcode { enabled: false, format: "opus".into(), bitrate: 128, max_sample_rate: 0 }.active()
        );
    }

    #[test]
    fn transcode_format_is_trimmed_and_lowercase() {
        let t = Transcode { enabled: true, format: " Opus ".into(), ..Default::default() };
        assert_eq!(t.format().as_deref(), Some("opus"));
        assert_eq!(Transcode::default().format(), None);
    }
}
