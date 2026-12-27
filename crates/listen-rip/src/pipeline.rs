//! One disc, start to finish; the app sends [`Command`]s and receives [`Update`]s.
//!
//! 1. Rip (whipper) while MusicBrainz is asked; the best match is taken after `picker_timeout`
//!    unless the user picks another first. A disc MusicBrainz doesn't know is named from gnudb
//!    (when an e-mail address is set), else from CD-Text, else "Unknown Album (…)".
//! 2. Eject.
//! 3. In the work folder: FLAC -8 (MD5 checked), tags, cover, ReplayGain, file names, rip log.
//! 4. Unreadable tracks: ask whether to publish or discard.
//! 5. Publish to the destination, waiting for it if it isn't mounted.

use crate::cover;
use crate::drive::DriveInfo;
use crate::flac;
use crate::gnudb;
use crate::layout;
use crate::musicbrainz::{self, Found, Release};
use crate::publish;
use crate::ripper::{RipError, RipEvent, RipOutcome, RipRequest, Ripper};
use crate::tags::{AlbumMeta, MetaSource, TrackMeta};
use crate::toc::Toc;
use crate::whipper::{self, ArSummary};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

#[derive(Debug, Clone)]
pub struct JobConfig {
    pub drive: DriveInfo,
    pub toc: Toc,
    pub offset: i32,
    pub destination: PathBuf,
    /// Local scratch folder for this job (removed when done).
    pub work_dir: PathBuf,
    /// Listen's logs dir (whipper's output is kept there).
    pub log_dir: PathBuf,
    pub replay_gain: bool,
    pub eject: bool,
    pub picker_timeout: Duration,
    /// Name suffix for unknown albums, e.g. "2026-10-01 14.32".
    pub stamp: String,
    /// Where the metadata comes from.
    pub lookup: Lookup,
    /// Contact address gnudb asks for; empty = gnudb is never asked.
    pub gnudb_email: String,
    /// Retry interval while the destination isn't available.
    pub destination_retry: Duration,
}

#[derive(Debug, Clone)]
pub enum Lookup {
    /// MusicBrainz, Cover Art Archive, iTunes.
    Online,
    /// Nothing (CD-Text or "Unknown").
    Offline,
    /// Already known (tests): these releases, this cover. `exact` = the disc ID
    /// matched; `false` makes them fuzzy TOC candidates that have to fit. `gnudb` answers what
    /// the gnudb lookup asks (gnudb, and the stores that confirm colliding entries) when
    /// MusicBrainz has nothing (and an address is set); `None`: gnudb has nothing.
    Given { releases: Vec<Release>, cover: Option<Vec<u8>>, exact: bool, gnudb: Option<Box<gnudb::Recorded>> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    Ripping,
    Tagging,
    /// Tracks couldn't be read: publish anyway or discard?
    NeedsDecision(String),
    Publishing,
    /// The destination isn't ready (reason); retried.
    WaitingForDestination(String),
    Done,
    Failed(String),
    Cancelled,
}

impl Stage {
    pub fn finished(&self) -> bool {
        matches!(self, Stage::Done | Stage::Failed(_) | Stage::Cancelled)
    }
}

/// A release in the picker.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub title: String,
    pub artist: String,
    pub details: String,
    pub id: String,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub artist: String,
    pub album: String,
    pub folder: PathBuf,
    pub accuraterip: ArSummary,
    pub source: MetaSource,
    pub disc_id: String,
    pub submit_url: String,
    pub warnings: Vec<String>,
    /// AccurateRip answered, even if only that it doesn't know the disc.
    pub accuraterip_reached: bool,
    /// MusicBrainz could not be asked: the disc may well be there.
    pub lookup_failed: bool,
}

impl Report {
    /// "AccurateRip: 12/12 tracks verified" (+ what didn't match).
    pub fn accuraterip_line(&self) -> String {
        let a = self.accuraterip;
        if !self.accuraterip_reached && a.verified == 0 && a.mismatched == 0 {
            return "Could not reach AccurateRip".into();
        }
        let mut s = format!("AccurateRip: {}/{} tracks verified", a.verified, a.tracks);
        if a.mismatched > 0 {
            s.push_str(&format!(", {} mismatch", a.mismatched));
        }
        if a.not_in_db > 0 {
            s.push_str(&format!(", {} not in the AccurateRip database", a.not_in_db));
        }
        s
    }
}

#[derive(Debug, Clone)]
pub enum Update {
    Stage(Stage),
    /// Whipper's current step ("Reading track 3 of 12").
    Activity(String),
    Progress {
        track: u32,
        total: u32,
        percent: u32,
    },
    /// Several releases match: the picker (best one first, `chosen` selected).
    Candidates {
        candidates: Vec<Candidate>,
        chosen: usize,
        timeout: Duration,
    },
    /// What the disc is (known after the lookup / choice).
    Identified {
        artist: String,
        album: String,
        source: MetaSource,
    },
    Cover(Vec<u8>),
    Warning(String),
    /// The drive is free (ripped and ejected): the next disc can start.
    DriveFree,
    Finished(Box<Report>),
    /// The track titles (TOC track number, title), sent with every [`Update::Identified`] that has them.
    Tracks(Vec<(u32, String)>),
    /// The disc is read: each track's log entry (AccurateRip, skipped) and the tracks without a file.
    Read {
        tracks: Vec<whipper::TrackLog>,
        unread: Vec<u32>,
    },
    /// A warning from the ripper itself (whipper's, a re-read), for the rip window's log.
    Log(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Use candidate `n` (index in the picker list).
    Choose(usize),
    Cancel,
    /// The disc left the drive.
    DiscRemoved,
    PublishAnyway,
    Discard,
    RetryPublish,
}

struct Job {
    cfg: JobConfig,
    tx: mpsc::UnboundedSender<Update>,
    rx: mpsc::UnboundedReceiver<Command>,
    /// Releases in picker order (best first).
    releases: Vec<Release>,
    chosen: usize,
    user_chose: bool,
    deadline: Option<Instant>,
    warnings: Vec<String>,
    /// MusicBrainz could not be asked.
    lookup_failed: bool,
}

impl Job {
    fn send(&self, u: Update) {
        let _ = self.tx.send(u);
    }
    fn stage(&self, s: Stage) {
        tracing::info!("rip {}: {s:?}", self.cfg.toc.musicbrainz_id());
        self.send(Update::Stage(s));
    }
    fn warn(&mut self, w: String) {
        tracing::warn!("rip: {w}");
        self.send(Update::Warning(w.clone()));
        self.warnings.push(w);
    }
    fn lookup_failed(&mut self, w: String) {
        self.lookup_failed = true;
        self.warn(w);
    }

    /// What the lookup found. A disc MusicBrainz doesn't know by its disc ID is
    /// only identified by a release whose every track length fits: its fuzzy TOC
    /// search answers with albums that are merely as long overall, and tagging a
    /// CD from one of those files it under a wrong album.
    fn set_releases(&mut self, found: Found) {
        let Found { mut releases, exact } = found;
        if !exact {
            let disc_id = self.cfg.toc.musicbrainz_id();
            let wrong: Vec<String> = releases
                .iter()
                .filter(|r| !r.fits_toc(&disc_id, &self.cfg.toc))
                .map(|r| format!("{} – {}", r.artist(), r.title))
                .collect();
            releases.retain(|r| r.fits_toc(&disc_id, &self.cfg.toc));
            if !wrong.is_empty() {
                self.warn(format!(
                    "MusicBrainz doesn't know this disc; {} only matches its total length, not its tracks, and was not used",
                    wrong.join(", ")
                ));
            }
        }
        let order = musicbrainz::rank(&releases, &self.cfg.toc);
        self.releases = order.into_iter().map(|i| releases[i].clone()).collect();
        self.chosen = 0;
        let fuzzy = (!exact)
            .then(|| self.releases.first().map(|r| format!("{} – {}", r.artist(), r.title)))
            .flatten();
        if let Some(name) = fuzzy {
            self.warn(format!(
                "MusicBrainz doesn't know this disc exactly; {name} matches every track length and was used"
            ));
        }
        match self.releases.len() {
            0 => {}
            1 => self.identify_release(),
            _ => {
                self.deadline = Some(Instant::now() + self.cfg.picker_timeout);
                self.send(Update::Candidates {
                    candidates: self
                        .releases
                        .iter()
                        .map(|r| Candidate {
                            title: r.title.clone(),
                            artist: r.artist(),
                            details: r.details(),
                            id: r.id.clone(),
                        })
                        .collect(),
                    chosen: 0,
                    timeout: self.cfg.picker_timeout,
                });
                self.identify_release();
            }
        }
    }

    fn identify_release(&self) {
        if let Some(r) = self.releases.get(self.chosen) {
            self.send(Update::Identified {
                artist: r.artist(),
                album: r.title.clone(),
                source: MetaSource::MusicBrainz,
            });
            let (disc_id, count) = (self.cfg.toc.musicbrainz_id(), self.cfg.toc.audio_count());
            let medium = r.medium_for(&disc_id, count).unwrap_or(0);
            self.send(titles(&AlbumMeta::from_release(r, medium, &self.cfg.toc)));
        }
    }

    /// Applies a command that can arrive at any time; returns a reason to stop.
    fn command(&mut self, c: Command) -> Option<Stage> {
        match c {
            Command::Choose(n) if n < self.releases.len() => {
                self.chosen = n;
                self.user_chose = true;
                self.identify_release();
                None
            }
            Command::Cancel | Command::Discard => Some(Stage::Cancelled),
            Command::DiscRemoved => Some(Stage::Failed("the disc was removed".into())),
            _ => None,
        }
    }
}

/// Runs one job to the end. Local files are cleaned up; nothing on the destination is removed.
pub async fn run(
    cfg: JobConfig,
    ripper: Ripper,
    http: reqwest::Client,
    tx: mpsc::UnboundedSender<Update>,
    rx: mpsc::UnboundedReceiver<Command>,
) {
    let work = cfg.work_dir.clone();
    let mut job = Job {
        cfg,
        tx,
        rx,
        releases: Vec::new(),
        chosen: 0,
        user_chose: false,
        deadline: None,
        warnings: Vec::new(),
        lookup_failed: false,
    };
    let end = run_job(&mut job, &ripper, &http).await;
    let keep_local = matches!(&end, Stage::Failed(r) if r.starts_with("publishing"));
    if !keep_local {
        // The local scratch folder only (never the destination).
        let _ = std::fs::remove_dir_all(&work);
    }
    job.stage(end);
}

async fn run_job(job: &mut Job, ripper: &Ripper, http: &reqwest::Client) -> Stage {
    let cfg = job.cfg.clone();
    let disc_id = cfg.toc.musicbrainz_id();
    let rip_dir = cfg.work_dir.join("whipper");
    if let Err(e) = std::fs::create_dir_all(&rip_dir) {
        return Stage::Failed(format!("{}: {e}", rip_dir.display()));
    }
    job.stage(Stage::Ripping);

    // Lookup in parallel with the rip.
    let lookup = {
        let (http, toc, mode) = (http.clone(), cfg.toc.clone(), cfg.lookup.clone());
        tokio::spawn(async move {
            match mode {
                Lookup::Online => musicbrainz::lookup(&http, &toc).await.map_err(|e| e.to_string()),
                Lookup::Offline => Ok(Found::default()),
                Lookup::Given { releases, exact, .. } => Ok(Found { releases, exact }),
            }
        })
    };
    let mut lookup = Some(lookup);
    // gnudb, started as soon as MusicBrainz turns out not to know the disc (often while the disc
    // is still being read). `None`: not started yet; `Some(None)`: not asked (no address, offline).
    let mut gnudb_task: Option<Option<GnudbTask>> = None;

    let stamp = time_stamp_for_log();
    let req = RipRequest {
        device: cfg.drive.device.clone(),
        offset: cfg.offset,
        out_dir: rip_dir.clone(),
        output_log: cfg.log_dir.join(format!("rip-{stamp}-{}.log", disc_id.trim_end_matches('-'))),
        toc: cfg.toc.clone(),
    };
    let (ev_tx, mut events) = mpsc::unbounded_channel();
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let rip = ripper.rip(&req, &ev_tx, cancel_rx);
    tokio::pin!(rip);
    let mut stop: Option<Stage> = None;
    let mut track = (0, cfg.toc.audio_count() as u32);
    let outcome: Result<RipOutcome, RipError> = loop {
        tokio::select! {
            r = &mut rip => break r,
            Some(ev) = events.recv() => match ev {
                RipEvent::Stage(s) => job.send(Update::Activity(s)),
                RipEvent::Track { number, total } => {
                    track = (number, total);
                    job.send(Update::Progress { track: number, total, percent: 0 });
                }
                RipEvent::Percent(p) => job.send(Update::Progress { track: track.0, total: track.1, percent: p }),
                RipEvent::Warning(w) => {
                    tracing::info!("whipper: {w}");
                    job.send(Update::Log(w));
                }
            },
            Ok(found) = async { lookup.as_mut().expect("guarded").await }, if lookup.is_some() => {
                lookup = None;
                match found {
                    Ok(rs) => job.set_releases(rs),
                    Err(e) => job.lookup_failed(format!("MusicBrainz lookup failed: {e}")),
                }
                if job.releases.is_empty() {
                    gnudb_task = Some(start_gnudb(&cfg, http));
                }
            }
            Some(c) = job.rx.recv() => {
                if let Some(s) = job.command(c) {
                    stop = Some(s);
                    let _ = cancel_tx.send(true);
                }
            }
        }
    };
    // A Cancel or a removed disc wins even when the rip finished in the same moment: the user said
    // stop, so nothing may be tagged or published.
    if let Some(s) = stop {
        return s;
    }
    let outcome = match outcome {
        Ok(o) => o,
        Err(RipError::Cancelled) => return Stage::Cancelled,
        Err(e) => return Stage::Failed(e.to_string()),
    };
    job.send(Update::Read {
        tracks: outcome.log.tracks.clone(),
        unread: cfg
            .toc
            .audio_tracks()
            .map(|t| u32::from(t.number))
            .filter(|n| !outcome.files.iter().any(|(f, _)| f == n))
            .collect(),
    });
    if outcome.files.is_empty() {
        return Stage::Failed("whipper produced no files".into());
    }
    if cfg.eject
        && let Err(e) = crate::drive::eject(&cfg.drive.device).await
    {
        job.warn(format!("couldn't eject: {e}"));
    }
    job.send(Update::DriveFree);

    // The lookup (if still running) and the picker's deadline.
    if let Some(l) = lookup.take() {
        match tokio::time::timeout(Duration::from_secs(45), l).await {
            Ok(Ok(Ok(rs))) => job.set_releases(rs),
            Ok(Ok(Err(e))) => job.lookup_failed(format!("MusicBrainz lookup failed: {e}")),
            _ => job.lookup_failed("MusicBrainz didn't answer in time".into()),
        }
        if job.releases.is_empty() && gnudb_task.is_none() {
            gnudb_task = Some(start_gnudb(&cfg, http));
        }
    }
    while let Some(deadline) = job.deadline.filter(|d| !job.user_chose && Instant::now() < *d) {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline.into()) => break,
            Some(c) = job.rx.recv() => if let Some(s) = job.command(c) { return s },
        }
    }
    job.deadline = None;

    job.stage(Stage::Tagging);
    let meta = match job.releases.get(job.chosen) {
        Some(r) => {
            let medium = r.medium_for(&disc_id, cfg.toc.audio_count()).unwrap_or(0);
            AlbumMeta::from_release(r, medium, &cfg.toc)
        }
        None => {
            let gnudb = match gnudb_task.take().unwrap_or_else(|| start_gnudb(&cfg, http)) {
                Some(mut t) => (&mut t.0).await.ok().flatten(),
                None => None,
            };
            if let Some(entry) = gnudb {
                AlbumMeta::from_gnudb(&entry, &cfg.toc, &cfg.stamp)
            } else {
                let text = outcome
                    .toc_file
                    .as_ref()
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .map(|t| whipper::parse_toc_cdtext(&t))
                    .unwrap_or_default();
                if text.is_empty() {
                    AlbumMeta::unknown(&cfg.toc, &cfg.stamp)
                } else {
                    AlbumMeta::from_cdtext(&text, &cfg.toc, &cfg.stamp)
                }
            }
        }
    };
    job.send(Update::Identified {
        artist: meta.album_artist.clone(),
        album: meta.album.clone(),
        source: meta.source,
    });
    job.send(titles(&meta));
    if meta.needs_fix && !job.lookup_failed {
        job.warn(format!(
            "MusicBrainz doesn't know this disc — tagged from {}",
            match meta.source {
                MetaSource::Gnudb => "gnudb",
                MetaSource::CdText => "CD-Text",
                _ => "nothing (Unknown Album)",
            }
        ));
    }

    let album_dir = cfg.work_dir.join("album");
    match tag_album(job, &meta, &outcome, &album_dir, http).await {
        Ok(()) => {}
        Err(e) => return Stage::Failed(e),
    }
    if let Ok(c) = job.rx.try_recv()
        && let Some(s) = job.command(c)
    {
        return s;
    }

    let ar = outcome.log.summary();
    let missing: Vec<u32> =
        (1..=cfg.toc.audio_count() as u32).filter(|n| !outcome.files.iter().any(|(f, _)| f == n)).collect();
    if ar.skipped > 0 || !missing.is_empty() {
        let what =
            format!("{} track(s) couldn't be read: {:?}", missing.len().max(ar.skipped as usize), missing);
        job.stage(Stage::NeedsDecision(what));
        loop {
            match job.rx.recv().await {
                Some(Command::PublishAnyway) => break,
                Some(Command::Discard) | Some(Command::Cancel) | None => return Stage::Cancelled,
                Some(_) => {}
            }
        }
    }

    // Publish, waiting for the destination if needed.
    let need = publish::folder_size(&album_dir);
    let rel = layout::album_dir(&meta);
    loop {
        let dest = cfg.destination.clone();
        let checked = tokio::task::spawn_blocking(move || publish::check(&dest, need)).await;
        match checked {
            Ok(Ok(())) => break,
            Ok(Err(e)) => {
                job.stage(Stage::WaitingForDestination(e.to_string()));
                tokio::select! {
                    _ = tokio::time::sleep(cfg.destination_retry) => {}
                    c = job.rx.recv() => match c {
                        Some(Command::Discard) | Some(Command::Cancel) | None => return Stage::Cancelled,
                        _ => {}
                    },
                }
            }
            Err(e) => return Stage::Failed(e.to_string()),
        }
    }
    job.stage(Stage::Publishing);
    let (dest, staging, rel2, tag) = (
        cfg.destination.clone(),
        album_dir.clone(),
        rel.clone(),
        format!("{}-{stamp}", disc_id.trim_end_matches('-')),
    );
    let folder =
        match tokio::task::spawn_blocking(move || publish::publish(&staging, &dest, &rel2, &tag)).await {
            Ok(Ok(f)) => f,
            Ok(Err(e)) => return Stage::Failed(format!("publishing: {e}")),
            Err(e) => return Stage::Failed(format!("publishing: {e}")),
        };
    if folder != cfg.destination.join(&rel) {
        let w = format!("{} already existed; this rip is in {}", rel.display(), folder.display());
        job.warn(w);
    }
    if ar.mismatched > 0 {
        job.warn(format!("AccurateRip: {} track(s) didn't match (files kept)", ar.mismatched));
    }
    let report = Report {
        artist: meta.album_artist.clone(),
        album: meta.album.clone(),
        folder,
        accuraterip: ar,
        source: meta.source,
        disc_id,
        submit_url: cfg.toc.submit_url(),
        warnings: job.warnings.clone(),
        accuraterip_reached: outcome.log.reached(),
        lookup_failed: job.lookup_failed,
    };
    job.send(Update::Finished(Box::new(report)));
    Stage::Done
}

/// A running gnudb lookup; dropped (a cancelled job), it stops.
struct GnudbTask(tokio::task::JoinHandle<Option<gnudb::Entry>>);

impl Drop for GnudbTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// gnudb's own 30 s plus [`gnudb::NAME_WAIT`] for the store that names a single entry.
const GNUDB_WAIT: Duration = Duration::from_secs(30).saturating_add(gnudb::NAME_WAIT);

/// Starts the gnudb lookup for a disc MusicBrainz doesn't know; `None` when no address is set or
/// the lookup is offline. The task yields `None` when gnudb has nothing usable (failures are
/// logged, the disc then falls through to CD-Text); it gives up after [`GNUDB_WAIT`].
fn start_gnudb(cfg: &JobConfig, http: &reqwest::Client) -> Option<GnudbTask> {
    if matches!(cfg.lookup, Lookup::Offline) {
        return None;
    }
    let email = cfg.gnudb_email.trim().to_string();
    if email.is_empty() {
        tracing::info!("gnudb lookup skipped: no e-mail address set (Settings → Advanced → CD ripping)");
        return None;
    }
    let (http, toc, lookup) = (http.clone(), cfg.toc.clone(), cfg.lookup.clone());
    Some(GnudbTask(tokio::spawn(async move {
        let answer = match &lookup {
            Lookup::Given { gnudb: None, .. } | Lookup::Offline => return None,
            Lookup::Given { gnudb: Some(recorded), .. } => {
                tokio::time::timeout(GNUDB_WAIT, gnudb::resolve(&**recorded, &toc)).await
            }
            Lookup::Online => tokio::time::timeout(GNUDB_WAIT, gnudb::lookup(&http, &toc, &email)).await,
        };
        match answer {
            Ok(Ok(entry)) => entry,
            Ok(Err(e)) => {
                tracing::warn!("gnudb lookup failed: {e}");
                None
            }
            Err(_) => {
                tracing::warn!("gnudb didn't answer in time");
                None
            }
        }
    })))
}

/// The track titles of `meta` for the rip window.
fn titles(meta: &AlbumMeta) -> Update {
    Update::Tracks(meta.tracks.iter().map(|t| (t.number, t.title.clone())).collect())
}

/// Level 8, tags, cover, ReplayGain and names, into `album_dir`.
async fn tag_album(
    job: &mut Job,
    meta: &AlbumMeta,
    outcome: &RipOutcome,
    album_dir: &Path,
    http: &reqwest::Client,
) -> Result<(), String> {
    std::fs::create_dir_all(album_dir).map_err(|e| e.to_string())?;
    // Cover first (so every file gets it embedded).
    let mut cover_file: Option<PathBuf> = None;
    let found = match &job.cfg.lookup {
        Lookup::Offline => None,
        Lookup::Given { cover, .. } => {
            cover.clone().map(|bytes| cover::Cover { bytes, source: "given".into() })
        }
        Lookup::Online => match job.releases.get(job.chosen) {
            Some(r) => cover::find(http, &meta.album_artist, &meta.album, Some(r)).await,
            None if matches!(meta.source, MetaSource::CdText | MetaSource::Gnudb) => {
                cover::find(http, &meta.album_artist, &meta.album, None).await
            }
            None => None,
        },
    };
    if !matches!(job.cfg.lookup, Lookup::Offline) {
        match found {
            Some(c) => {
                tracing::info!("cover from {}", c.source);
                let path = album_dir.join(c.file_name());
                std::fs::write(&path, &c.bytes).map_err(|e| e.to_string())?;
                job.send(Update::Cover(c.bytes.clone()));
                cover_file = Some(path);
            }
            None => job.warn("no cover found".into()),
        }
    }
    let mut files = Vec::new();
    let total = outcome.files.len() as u32;
    for (i, (number, src)) in outcome.files.iter().enumerate() {
        job.send(Update::Activity(format!("Tagging track {} of {total}", i + 1)));
        job.send(Update::Progress { track: i as u32 + 1, total, percent: 0 });
        flac::recompress(src).await?;
        let track = meta.tracks.iter().find(|t| t.number == *number).cloned().unwrap_or_else(|| TrackMeta {
            number: *number,
            title: if *number == 0 { "Hidden Track".into() } else { format!("Track {number:02}") },
            artist: meta.album_artist.clone(),
            ..Default::default()
        });
        flac::write_tags(src, &meta.vorbis_comments(&track)).await?;
        if let Some(c) = &cover_file {
            flac::embed_picture(src, c).await?;
        }
        let dst = album_dir.join(layout::track_file(meta, &track));
        std::fs::rename(src, &dst).map_err(|e| e.to_string())?;
        files.push(dst);
    }
    if job.cfg.replay_gain {
        job.send(Update::Activity("ReplayGain".into()));
        if let Err(e) = flac::add_replay_gain(&files).await {
            job.warn(format!("ReplayGain: {e}"));
        }
    }
    if let Some(log) = &outcome.log_file {
        let name = format!("{}.log", layout::sanitize(&meta.album));
        std::fs::copy(log, album_dir.join(name)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// "20261001-143200" (UTC) for file names.
fn time_stamp_for_log() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (y, mo, d, h, mi, s) = civil(secs);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// "2026-10-01 14.32" in local time (for "Unknown Album (…)").
pub fn local_stamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    #[cfg(unix)]
    {
        let t = secs as libc::time_t;
        // SAFETY: localtime_r writes into our zeroed struct only.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        if !unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
            return format!(
                "{:04}-{:02}-{:02} {:02}.{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min
            );
        }
    }
    let (y, mo, d, h, mi, _) = civil(secs);
    format!("{y:04}-{mo:02}-{d:02} {h:02}.{mi:02}")
}

/// Unix seconds → (year, month, day, hour, minute, second), UTC.
pub fn civil(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's days-to-civil.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, (rem / 3600) as u32, (rem % 3600 / 60) as u32, (rem % 60) as u32)
}

#[cfg(test)]
mod tests {
    #[test]
    fn civil_dates() {
        assert_eq!(super::civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(super::civil(1_790_000_000), (2026, 9, 21, 14, 13, 20));
    }
}
