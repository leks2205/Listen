//! The AI DJ: when a set's last song starts, Gemini picks the next set of songs (Settings → AI DJ → Songs per set) from a library pool and writes
//! the break, which is spoken and aired. The break sits at random between songs (clip in mpv's "next" slot),
//! over the song's end, the next song's start, or across the change; those three play on a second mpv under
//! which the music is ducked (see `fade`). Any failure falls back to the Auto-DJ; playback never waits.

use super::substitute::{Substitutes, stream_for};
use super::{Listen, Message, Setting, Sources, err};
use iced::Task;
use listen_core::model::{ImageRef, ServerId, Song};
use listen_core::versions::{dedupe_versions, song_key};
use listen_dj::prompt::Turn;
use listen_dj::quota::{self, Quota};
use listen_dj::{BreakMode, DjError, Gemini, Persona, PlanRequest, Played};
use listen_player::Track;
use rand::seq::{IndexedRandom, SliceRandom};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

/// Focus mode: at least this many candidates stay in the AI DJ's pool.
const FOCUS_POOL: usize = 12;
/// Keyring entry of the Gemini API key.
const KEY_ENTRY: &str = "gemini-api-key";
/// Songs offered to the model per set.
const POOL: usize = 40;
/// Of those, at most this many come from the listening history (heavy rotation, not heard for a while).
/// ("Only favourites" raises it to half the pool.)
const HISTORY_SLOTS: usize = 5;
/// Places kept free for random library songs (variety); at least this many of the pool are random
/// when the source returns enough.
const RANDOM_SLOTS: usize = 6;
/// History songs looked at per bucket before keeping the ones that fit the moment.
const HISTORY_LOOKUP: usize = 30;
/// Voice level before the user's offset (music with ReplayGain sits around here).
const VOICE_DBFS: f32 = -17.0;
/// Don't put the clip in the next slot this close to the end of a song
/// (mpv may already be switching to the prefetched track).
const ARM_MARGIN: Duration = Duration::from_secs(6);

/// A break waiting for or on air.
#[derive(Debug, Clone, Default)]
pub enum Break {
    #[default]
    None,
    /// Airs before the queue item `before_uid`: as a clip, or (no clip:
    /// quota used up / speech failed) as text on screen.
    Armed { before_uid: u64, clip: Option<PathBuf>, line: String, mode: BreakMode, clip_secs: f32 },
    /// Between songs: the clip is playing in the music player (the queue
    /// still points at the song before it).
    Airing { clip: PathBuf },
    /// The voice player is talking over the music.
    Overlap { clip: PathBuf, mode: BreakMode },
}

#[derive(Debug, Default)]
pub struct DjState {
    /// The song the DJ was started from (the mood to keep).
    pub seed: Option<Song>,
    /// What the Auto-DJ would have played after the seed (more of its mood).
    seed_context: Vec<Song>,
    mood: Option<String>,
    /// The first set's mood: the session's anchor.
    seed_mood: Option<String>,
    /// Finished songs since the last break.
    played: Vec<Played>,
    last_line: Option<String>,
    busy: bool,
    /// When `busy` was set, to notice a plan that never came back.
    busy_since: Option<Instant>,
    /// The queue ran out while the DJ was still planning: play the set when it lands.
    stalled: bool,
    pub brk: Break,
    /// The line on screen: (text, spoken).
    pub caption: Option<(String, bool)>,
    /// Next plan is the first after switching on (intro line).
    first: bool,
    sets_since_talk: u32,
    failures: u32,
    backoff_until: Option<Instant>,
    /// Version keys of songs the DJ queued recently, so sets don't repeat.
    history: VecDeque<String>,
    /// Songs the listener queued themselves (oldest first): they steer the
    /// DJ together with the seed.
    pub listener_picks: Vec<Song>,
    /// The clip is what mpv has in its "next" slot.
    clip_in_slot: bool,
    /// Bumped when the DJ is re-seeded or switched off (drops late plans).
    generation: u64,
    pub(super) key: Option<String>,
    /// Text of the API key field in settings.
    pub key_input: String,
    /// Status line in the settings (key saved, test result, errors).
    pub status: Option<String>,
    quota: Quota,
    /// A voice preview is being generated.
    pub previewing: bool,
    /// Stop the voice player (set where no task can be returned; see `update`).
    pub(super) stop_voice: bool,
    /// Queue item the DJ talked over the end of (not "played since the break").
    talked_over: Option<u64>,
    /// How the current queue item came in (uid, mix phrase; `None` = not
    /// mixed), for the "played" list (see `dj_mix`).
    pub(super) entered: Option<(u64, Option<String>)>,
    /// "Tell the DJ": the listener's active requests (kept in `ai-dj-requests.json`).
    pub requests: listen_dj::Requests,
    /// A request changed since the last set (the break acknowledges it).
    pub(super) requests_fresh: bool,
    /// Mean energy of the songs a request just replaced (Calmer / More energy beat it).
    pub(super) steer_energy: Option<f32>,
    /// The text box of Tell the DJ.
    pub request_input: String,
}

/// What mpv's "next" slot should hold.
pub enum Slot {
    Clip(Track),
    Song(Box<Song>),
}

/// A finished plan, ready to queue.
#[derive(Debug, Clone)]
pub struct Planned {
    songs: Vec<Song>,
    mood: String,
    line: String,
    clip: Option<PathBuf>,
    /// Spoken length of the clip.
    clip_secs: f32,
    /// The seed context, when it had to be looked up for this plan.
    seed_context: Vec<Song>,
    mode: BreakMode,
    /// Speech was wanted but failed.
    tts_error: Option<DjError>,
    /// The candidates Gemini chose from (bridge candidates).
    pool: Vec<Song>,
    /// Why each of `songs` was picked (same order).
    whys: Vec<listen_core::queue::Why>,
}

#[cfg(test)]
impl Listen {
    /// A plan for the DJ's current generation arrives (tests elsewhere in the app).
    pub(super) fn dj_plan_arrives(&mut self, planned: Planned) -> Task<Message> {
        self.dj_planned(self.dj.generation, Ok(planned))
    }
}

#[cfg(test)]
impl Planned {
    /// A set of `songs` (each with its reason) without speech, as Gemini's plan would hand it over.
    pub(super) fn of(songs: Vec<Song>, whys: Vec<listen_core::queue::Why>) -> Self {
        Self {
            songs,
            mood: "calm".into(),
            line: String::new(),
            clip: None,
            clip_secs: 0.0,
            seed_context: vec![],
            mode: BreakMode::Between,
            tts_error: None,
            pool: vec![],
            whys,
        }
    }
}

impl DjState {
    pub fn has_key(&self) -> bool {
        self.key.is_some()
    }
}

pub async fn resolve_slot(
    sources: &Sources,
    subs: &Substitutes,
    slot: Option<Slot>,
) -> Result<Option<Track>, String> {
    match slot {
        Some(Slot::Clip(track)) => Ok(Some(track)),
        Some(Slot::Song(song)) => stream_for(sources, subs, &song).await.map(Some),
        None => Ok(None),
    }
}

/// A plan that has not returned after this long is given up on (the requests
/// themselves time out well before).
const BUSY_LIMIT: Duration = Duration::from_secs(240);

/// Why the AI DJ plans no set now (see [`plan_blocker`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Blocker {
    Off,
    AlreadyPlanning,
    SongsQueued,
    /// After a failed plan; the Auto-DJ fills in meanwhile.
    BackingOff,
}

impl std::fmt::Display for Blocker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Blocker::Off => "off",
            Blocker::AlreadyPlanning => "already planning",
            Blocker::SongsQueued => "songs still queued",
            Blocker::BackingOff => "backing off",
        })
    }
}

/// Why a set is not planned now; `None` when it should be.
fn plan_blocker(on: bool, busy: bool, upcoming: usize, backing_off: bool) -> Option<Blocker> {
    if !on {
        Some(Blocker::Off)
    } else if busy {
        Some(Blocker::AlreadyPlanning)
    } else if upcoming > 0 {
        Some(Blocker::SongsQueued)
    } else if backing_off {
        Some(Blocker::BackingOff)
    } else {
        None
    }
}

fn busy_expired(busy: bool, since: Option<Instant>, now: Instant) -> bool {
    busy && since.is_some_and(|t| now.duration_since(t) > BUSY_LIMIT)
}

impl Listen {
    /// Whether the next planned set gets a voiced break: its turn by `talk_every`, not in Focus mode (the DJ
    /// keeps quiet), not while casting, and within the voice quota.
    pub(super) fn dj_voice_next(&self) -> bool {
        let talk = self.dj.sets_since_talk + 1 >= self.config.settings.ai_dj.talk_every.max(1);
        talk && !self.focus_on() && !self.dlna_casting() && self.dj.quota.can_voice(quota::unix_now())
    }

    pub fn ai_dj_on(&self) -> bool {
        self.config.settings.ai_dj.enabled && !self.demo
    }

    pub fn dj_persona(&self) -> &'static Persona {
        Persona::by_id(&self.config.settings.ai_dj.persona)
    }

    /// The queue item a pending break airs before (for the queue marker).
    pub fn dj_break_before(&self) -> Option<u64> {
        match &self.dj.brk {
            Break::Armed { before_uid, .. } => Some(*before_uid),
            _ => None,
        }
    }

    /// A "between songs" clip is armed before queue item `uid` (that pair
    /// plays gapless with the clip instead of a DJ transition).
    pub(super) fn dj_between_before(&self, uid: u64) -> bool {
        matches!(&self.dj.brk, Break::Armed { before_uid, mode: BreakMode::Between, clip: Some(_), .. } if *before_uid == uid)
            && self.ai_dj_on()
    }

    /// A talk-over break planned before queue item `uid`, for the mix planner.
    pub(super) fn dj_voice_break(&self, uid: u64) -> Option<listen_mix::plan::VoiceBreak> {
        use listen_mix::plan::{VoiceBreak, VoiceMode};
        let Break::Armed { before_uid, mode, clip: Some(_), clip_secs, .. } = &self.dj.brk else {
            return None;
        };
        if *before_uid != uid || !self.ai_dj_on() {
            return None;
        }
        let mode = match mode {
            BreakMode::Outro => VoiceMode::Outro,
            BreakMode::Across => VoiceMode::Across,
            BreakMode::Intro => VoiceMode::Intro,
            BreakMode::Between => return None,
        };
        Some(VoiceBreak { mode, clip_secs: f64::from(*clip_secs) })
    }

    pub fn dj_airing(&self) -> bool {
        matches!(self.dj.brk, Break::Airing { .. })
    }

    /// The DJ is talking over the music (voice player).
    pub fn dj_overlapping(&self) -> bool {
        matches!(self.dj.brk, Break::Overlap { .. })
    }

    fn dj_dir(&self) -> Option<PathBuf> {
        self.paths.as_ref().map(|p| p.cache_dir.join("dj"))
    }

    pub(super) fn requests_file(&self) -> Option<PathBuf> {
        self.paths.as_ref().map(|p| p.data_dir.join("ai-dj-requests.json"))
    }

    /// Tell the DJ: the requests changed. The not-yet-started DJ songs make way and the DJ plans a new
    /// set at once, to start right after the song playing now. Only a next DJ song whose transition has
    /// started (`Phase::decks_busy`: its deck is loading or the blend is playing) stays, with the new set
    /// behind it; a transition that is merely planned or waiting is cancelled and its song dropped.
    pub(super) fn dj_replan(&mut self) -> Task<Message> {
        self.dj.requests_fresh = true;
        if !self.ai_dj_on() {
            return Task::none();
        }
        let start = self.queue.len() - self.queue.upcoming();
        let keep_next = self.mix.started_into_next();
        let cancel = if self.mix.owns_next() && !keep_next {
            self.mix_cancel("Tell the DJ replaced the next song")
        } else {
            Task::none()
        };
        let gone: Vec<(u64, Song)> = self
            .queue
            .iter()
            .skip(start)
            .enumerate()
            .filter(|(n, i)| i.auto && !(keep_next && *n == 0))
            .map(|(_, i)| (i.uid, i.song.clone()))
            .collect();
        let lookup = self.flow_lookup();
        let replaced: Vec<Song> = gone.iter().map(|(_, s)| s.clone()).collect();
        let energy = |s: &Song| listen_dj::steer::Facts {
            energy: lookup(s).map(|f| f.mood.energy),
            ..Default::default()
        };
        self.dj.steer_energy = listen_dj::steer::mean_energy(&replaced, energy)
            .or_else(|| self.queue.current().and_then(|i| lookup(&i.song)).map(|f| f.mood.energy));
        let uids: Vec<u64> = gone.iter().map(|(u, _)| *u).collect();
        if let Break::Armed { before_uid, .. } = &self.dj.brk
            && uids.contains(before_uid)
        {
            self.drop_break();
        }
        self.queue.remove_many(&uids);
        // The DJ song a started mix keeps doesn't hold the new set back: it is planned behind it now.
        let kept = self.queue.iter().skip(start).take_while(|i| i.auto).count().min(usize::from(keep_next));
        // A plan already under way was made without the change: drop it when it lands.
        self.dj.generation += 1;
        self.dj.busy = false;
        self.dj.stalled = false;
        let blocker = self.dj_plan_blocker(kept);
        tracing::info!(
            "Tell the DJ: {} request(s); {} queued DJ songs replaced, {}",
            self.dj.requests.items.len(),
            uids.len(),
            match blocker {
                None => "planning a new set".to_string(),
                Some(why) => format!("new set later ({why})"),
            }
        );
        Task::batch([cancel, self.refresh_next(), self.dj_plan_past(kept)])
    }

    fn quota_file(&self) -> Option<PathBuf> {
        self.paths.as_ref().map(|p| p.data_dir.join("ai-dj-quota.json"))
    }

    /// Start-up: API key (env var first, then keyring), quota counter, and
    /// clips left over from the last run.
    pub(super) fn dj_boot(&mut self) {
        if self.demo {
            return;
        }
        self.dj.key = std::env::var("LISTEN_GEMINI_API_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty())
            .or_else(|| self.secrets.as_ref().and_then(|s| s.get(&ServerId(KEY_ENTRY.into()))));
        if let Some(file) = self.quota_file() {
            self.dj.quota = Quota::load(&file);
        }
        if let Some(file) = self.requests_file() {
            self.dj.requests = listen_dj::Requests::load(&file);
        }
        if let Some(dir) = self.dj_dir()
            && let Ok(entries) = std::fs::read_dir(dir)
        {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("break-") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    fn save_quota(&mut self) {
        if let Some(file) = self.quota_file() {
            self.dj.quota.save(&file);
        }
    }

    fn roll_quota(&mut self) {
        self.dj.quota.roll(quota::pacific_day(SystemTime::now()));
    }

    /// Album Play swapped the picks `from` for albums: a break armed before one of them airs before
    /// `to` (the first track of the first album) instead.
    pub(super) fn dj_break_moved(&mut self, from: &[u64], to: u64) {
        if let Break::Armed { before_uid, .. } = &mut self.dj.brk
            && from.contains(before_uid)
        {
            *before_uid = to;
        }
    }

    pub(super) fn drop_break(&mut self) {
        match std::mem::take(&mut self.dj.brk) {
            Break::Armed { clip: Some(clip), .. } | Break::Airing { clip } => {
                let _ = std::fs::remove_file(clip);
            }
            Break::Overlap { clip, .. } => {
                // Cut the voice and put the music straight back up.
                self.dj.stop_voice = true;
                self.duck(false, true);
                let _ = std::fs::remove_file(clip);
            }
            _ => {}
        }
        self.dj.clip_in_slot = false;
    }

    /// Switches the DJ on (seeded with the current song) or off.
    pub(super) fn dj_switch(&mut self, on: bool) -> Task<Message> {
        self.config.settings.ai_dj.enabled = on;
        self.save_config();
        self.dj.generation += 1;
        self.dj.busy = false;
        self.dj.stalled = false;
        self.drop_break();
        self.dj.caption = None;
        if !on {
            self.voice = None; // closes the voice player
            return self.refresh_next();
        }
        if !self.dj.has_key() {
            self.toast_warning("AI DJ: add a Gemini API key in Settings → AI DJ first.".into());
            self.config.settings.ai_dj.enabled = false;
            self.save_config();
            return Task::none();
        }
        // Songs the listener queued while the DJ was off still count.
        let picks = std::mem::take(&mut self.dj.listener_picks);
        self.dj_reseed();
        self.dj.listener_picks = picks;
        // Auto-DJ songs queued before are replaced by the DJ's own sets; what
        // they were tells the DJ more about the mood.
        let auto: Vec<(u64, Song)> = self
            .queue
            .iter()
            .skip(self.queue.len() - self.queue.upcoming())
            .filter(|i| i.auto)
            .map(|i| (i.uid, i.song.clone()))
            .collect();
        for (uid, song) in auto {
            self.queue.remove(uid);
            self.dj.seed_context.push(song);
        }
        Task::batch([self.refresh_next(), self.dj_maybe_plan()])
    }

    /// A set still being planned is not wanted any more: it is dropped when it arrives.
    pub(super) fn dj_plan_outdated(&mut self) {
        self.dj.generation += 1;
        self.dj.busy = false;
    }

    /// The current song becomes the new mood seed.
    pub(super) fn dj_reseed(&mut self) {
        self.dj_plan_outdated();
        self.dj.seed = self.queue.current().map(|i| i.song.clone());
        self.dj.seed_context.clear();
        self.dj.listener_picks.clear();
        self.dj.mood = None;
        self.dj.seed_mood = None;
        self.dj.played.clear();
        self.dj.first = true;
        self.dj.sets_since_talk = 0;
        self.dj.failures = 0;
        self.dj.backoff_until = None;
        self.drop_break();
        self.dj.caption = None;
    }

    /// The seed follows the listener: a song they picked or queued themselves (play next, add to queue)
    /// leads the next set once it plays, so the DJ continues from it, not from an older seed.
    pub(super) fn dj_seed_follows(&mut self) {
        let Some(item) = self.queue.current().filter(|i| !i.auto && i.bridge.is_none()) else { return };
        if self.dj.seed.as_ref().is_some_and(|s| song_key(s) == song_key(&item.song)) {
            return;
        }
        tracing::info!("AI DJ: the listener's pick “{}” is the new seed", item.song.title);
        self.dj.seed = Some(item.song.clone());
        self.dj.seed_context.clear();
        self.dj.seed_mood = None;
    }

    /// Notes that the current song ended (naturally or skipped).
    fn dj_finished(&mut self, skipped: bool) {
        if let Some(item) = self.queue.current() {
            if self.dj.talked_over.take() == Some(item.uid) {
                return; // the DJ talked over its end: already part of the last break
            }
            let mixed_in =
                self.dj.entered.as_ref().filter(|(uid, _)| *uid == item.uid).and_then(|(_, how)| how.clone());
            self.dj.played.push(Played { song: item.song.clone(), skipped, by_user: !item.auto, mixed_in });
            if self.dj.played.len() > 12 {
                self.dj.played.remove(0);
            }
        }
    }

    /// User pressed "next".
    pub(super) fn dj_on_next(&mut self) {
        if !self.ai_dj_on() {
            return;
        }
        if self.dj_airing() {
            // Skipping the break itself: the set after it starts.
            self.drop_break();
            self.dj.caption = None;
        } else {
            self.dj_finished(true);
        }
    }

    /// A different track is started by hand (or after a failure).
    pub(super) fn dj_interrupt(&mut self) {
        if self.dj_airing() || self.dj_overlapping() {
            self.drop_break();
            self.dj.caption = None;
        }
        if self.ducked() {
            self.duck(false, true);
        }
    }

    /// mpv moved on. Returns the task when this was the clip starting to air
    /// (the queue must NOT advance then).
    pub(super) fn dj_on_advanced(&mut self) -> Option<Task<Message>> {
        if let Break::Airing { .. } = self.dj.brk {
            // The clip finished; the queue advances to the new set as usual.
            self.drop_break();
            self.dj.caption = None;
            return None;
        }
        if !self.ai_dj_on() {
            return None;
        }
        // A bridge is a DJ move, not a song of the set.
        if !self.bridge_playing() {
            self.dj_finished(false);
        }
        let Break::Armed { clip: Some(clip), line, mode: BreakMode::Between, .. } = self.dj.brk.clone()
        else {
            return None;
        };
        if !self.dj.clip_in_slot {
            return None;
        }
        tracing::info!("AI DJ break on air (between songs)");
        self.dj.clip_in_slot = false;
        self.dj.brk = Break::Airing { clip };
        self.dj.caption = Some((line.clone(), true));
        self.dj.last_line = Some(line);
        self.dj.played.clear();
        self.dj.sets_since_talk = 0;
        self.bump_token();
        self.playback.position = Duration::ZERO;
        self.playback.duration = None;
        self.fader.pos_at = None;
        let player = self.decks.active_player()?;
        let sources = self.sources.clone();
        let subs = self.substitutes.clone();
        let next = self.queue.peek_next().map(|i| i.song.clone());
        Some(Task::perform(
            async move {
                let track = match next {
                    Some(n) => stream_for(&sources, &subs, &n).await.ok(),
                    None => None,
                };
                player.advanced(track.as_ref()).await.map_err(err)
            },
            Message::PlayerDone,
        ))
    }

    /// The clip failed to play: go on with the next set.
    pub(super) fn dj_clip_failed(&mut self) -> Option<Task<Message>> {
        if !self.dj_airing() {
            return None;
        }
        tracing::warn!("AI DJ clip failed to play; skipping the break");
        self.drop_break();
        self.dj.caption = None;
        Some(match self.queue.skip_next() {
            Some(_) => self.start_current(),
            None => self.stop_player(),
        })
    }

    /// What goes into mpv's "next" slot: the armed clip right before its
    /// set, else the next song.
    pub(super) fn next_slot(&mut self) -> Option<Slot> {
        let next = self.queue.peek_next()?;
        let remaining = self.duration().saturating_sub(self.playback.position);
        if let Break::Armed { before_uid, clip: Some(clip), mode: BreakMode::Between, .. } = &self.dj.brk
            && next.uid == *before_uid
            && self.ai_dj_on()
            && !self.sleep_stops_before(Some(&next.song))
            && (remaining > ARM_MARGIN || self.playback.position.is_zero())
        {
            self.dj.clip_in_slot = true;
            return Some(Slot::Clip(Track::voice_clip(clip.to_string_lossy())));
        }
        self.dj.clip_in_slot = false;
        Some(Slot::Song(Box::new(next.song.clone())))
    }

    /// Called on every track change (instead of the Auto-DJ while on).
    pub(super) fn dj_track_changed(&mut self) -> Task<Message> {
        if self.dj_airing() {
            return Task::none();
        }
        self.dj_note_entered();
        self.dj_seed_follows();
        let current = self.queue.current().map(|i| i.uid);
        let mut start = Task::none();
        match self.dj.brk.clone() {
            // The new set starts with the DJ talking over its first song.
            Break::Armed { before_uid, clip: Some(clip), line, mode: BreakMode::Intro, .. }
                if Some(before_uid) == current && self.voice.is_some() && !self.dlna_casting() =>
            {
                start = self.start_overlap(clip, line, BreakMode::Intro);
            }
            // The set started without the clip airing (no voice, too late to
            // arm, or skipped into): show the line instead.
            Break::Armed { before_uid, line, .. } if Some(before_uid) == current => {
                self.drop_break();
                self.dj.caption = Some((line.clone(), false));
                self.dj.last_line = Some(line);
                self.dj.played.clear();
                self.dj.sets_since_talk = 0;
            }
            // Still talking across the change: the new song starts turned down.
            Break::Overlap { .. } => {}
            _ => {
                self.dj.caption = None;
                if self.ducked() {
                    self.duck(false, true);
                }
            }
        }
        Task::batch([start, self.dj_maybe_plan()])
    }

    /// Called with each position report: starts a break that talks over the
    /// end of the song at the right moment.
    pub(super) fn dj_check_overlap(&mut self) -> Option<Task<Message>> {
        let Break::Armed { before_uid, clip: Some(clip), line, mode, clip_secs } = &self.dj.brk else {
            return None;
        };
        if !matches!(mode, BreakMode::Outro | BreakMode::Across)
            || self.dlna_casting()
            || !self.playback.playing
            || self.voice.is_none()
            || self.queue.peek_next().map(|i| i.uid) != Some(*before_uid)
        {
            return None;
        }
        // With a DJ transition into the next song, the song "ends" where the
        // instrumental stretch of the blend ends (the planner's voice window).
        let total = match self.mix.plan().filter(|_| self.mix.owns_next()) {
            Some(plan) => plan.voice_window.map_or(plan.handover_out_s, |(_, end)| end) as f32,
            None => self.duration().as_secs_f32(),
        };
        let remaining = total - self.playback.position.as_secs_f32();
        if total <= 0.0 || remaining > lead_secs(*mode, *clip_secs) {
            return None;
        }
        let (clip, line, mode) = (clip.clone(), line.clone(), *mode);
        self.dj.talked_over = self.queue.current().map(|i| i.uid);
        Some(self.start_overlap(clip, line, mode))
    }

    /// The voice player starts talking over the music, which is turned down.
    fn start_overlap(&mut self, clip: PathBuf, line: String, mode: BreakMode) -> Task<Message> {
        tracing::info!("AI DJ break on air ({})", mode.name());
        // Over an intro the song starts already turned down; otherwise the knob turns.
        self.duck(true, mode == BreakMode::Intro);
        self.dj.brk = Break::Overlap { clip: clip.clone(), mode };
        self.dj.caption = Some((line.clone(), false));
        self.dj.last_line = Some(line);
        self.dj.played.clear();
        self.dj.sets_since_talk = 0;
        let volume = f32::from(self.playback.volume);
        let muted = self.playback.muted;
        Task::batch([
            self.push_volume(true),
            self.voice_task(move |v| async move {
                v.set_volume(volume).await?;
                v.set_muted(muted).await?;
                v.play(&Track::url(clip.to_string_lossy()), None).await
            }),
        ])
    }

    /// Messages from the voice player.
    pub(super) fn on_voice(&mut self, msg: crate::playback::PlayerMsg) -> Task<Message> {
        use crate::playback::PlayerMsg;
        use listen_player::PlayerEvent;
        match msg {
            PlayerMsg::Ready(player) => {
                tracing::info!("AI DJ voice player ready");
                self.voice = Some(player);
                let s = &self.config.settings.playback;
                let audio = listen_player::AudioSettings {
                    replay_gain: "no".into(),
                    audio_device: s.audio_device.clone(),
                    ..Default::default()
                };
                let volume = f32::from(self.playback.volume);
                return self.voice_task(move |v| async move {
                    v.apply(&audio).await?;
                    v.set_volume(volume).await
                });
            }
            PlayerMsg::Failed(e) => tracing::warn!("AI DJ voice player failed to start: {e}"),
            PlayerMsg::Event(PlayerEvent::Ended | PlayerEvent::Error(_)) => {
                if let Break::Overlap { clip, .. } = std::mem::take(&mut self.dj.brk) {
                    // Done talking: turn the music back up.
                    let _ = std::fs::remove_file(clip);
                    self.duck(false, false);
                }
            }
            PlayerMsg::Event(PlayerEvent::Crashed) => {
                self.voice = None;
                if self.dj_overlapping() {
                    self.drop_break();
                }
            }
            PlayerMsg::Event(_) => {}
        }
        Task::none()
    }

    /// Periodic check (the track-change trigger alone can be missed): unsticks a
    /// plan that never returned and plans again once the queue is down to its last song.
    pub(super) fn dj_watch(&mut self) -> Task<Message> {
        if !self.ai_dj_on() {
            return Task::none();
        }
        if busy_expired(self.dj.busy, self.dj.busy_since, Instant::now()) {
            tracing::warn!("AI DJ: a plan did not come back in time; dropping it");
            self.dj.generation += 1;
            self.dj.busy = false;
            self.dj.busy_since = None;
        }
        self.dj_maybe_plan()
    }

    /// Plays on when the queue had run out (or the player went idle) and songs have
    /// arrived since.
    fn dj_resume(&mut self) -> Option<Task<Message>> {
        if self.playback.playing
            || self.queue.peek_next().is_none()
            || !(self.dj.stalled || self.playback.idle)
        {
            return None;
        }
        self.dj.stalled = false;
        tracing::info!("AI DJ: the queue had run out; playing the new songs");
        self.queue.advance();
        Some(self.start_current())
    }

    /// Plays the new songs if the queue had run out (also after the Auto-DJ filled in).
    pub(super) fn dj_after_fill(&mut self) -> Option<Task<Message>> {
        if self.ai_dj_on() { self.dj_resume() } else { None }
    }

    /// The queue ended with the DJ on: whatever arrives next must start.
    pub(super) fn dj_queue_ended(&mut self) {
        self.dj.stalled = self.ai_dj_on() && self.queue.upcoming() == 0;
    }

    pub(super) fn dj_not_stalled(&mut self) {
        self.dj.stalled = false;
    }

    /// Plans the next set when the current song is the last one queued.
    pub(super) fn dj_maybe_plan(&mut self) -> Task<Message> {
        self.dj_plan_past(0)
    }

    /// Why no set is planned now, not counting the first `kept` upcoming songs (see [`Self::dj_plan_past`]).
    pub(super) fn dj_plan_blocker(&self, kept: usize) -> Option<Blocker> {
        plan_blocker(
            self.ai_dj_on(),
            self.dj.busy,
            self.queue.upcoming().saturating_sub(kept),
            self.backing_off(),
        )
    }

    /// Plans a set unless something blocks it; the first `kept` upcoming songs don't count as "still
    /// queued" (Tell the DJ: the next DJ song a started mix keeps, the new set goes behind it).
    pub(super) fn dj_plan_past(&mut self, kept: usize) -> Task<Message> {
        if let Some(why) = self.dj_plan_blocker(kept) {
            if why == Blocker::BackingOff {
                tracing::debug!("AI DJ: backing off after an error; Auto-DJ fills in");
                return self.fetch_autodj();
            }
            tracing::debug!("AI DJ: not planning ({why})");
            return Task::none();
        }
        let Some(current) = self.queue.current().map(|i| i.song.clone()) else {
            tracing::debug!("AI DJ: not planning (nothing playing)");
            return Task::none();
        };
        let Some(key) = self.dj.key.clone() else {
            tracing::debug!("AI DJ: no API key; Auto-DJ fills in");
            return self.fetch_autodj();
        };
        let seed = self.dj.seed.get_or_insert_with(|| current.clone()).clone();
        let source =
            self.sources.get(&seed.server_id).or_else(|| self.sources.get(&current.server_id)).cloned();
        let Some(source) = source else {
            tracing::debug!("AI DJ: not planning (source not connected)");
            return Task::none();
        };

        self.roll_quota();
        let s = self.config.settings.ai_dj.clone();
        let talk = self.dj.sets_since_talk + 1 >= s.talk_every.max(1);
        // Focus mode: the DJ keeps quiet (no voiced breaks) and picks from a focus-friendly pool.
        let focus = self.focus_on();
        let voice = self.dj_voice_next();
        self.dj.quota.planned += 1;
        self.save_quota();
        self.dj.sets_since_talk += 1;
        self.dj.busy = true;
        self.dj.busy_since = Some(Instant::now());
        // Where the break sits, at random among what fits: talking over the
        // end of the song needs enough of it left for Gemini to answer.
        let remaining = self.duration().saturating_sub(self.playback.position).as_secs_f32();
        let modes: Vec<BreakMode> = BreakMode::ALL
            .into_iter()
            .filter(|m| match m {
                BreakMode::Between => true,
                BreakMode::Intro => voice && self.voice.is_some(),
                BreakMode::Outro | BreakMode::Across => voice && self.voice.is_some() && remaining > 30.0,
            })
            .collect();
        let mut mode = *modes.choose(&mut rand::rng()).unwrap_or(&BreakMode::Between);
        // Testing hook: LISTEN_AI_DJ_MODES=outro,intro,across,between (in turn).
        if let Ok(list) = std::env::var("LISTEN_AI_DJ_MODES") {
            let forced: Vec<BreakMode> = list
                .split(',')
                .filter_map(|m| match m.trim() {
                    "between" => Some(BreakMode::Between),
                    "outro" => Some(BreakMode::Outro),
                    "intro" => Some(BreakMode::Intro),
                    "across" => Some(BreakMode::Across),
                    _ => None,
                })
                .collect();
            if let Some(m) = forced.get(self.dj.quota.planned as usize % forced.len().max(1))
                && modes.contains(m)
            {
                mode = *m;
            }
        }

        // Nothing that played this session, is queued, or was picked lately —
        // in any version.
        let exclude: HashSet<String> = self
            .queue
            .iter()
            .map(|i| song_key(&i.song))
            .chain(self.dj.history.iter().cloned())
            .chain(self.session_played.iter().cloned())
            .chain(self.auto_blocked())
            .collect();
        // Heart-rate mode: the pool is narrowed to (and topped up with) songs that fit the tempo.
        let tempo = self.hr_target();
        let tempo_store = tempo.map(|_| self.hr_store());
        // The scene of what plays now (the current song, then the ones before it) for the pool gate.
        let scene_store = self.dj_scene_store();
        let mut tempo_skip = exclude.clone();
        tempo_skip.extend(self.queue.current().map(|i| song_key(&i.song)));
        let picks = self.dj.listener_picks.clone();
        // A playlist started with the DJ on: the songs of it still to come are candidates too.
        let playlist = self.ai_dj_playlist(&exclude);
        let requests = self.dj.requests.clone();
        let requests_fresh = std::mem::take(&mut self.dj.requests_fresh);
        let steer_energy = self.dj.steer_energy.take();
        // What the listener knows (tags in the prompt) and favourites from the history for the pool.
        let now_secs = listen_core::history::now_secs();
        let listening = listen_dj::Listening::new(&self.history.entries, now_secs);
        // "Only favourites" pulls many more of them from the history.
        let (lookup_n, slots) =
            if requests.wants_favourites() { (POOL, POOL / 2) } else { (HISTORY_LOOKUP, HISTORY_SLOTS) };
        let (heavy, rediscover) =
            listen_dj::familiarity::history_candidates(&self.history.entries, now_secs, lookup_n);
        let connected = |s: &Song| self.sources.contains_key(&s.server_id);
        let from_history: (Vec<Song>, Vec<Song>) = (
            heavy.into_iter().filter(connected).collect(),
            rediscover.into_iter().filter(connected).collect(),
        );
        let lookup = self.flow_lookup();
        let flow_ctx = self.flow_ctx(&lookup);
        // The new set follows the last queued song.
        let anchor = self.queue.iter().last().map_or_else(|| current.clone(), |i| i.song.clone());
        let mix_preview = self.dj_mix_preview(mode, voice);
        let http = self.http.clone();
        let persona = self.dj_persona();
        let played = self.dj.played.clone();
        let mood = self.dj.mood.clone();
        let seed_mood = self.dj.seed_mood.clone();
        let last_line = self.dj.last_line.clone();
        let first = std::mem::take(&mut self.dj.first);
        // Two-host shows: the co-host chimes in about every other break.
        let duo = persona.cohost.is_some() && rand::random_bool(0.5);
        let seed_context = self.dj.seed_context.clone();
        let context_len = self.config.settings.auto_dj.item_count.clamp(1, 10) as usize;
        let dir = self.dj_dir();
        let generation = self.dj.generation;
        // Album Play: each pick becomes its whole album (expanded here, so the break airs before track 1
        // of the first album), and a set has at most two picks.
        let album_play = self.album_play_on();
        let album_played = if album_play { self.albums_played(&[]) } else { HashSet::new() };
        let album_sources = self.sources.clone();
        let skip_singles = self.config.settings.playback.skip_singles;
        let (set_min, set_max) = {
            let max = s.set_max.max(s.set_min).max(1) as usize;
            let max = if album_play { max.min(listen_core::album_play::AI_DJ_SET_PICKS) } else { max };
            ((s.set_min.max(1) as usize).min(max), max)
        };
        tracing::info!(
            "AI DJ planning a set (seed “{}”, {} played since the break, voice: {voice}, break {})",
            seed.title,
            played.len(),
            mode.name()
        );
        Task::perform(
            async move {
                let gemini = Gemini::new(http, key)?;
                let (pool, similar) = candidates(
                    source,
                    &seed,
                    &current,
                    &picks,
                    from_history,
                    slots,
                    &exclude,
                    &lookup,
                    &flow_ctx,
                )
                .await;
                // Only songs of the scene that plays now (its language, genre and decade: no 2020s idol
                // song after a 1980s ballad); a short pool is topped up with songs of that scene from the
                // history and the analysis store, never with another scene.
                let here_flow = lookup(&current);
                let gated = scene_store.with_scene(|scene| {
                    listen_mix::pool::gate_pool(
                        pool,
                        scene,
                        || scene_store.candidates(),
                        &tempo_skip,
                        listen_mix::pool::MIN_POOL,
                        listen_mix::pool::TOP_UP_TO,
                        here_flow.as_ref(),
                    )
                });
                if let Some(note) = gated.note("AI DJ") {
                    tracing::info!("{note}");
                }
                let session_scene = gated.scene;
                let pool_scenes: std::collections::HashMap<String, listen_core::scene::Scene> =
                    gated.scenes.into_iter().collect();
                let mut pool = gated.songs;
                // The playlist's songs join the pool past the scene gate: the listener chose them.
                let playlist_ids: HashSet<String> = match &playlist {
                    Some((name, songs)) => {
                        let before = pool.len();
                        let ids = listen_core::playlist_source::join_pool(&mut pool, songs);
                        tracing::info!(
                            "AI DJ pool: {} songs of playlist “{name}” added",
                            pool.len() - before
                        );
                        ids
                    }
                    None => HashSet::new(),
                };
                // Focus mode: the least sung, calmest candidates (instrumentals first).
                let pool = if focus { super::focus::focus_songs(pool, &lookup, FOCUS_POOL) } else { pool };
                // Tell the DJ: keep the candidates that fit the requests (energy, tempo, what the listener knows).
                let pool = if requests.is_empty() {
                    pool
                } else {
                    let before = pool.len();
                    let facts = |s: &Song| {
                        let f = lookup(s);
                        let known = listening.of(s);
                        listen_dj::steer::Facts {
                            energy: f.as_ref().map(|f| f.mood.energy),
                            bpm: f.as_ref().and_then(|f| f.bpm.filter(|_| f.bpm_confidence >= 0.35)),
                            new_to_you: known.new_to_you,
                            plays: known.plays,
                        }
                    };
                    let pool = listen_dj::steer::filter_pool(pool, facts, &requests, steer_energy);
                    tracing::info!("AI DJ requests: {} of {before} candidates kept", pool.len());
                    pool
                };
                // Heart-rate mode: the candidates whose tempo fits; a short pool is topped up to a dozen
                // with fitting songs from the analysis store that belong to the session's scene (heard
                // ones first), the closest misfits of the pool pad it only when those are short too.
                let pool = match (&tempo, tempo_store) {
                    (Some(target), Some(store)) => {
                        let here = lookup(&current);
                        let fill = store.with_scene(|scene| {
                            listen_mix::tempo::tempo_fill(
                                &pool,
                                |s| super::heart_rate::song_bpm(&lookup, s),
                                || store.candidates(),
                                &tempo_skip,
                                target,
                                super::heart_rate::TEMPO_POOL,
                                here.as_ref(),
                                scene,
                            )
                        });
                        super::heart_rate::log_fill("AI DJ", &fill, target, super::heart_rate::TEMPO_POOL);
                        fill.songs
                    }
                    _ => pool,
                };
                // Nothing queued by the Auto-DJ to learn from: take what it would
                // have picked (the seed's similar songs, in order).
                let looked_up = if seed_context.is_empty() {
                    similar.into_iter().filter(|s| s.id != seed.id).take(context_len).collect()
                } else {
                    Vec::new()
                };
                let context = if seed_context.is_empty() { &looked_up } else { &seed_context };
                tracing::info!(
                    "AI DJ pool: {} candidates; seed context: {} songs{}",
                    pool.len(),
                    context.len(),
                    if seed_context.is_empty() { " (looked up)" } else { " (kept for the session)" }
                );
                if pool.is_empty() {
                    return Err(DjError::Local("no songs to choose from".into()));
                }
                // Measured tempo/key/energy for the prompt.
                let mut notes: std::collections::HashMap<String, String> = pool
                    .iter()
                    .chain([&seed, &current])
                    .chain(context.iter())
                    .chain(picks.iter())
                    .chain(played.iter().map(|p| &p.song))
                    .filter_map(|s| lookup(s).map(|f| (s.id.clone(), f.describe())))
                    .collect();
                // Candidates: how each fits the song playing now, as conclusions ("keys compatible").
                let here = lookup(&current);
                for s in &pool {
                    if let Some(f) = lookup(s) {
                        notes.insert(s.id.clone(), listen_dj::facts::candidate_note(&f, here.as_ref()));
                    }
                }
                // Heart-rate mode: each candidate says whether its tempo fits (the pool holds misfits only
                // when too few songs fit anywhere).
                if let Some(target) = &tempo {
                    for song in &pool {
                        let fits = super::heart_rate::song_bpm(&lookup, song)
                            .map(|b| listen_mix::tempo::fits(target, b));
                        listen_dj::tempo::add_fit_note(notes.entry(song.id.clone()).or_default(), fits);
                    }
                }
                // Each candidate names its scene, and the session's scene is a hard rule.
                for song in &pool {
                    if let Some(scene) = pool_scenes.get(&song.id) {
                        listen_dj::scene::add_note(notes.entry(song.id.clone()).or_default(), scene);
                    }
                }
                // Each playlist candidate says so, and the notes say what the playlist is.
                for song in pool.iter().filter(|s| playlist_ids.contains(&s.id)) {
                    listen_core::playlist_source::add_note(notes.entry(song.id.clone()).or_default());
                }
                let show_notes = listen_dj::scene::rule(&s.notes, session_scene.as_ref());
                let show_notes = match &playlist {
                    Some((name, _)) => listen_core::playlist_source::prompt_rule(&show_notes, name),
                    None => show_notes,
                };
                let show_notes = match &tempo {
                    Some(t) => listen_dj::tempo::rule(&show_notes, t.bpm, t.tol),
                    None => show_notes,
                };
                let familiar = listening.tags(pool.iter());
                // How each candidate would be mixed in, so the DJ knows its craft.
                if let Some(preview) = &mix_preview {
                    preview.annotate(&pool, &mut notes);
                }
                let req = PlanRequest {
                    persona,
                    seed: &seed,
                    seed_context: context,
                    listener_picks: &picks,
                    mood: mood.as_deref(),
                    seed_mood: seed_mood.as_deref(),
                    played: &played,
                    current: Some(&current),
                    last_line: last_line.as_deref(),
                    candidates: &pool,
                    notes: &notes,
                    familiar: &familiar,
                    set_min,
                    set_max,
                    first,
                    mode,
                    duo,
                    show: listen_dj::Show {
                        language: crate::i18n::english_name(crate::i18n::dj_language(&s.language)),
                        location: &s.location,
                        notes: &show_notes,
                    },
                    requests: &requests,
                    requests_fresh,
                    album_play,
                };
                let (plan, _) = gemini.plan(&s.text_model, &req).await?;
                let songs: Vec<Song> = plan.picks.iter().map(|&i| pool[i].clone()).collect();
                let whys: Vec<listen_core::queue::Why> = songs
                    .iter()
                    .zip(&plan.notes)
                    .map(|(song, note)| listen_dj::why::ai_dj(note, &listening.of(song), now_secs))
                    .collect();
                // The picks in an order that blends (tempos within 6 %, sung edges apart where they allow
                // it), every pick kept; the first stays first when the break introduces it. Not with Album
                // Play: there the albums play in the order picked.
                let (songs, whys) = if album_play {
                    (songs, whys)
                } else {
                    flow_ordered(&anchor, songs, whys, talk, &lookup, &flow_ctx)
                };
                let (songs, whys) = if album_play {
                    let picks: Vec<(Song, listen_core::queue::Why)> = songs.into_iter().zip(whys).collect();
                    let albums = listen_source::album_play::expand(
                        |s: &Song| album_sources.get(&s.server_id).cloned(),
                        picks.clone(),
                        &album_played,
                        skip_singles,
                        usize::MAX,
                    )
                    .await;
                    tracing::info!(
                        "AI DJ: Album Play made {} picks {} album tracks",
                        picks.len(),
                        albums.len()
                    );
                    // Every album played already: the picks play as songs rather than no set at all.
                    let picks = if albums.is_empty() { picks } else { albums };
                    picks.into_iter().unzip()
                } else {
                    (songs, whys)
                };
                let (mut clip, mut clip_secs, mut tts_error) = (None, 0.0, None);
                if voice && !plan.turns.is_empty() {
                    match speak(
                        &gemini,
                        &s.tts_model,
                        persona,
                        &plan.turns,
                        s.voice_gain_db,
                        s.place_pronunciation().as_slice(),
                    )
                    .await
                    {
                        Ok(pcm) => match dir.as_ref().map(|d| {
                            clip_secs = pcm.duration_secs();
                            save_clip(d, &pcm)
                        }) {
                            Some(Ok(path)) => clip = Some(path),
                            Some(Err(e)) => tts_error = Some(DjError::Local(e)),
                            None => {}
                        },
                        Err(e) => {
                            tracing::warn!("AI DJ speech failed: {e}");
                            tts_error = Some(e);
                        }
                    }
                }
                let line = if talk { plan.line() } else { String::new() };
                Ok(Planned {
                    songs,
                    mood: plan.mood,
                    line,
                    clip,
                    clip_secs,
                    seed_context: looked_up,
                    mode,
                    tts_error,
                    pool,
                    whys,
                })
            },
            move |r| Message::DjPlanned(generation, r),
        )
    }

    pub(super) fn dj_planned(&mut self, generation: u64, result: Result<Planned, DjError>) -> Task<Message> {
        if generation != self.dj.generation {
            if let Ok(Planned { clip: Some(clip), .. }) = result {
                let _ = std::fs::remove_file(clip);
            }
            return Task::none();
        }
        self.dj.busy = false;
        let planned = match result {
            Ok(p) => p,
            Err(e) => return self.dj_failed(e),
        };
        self.bridge_pool_add(&planned.pool);
        self.dj.failures = 0;
        if self.dj.seed_context.is_empty() {
            self.dj.seed_context = planned.seed_context.clone();
        }
        if let Some(DjError::Quota { daily: true, .. }) = &planned.tts_error {
            tracing::info!(
                "AI DJ: the speech quota is used up; lines are shown as text (speech retried in an hour)"
            );
            self.dj.quota.mark_exhausted(quota::unix_now());
            self.save_quota();
        }
        if planned.clip.is_some() {
            self.roll_quota();
            self.dj.quota.voiced += 1;
            self.dj.quota.clear_exhausted();
            self.save_quota();
        }
        if !planned.mood.is_empty() {
            self.dj.mood = Some(planned.mood.clone());
            self.dj.seed_mood.get_or_insert_with(|| planned.mood.clone());
        }
        let count = planned.songs.len();
        for song in &planned.songs {
            self.dj.history.push_back(song_key(song));
        }
        while self.dj.history.len() > 300 {
            self.dj.history.pop_front();
        }
        let refs: Vec<ImageRef> = planned.songs.iter().filter_map(|s| s.image.clone()).collect();
        let first = planned.songs.first().cloned();
        self.playlist_taken(planned.songs.iter());
        self.queue.add_picked(planned.songs.into_iter().zip(planned.whys).collect());
        let before_uid = self.queue.iter().nth(self.queue.len().saturating_sub(count)).map(|i| i.uid);
        match before_uid {
            Some(before_uid) if !planned.line.is_empty() => {
                let mode = self.feasible_mode(planned.mode, planned.clip_secs, first.as_ref());
                tracing::info!(
                    "AI DJ queued {count} songs; break {} ({}, {:.1}s)",
                    if planned.clip.is_some() { "voiced" } else { "as text" },
                    mode.name(),
                    planned.clip_secs
                );
                self.dj.brk = Break::Armed {
                    before_uid,
                    clip: planned.clip,
                    line: planned.line,
                    mode,
                    clip_secs: planned.clip_secs,
                };
            }
            _ => {
                if let Some(clip) = planned.clip {
                    let _ = std::fs::remove_file(clip);
                }
                tracing::info!("AI DJ queued {count} songs (no break this time)");
            }
        }
        let images = self.request_images(refs.iter().map(Some));
        if let Some(play) = self.dj_resume() {
            return Task::batch([images, play]);
        }
        Task::batch([images, self.refresh_next()])
    }

    /// The planned mode, or the closest one that still fits now that the
    /// clip's length is known (Gemini may have been slow, the song short).
    fn feasible_mode(&self, mode: BreakMode, clip_secs: f32, first: Option<&Song>) -> BreakMode {
        if !mode.over_music() {
            return mode;
        }
        if self.voice.is_none() {
            return BreakMode::Between;
        }
        let remaining = self.duration().as_secs_f32() - self.playback.position.as_secs_f32();
        let fits = |m: BreakMode| remaining > lead_secs(m, clip_secs) + 2.0;
        // Never talk over the next singer: a voice over the new song's start must end before its vocals
        // (from the analysis; unknown intros are trusted).
        let intro = first
            .and_then(|s| self.analysis.as_ref()?.lookup(s))
            .and_then(|r| r.features().and_then(super::dj_mix::instrumental_intro_secs));
        let over_intro = |m: BreakMode| match (m, intro) {
            (BreakMode::Intro, Some(i)) => clip_secs + 0.5 <= i,
            // Across: a bit over half of the clip falls after the change.
            (BreakMode::Across, Some(i)) => clip_secs - lead_secs(BreakMode::Across, clip_secs) + 0.5 <= i,
            _ => true,
        };
        match mode {
            BreakMode::Outro if fits(BreakMode::Outro) => BreakMode::Outro,
            BreakMode::Outro | BreakMode::Across
                if fits(BreakMode::Across) && over_intro(BreakMode::Across) =>
            {
                BreakMode::Across
            }
            BreakMode::Across | BreakMode::Intro if over_intro(BreakMode::Intro) => BreakMode::Intro,
            BreakMode::Outro | BreakMode::Across | BreakMode::Intro if fits(BreakMode::Outro) => {
                BreakMode::Outro
            }
            _ => BreakMode::Between,
        }
    }

    fn backing_off(&self) -> bool {
        self.dj.backoff_until.is_some_and(|t| Instant::now() < t)
    }

    fn dj_failed(&mut self, e: DjError) -> Task<Message> {
        self.dj.failures += 1;
        let wait = match &e {
            DjError::Quota { daily: true, .. } => Duration::from_secs(3600),
            DjError::Quota { retry_after: Some(d), .. } => *d + Duration::from_secs(5),
            _ => Duration::from_secs(30 * 2u64.pow(self.dj.failures.min(6))),
        };
        self.dj.backoff_until = Some(Instant::now() + wait.min(Duration::from_secs(3600)));
        tracing::warn!("AI DJ: {e}; Auto-DJ fills in, retrying in {}s", wait.as_secs());
        match e {
            DjError::Auth | DjError::NoKey => {
                self.toast_warning(
                    "AI DJ: the Gemini API key was rejected — check it in Settings → AI DJ.".into(),
                );
            }
            _ if self.dj.failures == 1 => {
                self.toast_warning(format!("AI DJ unavailable ({e}); similar songs fill in for now."));
            }
            _ => {}
        }
        self.dj.sets_since_talk = self.dj.sets_since_talk.saturating_sub(1);
        self.fetch_autodj()
    }

    // ---- settings -------------------------------------------------------

    pub(super) fn dj_setting(&mut self, change: Setting) -> Task<Message> {
        let s = &mut self.config.settings.ai_dj;
        match change {
            Setting::AiDj(on) => return self.dj_switch(on),
            Setting::AiDjPersona(id) => s.persona = id,
            Setting::AiDjTtsModel(m) => s.tts_model = m,
            Setting::AiDjSetMax(n) => {
                s.set_max = n.clamp(2, 8);
                s.set_min = s.set_min.min(s.set_max);
            }
            Setting::AiDjTalkEvery(n) => s.talk_every = n.clamp(1, 5),
            Setting::AiDjVoiceGain(db) => s.voice_gain_db = db.clamp(-12.0, 12.0),
            Setting::AiDjLocation(text) => s.location = text,
            Setting::AiDjPronunciation(text) => s.location_pronunciation = text,
            Setting::AiDjNotes(text) => s.notes = text,
            Setting::AiDjLanguage(code) => s.language = code,
            Setting::AiDjKeyInput(text) => {
                self.dj.key_input = text;
                return Task::none();
            }
            Setting::AiDjSaveKey => {
                let key = self.dj.key_input.trim().to_string();
                self.dj.key_input.clear();
                if key.is_empty() {
                    if let Some(secrets) = &self.secrets {
                        secrets.delete(&ServerId(KEY_ENTRY.into()));
                    }
                    self.dj.key = None;
                    self.dj.status = Some("API key removed.".into());
                    if self.config.settings.ai_dj.enabled {
                        return self.dj_switch(false);
                    }
                    return Task::none();
                }
                if let (Some(secrets), false) = (&self.secrets, self.ephemeral) {
                    secrets.set(&ServerId(KEY_ENTRY.into()), &key);
                }
                self.dj.key = Some(key);
                // A new key may have its own (or a paid) quota.
                self.dj.quota.clear_exhausted();
                self.dj.backoff_until = None;
                self.dj.failures = 0;
                self.save_quota();
                self.dj.status = Some("API key saved. Checking it…".into());
                return self.dj_preview();
            }
            Setting::AiDjPreview => return self.dj_preview(),
            _ => return Task::none(),
        }
        self.save_config();
        Task::none()
    }

    /// Speaks the persona's sample line (cached per persona and model, so a
    /// preview costs one speech request only once) and plays it.
    fn dj_preview(&mut self) -> Task<Message> {
        let (Some(key), Some(dir)) = (self.dj.key.clone(), self.dj_dir()) else {
            self.dj.status = Some("Add a Gemini API key first.".into());
            return Task::none();
        };
        if self.dj.previewing {
            return Task::none();
        }
        let s = self.config.settings.ai_dj.clone();
        let persona = self.dj_persona();
        let path = dir.join(format!("preview-{}-{}.wav", persona.id, s.tts_model));
        let cached = path.exists();
        if !cached {
            self.roll_quota();
            self.dj.quota.voiced += 1;
            self.save_quota();
        }
        self.dj.previewing = true;
        let http = self.http.clone();
        let mpv = self.player_config.binary.clone();
        Task::perform(
            async move {
                if !cached {
                    let gemini = Gemini::new(http, key)?;
                    let pcm = speak(
                        &gemini,
                        &s.tts_model,
                        persona,
                        &sample_turns(persona),
                        s.voice_gain_db,
                        s.place_pronunciation().as_slice(),
                    )
                    .await?;
                    std::fs::create_dir_all(&dir).map_err(|e| DjError::Local(e.to_string()))?;
                    std::fs::write(&path, listen_dj::wav::encode(&pcm))
                        .map_err(|e| DjError::Local(e.to_string()))?;
                }
                let mut cmd = tokio::process::Command::new(mpv);
                listen_core::platform::no_window(cmd.as_std_mut());
                let _ = cmd
                    .args(["--no-config", "--no-video", "--really-quiet", "--audio-client-name=Listen AI DJ"])
                    .arg(&path)
                    .status()
                    .await;
                Ok(())
            },
            Message::DjPreviewDone,
        )
    }

    pub(super) fn dj_preview_done(&mut self, result: Result<(), DjError>) {
        self.dj.previewing = false;
        self.dj.status = Some(match result {
            Ok(()) => {
                // Speech works, so the quota isn't used up (anymore).
                if self.dj.quota.tts_exhausted {
                    self.dj.quota.clear_exhausted();
                    self.save_quota();
                }
                format!("{} works.", self.dj_persona().name)
            }
            Err(e) => {
                // Nothing was spoken (a cached sample doesn't fail).
                self.dj.quota.voiced = self.dj.quota.voiced.saturating_sub(1);
                if matches!(e, DjError::Quota { daily: true, .. }) {
                    self.dj.quota.mark_exhausted(quota::unix_now());
                }
                self.save_quota();
                format!("Didn't work: {e}")
            }
        });
    }

    /// "8 spoken breaks today" for the settings.
    pub fn dj_quota_line(&self) -> String {
        let q = &self.dj.quota;
        let today = quota::pacific_day(SystemTime::now());
        let used = if q.day == today { q.voiced } else { 0 };
        if q.day == today && q.tts_exhausted && !q.can_voice(quota::unix_now()) {
            return "Google reported the speech quota as used up — lines show as text; trying again within the hour."
                .into();
        }
        match used {
            1 => "1 spoken break today.".into(),
            n => format!("{n} spoken breaks today."),
        }
    }
}

/// Seconds before the song's end the voice starts: over the outro it ends with the song; across the
/// change a bit under half of it falls before the end.
fn lead_secs(mode: BreakMode, clip_secs: f32) -> f32 {
    match mode {
        BreakMode::Outro => clip_secs + 0.3,
        BreakMode::Across => (clip_secs * 0.45).clamp(2.5, (clip_secs - 2.0).max(2.5)),
        BreakMode::Between | BreakMode::Intro => 0.0,
    }
}

/// Library songs around the seed, the listener's picks and the current song, plus a few from the listening
/// history (heavy rotation and forgotten favourites that fit the current song best), minus anything played
/// this session or queued (by version key); one version per song (radio edits preferred), shuffled.
#[allow(clippy::too_many_arguments)]
async fn candidates(
    source: std::sync::Arc<dyn listen_source::MusicSource>,
    seed: &Song,
    current: &Song,
    picks: &[Song],
    from_history: (Vec<Song>, Vec<Song>),
    history_slots: usize,
    exclude: &HashSet<String>,
    lookup: &super::flow::FlowLookup,
    flow_ctx: &listen_mix::score::FlowCtx,
) -> (Vec<Song>, Vec<Song>) {
    let from_current = async {
        if current.id == seed.id {
            Vec::new()
        } else {
            source.similar_songs(current, 10).await.unwrap_or_default()
        }
    };
    // Mostly the seed's neighbours, some of the current song's for flow, a few random ones; the listener's
    // two latest picks pull the pool their way.
    let from_picks = async {
        let mut out = Vec::new();
        for pick in picks.iter().rev().take(2) {
            out.extend(source.similar_songs(pick, 8).await.unwrap_or_default());
        }
        out
    };
    let (a, b, c, d) = tokio::join!(
        source.similar_songs(seed, 30),
        from_current,
        source.random_songs(RANDOM_SLOTS + 2, None),
        from_picks
    );
    let seed_similar = a.unwrap_or_default();
    let current_key = song_key(current);
    let usable = |s: &Song| {
        let key = song_key(s);
        !exclude.contains(&key) && key != current_key
    };
    // Picks' neighbours first so they survive the cut, then the seed's.
    let similar: Vec<Song> =
        d.into_iter().chain(seed_similar.iter().cloned()).chain(b).filter(usable).collect();
    let mut pool = dedupe_versions(similar);
    // With analysis: keep the similar songs that also flow from the current
    // one (rank fusion of the source's order and tempo/key/energy fit).
    if let Some(here) = lookup(current) {
        let annotated: Vec<(Song, Option<listen_core::analysis::FlowFeatures>)> =
            pool.iter().map(|s| (s.clone(), lookup(s))).collect();
        let flow = listen_mix::score::rank((current, Some(&here)), &annotated, flow_ctx);
        let mut fused: Vec<(usize, usize)> = flow.iter().enumerate().map(|(r, &i)| (i + r, i)).collect();
        fused.sort();
        pool = fused.into_iter().map(|(_, i)| annotated[i].0.clone()).collect();
    }
    // From the history: the heavy-rotation and forgotten songs that flow best from the current one.
    let fitting = |songs: Vec<Song>| -> Vec<Song> {
        let songs = dedupe_versions(songs.into_iter().filter(usable).collect());
        match lookup(current) {
            Some(here) => {
                let annotated: Vec<(Song, Option<listen_core::analysis::FlowFeatures>)> =
                    songs.iter().map(|s| (s.clone(), lookup(s))).collect();
                listen_mix::score::rank((current, Some(&here)), &annotated, flow_ctx)
                    .into_iter()
                    .map(|i| annotated[i].0.clone())
                    .collect()
            }
            None => songs,
        }
    };
    let history =
        listen_dj::familiarity::mix_buckets(fitting(from_history.0), fitting(from_history.1), history_slots);
    let history_keys: HashSet<String> = history.iter().map(song_key).collect();
    pool.retain(|s| !history_keys.contains(&song_key(s)));
    pool.truncate(POOL - RANDOM_SLOTS - history.len());
    pool.extend(history);
    let mut keys: HashSet<String> = pool.iter().map(song_key).collect();
    let random = dedupe_versions(c.unwrap_or_default().into_iter().filter(usable).collect());
    pool.extend(random.into_iter().filter(|s| keys.insert(song_key(s))).take(POOL - pool.len()));
    pool.shuffle(&mut rand::rng());
    (pool, seed_similar)
}

/// The AI DJ's picks (with their reasons) in [`listen_mix::order_picks`] order after `anchor`.
fn flow_ordered(
    anchor: &Song,
    songs: Vec<Song>,
    whys: Vec<listen_core::queue::Why>,
    keep_first: bool,
    lookup: &super::flow::FlowLookup,
    flow_ctx: &listen_mix::score::FlowCtx,
) -> (Vec<Song>, Vec<listen_core::queue::Why>) {
    // Songs and reasons are queued as pairs (`dj_planned` zips them): order the pairs.
    let pairs: Vec<(Song, listen_core::queue::Why)> = songs.into_iter().zip(whys).collect();
    if pairs.len() < 2 {
        return pairs.into_iter().unzip();
    }
    let annotated: Vec<(Song, Option<listen_core::analysis::FlowFeatures>)> =
        pairs.iter().map(|(s, _)| (s.clone(), lookup(s))).collect();
    let here = lookup(anchor);
    let order = listen_mix::order_picks((anchor, here.as_ref()), &annotated, keep_first, flow_ctx);
    if order.iter().enumerate().any(|(k, &i)| k != i) {
        tracing::info!(
            "AI DJ: picks ordered for flow: {}",
            order.iter().map(|&i| pairs[i].0.title.as_str()).collect::<Vec<_>>().join(" → ")
        );
    }
    let mut pairs: Vec<Option<(Song, listen_core::queue::Why)>> = pairs.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| pairs.get_mut(i).and_then(Option::take)).unzip()
}

async fn speak(
    gemini: &Gemini,
    model: &str,
    persona: &Persona,
    turns: &[Turn],
    gain_db: f32,
    say: &[(&str, &str)],
) -> Result<listen_dj::wav::Pcm, DjError> {
    let (wav, _) = match gemini.speak(model, persona, turns, say).await {
        // A per-minute limit: wait as told (briefly) and try once more.
        Err(DjError::Quota { daily: false, retry_after }) => {
            tokio::time::sleep(retry_after.unwrap_or(Duration::from_secs(20)).min(Duration::from_secs(40)))
                .await;
            gemini.speak(model, persona, turns, say).await?
        }
        other => other?,
    };
    let pcm = listen_dj::wav::decode(&wav).map_err(DjError::Api)?;
    Ok(listen_dj::wav::prepare(pcm, VOICE_DBFS, gain_db, 0.35))
}

/// What the voice preview says: the host's sample, and the co-host's reply.
fn sample_turns(persona: &Persona) -> Vec<Turn> {
    let mut turns = vec![Turn {
        speaker: persona.host.into(),
        text: crate::i18n::tr(persona.sample).into(),
        style: String::new(),
    }];
    if let Some(co) = &persona.cohost {
        turns.push(Turn {
            speaker: co.name.into(),
            text: crate::i18n::tr(co.sample).into(),
            style: String::new(),
        });
    }
    turns
}

fn save_clip(dir: &std::path::Path, pcm: &listen_dj::wav::Pcm) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let path = dir.join(format!("break-{stamp}.wav"));
    std::fs::write(&path, listen_dj::wav::encode(pcm)).map_err(|e| e.to_string())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_only_on_the_last_song_when_idle() {
        assert_eq!(plan_blocker(true, false, 0, false), None);
        assert_eq!(plan_blocker(false, false, 0, false), Some(Blocker::Off));
        assert_eq!(plan_blocker(true, true, 0, false), Some(Blocker::AlreadyPlanning));
        assert_eq!(plan_blocker(true, false, 2, false), Some(Blocker::SongsQueued));
        assert_eq!(plan_blocker(true, false, 0, true), Some(Blocker::BackingOff));
    }

    /// "AI shuffle stops after the first batch" (Windows, 2026-10-28): a set that played past its last
    /// song must leave nothing "still queued", or the DJ never plans the next set (before 0.42.0 a queue
    /// that ran past its end counted all its songs as upcoming).
    #[test]
    fn a_set_that_played_past_its_end_lets_the_dj_plan_the_next() {
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ..crate::Args::default() });
        s.demo = false; // the AI DJ is never on in demo mode
        s.config.settings.ai_dj.enabled = true;
        s.dj.key = Some("test".into());
        let songs = crate::demo::album_songs(0);
        s.queue.set(songs.clone(), songs.len() - 1);
        assert!(s.queue.advance().is_none(), "mpv moved past the last song");
        assert_eq!(s.queue.upcoming(), 0);
        assert_eq!(s.dj_plan_blocker(0), None, "nothing blocks the next set");
        // And the same when the last song ended without the queue moving on.
        s.queue.set(songs.clone(), songs.len() - 1);
        let _ =
            s.update(Message::Deck(0, crate::playback::PlayerMsg::Event(listen_player::PlayerEvent::Ended)));
        assert_eq!(s.dj_plan_blocker(0), None);
    }

    #[test]
    fn a_plan_that_never_returns_is_given_up() {
        let now = Instant::now();
        let long_ago = now.checked_sub(BUSY_LIMIT + Duration::from_secs(1));
        assert!(busy_expired(true, long_ago, now));
        assert!(!busy_expired(false, long_ago, now));
        assert!(!busy_expired(true, Some(now), now));
        assert!(!busy_expired(true, None, now));
    }

    fn answer(clip: Option<PathBuf>) -> Planned {
        Planned {
            songs: vec![],
            mood: String::new(),
            line: String::new(),
            clip,
            clip_secs: 3.0,
            seed_context: vec![],
            mode: BreakMode::Between,
            tts_error: None,
            pool: vec![],
            whys: vec![],
        }
    }

    /// Gemini was not even asked: the message must not blame it.
    #[test]
    fn a_library_without_songs_for_the_dj_is_not_reported_as_a_gemini_error() {
        use crate::app::test_server::{connected, notices, run, song};
        let (mut s, _) = connected(&[]);
        s.paths = None; // the count of today's breaks is not saved
        s.config.settings.ai_dj.enabled = true;
        s.dj.key = Some("test".into());
        s.queue.set(vec![song("a")], 0);
        let plan = s.dj_plan_past(0);
        run(&mut s, plan);
        assert_eq!(
            notices(&s),
            ["AI DJ unavailable (no songs to choose from); similar songs fill in for now."]
        );
    }

    /// The DJ keeps quiet at the end of the song the sleep timer pauses after.
    #[test]
    fn no_break_airs_before_the_pause_of_the_sleep_timer() {
        use crate::app::sleep_timer::SleepMsg;
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ..crate::Args::default() });
        s.demo = false; // the AI DJ is never on in demo mode
        s.config.settings.ai_dj.enabled = true;
        s.decks.set(0, Some(listen_player::Player::inert()));
        s.queue.set(crate::demo::album_songs(0), 0);
        s.dj.brk = Break::Armed {
            before_uid: s.queue.peek_next().unwrap().uid,
            clip: Some("break.wav".into()),
            line: "Next up.".into(),
            mode: BreakMode::Between,
            clip_secs: 3.0,
        };
        assert!(matches!(s.next_slot(), Some(Slot::Clip(_))));
        let _ = s.on_sleep(SleepMsg::EndOfSong);
        assert!(!s.dj.clip_in_slot, "mpv is given the song instead");
        assert!(matches!(s.next_slot(), Some(Slot::Song(_))));
        // The timer is off again: so is the DJ's silence.
        let _ = s.on_sleep(SleepMsg::Cancel);
        assert!(s.dj.clip_in_slot);
    }

    /// "N spoken breaks today" counts what was spoken, not what was asked for.
    #[test]
    fn only_a_set_that_came_with_speech_counts_as_a_spoken_break() {
        let songs = crate::demo::album_songs(0);
        let refused = || DjError::Quota { daily: true, retry_after: None };
        for (result, spoken) in [
            (Err(DjError::Network("no route".into())), 0),
            (Err(refused()), 0),
            (Ok(answer(None)), 0),
            (Ok(Planned { tts_error: Some(refused()), ..answer(None) }), 0),
            (Ok(answer(Some("spoken.wav".into()))), 1),
        ] {
            let (mut s, _) = Listen::boot(&crate::Args { demo: true, ..crate::Args::default() });
            s.demo = false; // the AI DJ is never on in demo mode
            s.config.settings.ai_dj.enabled = true;
            s.dj.key = Some("test".into());
            let fake =
                crate::app::substitute::tests::Fake::new(listen_core::model::SourceKind::Subsonic, vec![]);
            s.sources.insert(songs[0].server_id.clone(), std::sync::Arc::new(fake));
            s.queue.set(vec![songs[0].clone()], 0);
            assert!(s.dj_voice_next(), "this set asks for speech");
            let _ = s.dj_plan_past(0);
            assert!(s.dj.busy, "the set is asked for");
            let what = format!("{result:?}");
            let _ = s.dj_planned(s.dj.generation, result);
            assert_eq!((s.dj.quota.planned, s.dj.quota.voiced), (1, spoken), "{what}");
        }
    }

    #[test]
    fn a_failed_voice_preview_is_no_spoken_break() {
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ..crate::Args::default() });
        let dir = std::env::temp_dir().join(format!("listen-dj-preview-{}", std::process::id()));
        s.paths = Some(listen_core::config::Paths {
            config_dir: dir.join("config"),
            cache_dir: dir.join("cache"),
            data_dir: dir.join("data"),
        });
        s.dj.key = Some("test".into());
        let _ = s.dj_preview();
        assert!(s.dj.previewing);
        s.dj_preview_done(Err(DjError::Auth));
        let line = s.dj_quota_line();
        let _ = std::fs::remove_dir_all(dir);
        assert_eq!(line, "0 spoken breaks today.");
    }

    /// Album Play: the set arrives as whole albums (expanded inside the plan), so the DJ's break airs
    /// before track 1 of the first album; inside an album nothing is mixed, between albums it may be.
    #[test]
    fn album_play_talk_lands_before_track_one_and_albums_play_unmixed_inside() {
        use listen_core::history::Picker;
        use listen_core::queue::{Why, WhyCode};
        let (mut s, _) = Listen::boot(&crate::Args { demo: true, ..crate::Args::default() });
        s.config.settings.ai_dj.enabled = true;
        s.config.settings.auto_dj.enabled = false;
        let _ = s.set_album_play(true);
        s.queue.set(crate::demo::album_songs(0), crate::demo::album_songs(0).len() - 1);
        // The DJ picked track 2 of the second album; the plan expanded it to the album.
        let album = crate::demo::album_songs(1);
        let note = Why::new(Picker::AiDj, WhyCode::AiDj { note: "for you".into() });
        let picks = vec![(album[1].clone(), note)];
        let albums: std::collections::HashMap<String, listen_core::model::Album> = crate::demo::albums()
            .into_iter()
            .map(|a| (listen_core::album_play::album_key_of(&a), a))
            .collect();
        let expanded = listen_core::album_play::expand(picks, &albums, &s.albums_played(&[]), false);
        let (songs, whys): (Vec<Song>, Vec<Why>) = expanded.into_iter().unzip();
        let planned = Planned {
            songs,
            mood: "calm".into(),
            line: "Here is a whole album.".into(),
            clip: None,
            clip_secs: 0.0,
            seed_context: vec![],
            mode: BreakMode::Between,
            tts_error: None,
            pool: vec![],
            whys,
        };
        let _ = s.dj_planned(s.dj.generation, Ok(planned));
        let first = s.queue.iter().find(|i| i.song.id == album[0].id).expect("track 1 is queued");
        assert_eq!(
            s.dj_break_before(),
            Some(first.uid),
            "the break airs before track 1, not before the pick"
        );
        assert!(first.ai, "the album the AI DJ picked counts as the AI DJ's");
        // No DJ mix inside the album; the step from the last album into it may mix.
        let mixing = listen_core::settings::Mixing { enabled: true, ..Default::default() };
        let items: Vec<_> = s.queue.iter().cloned().collect();
        let start = crate::demo::album_songs(0).len();
        for w in items[start..].windows(2) {
            assert!(
                !listen_mix::plan::mix_eligible(&w[0], &w[1], true, false, &mixing),
                "{} → {}",
                w[0].song.id,
                w[1].song.id
            );
        }
        assert!(listen_mix::plan::mix_eligible(&items[start - 1], &items[start], true, false, &mixing));
    }
}
