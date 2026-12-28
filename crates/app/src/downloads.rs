//! Tracks kept for offline listening (Android DownloadUtil, DL-001): the best stream found is downloaded whole into
//! `pc_downloads/` of the profile, listed in `pc_downloads.json`; playback takes the file instead of the network.
//! One download at a time, in the order asked; the UI follows the queue snapshot and progress.

use crate::App;
use crate::playback::{Playable, cache_name};
use drx_catalog::model::Track;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const DIR: &str = "pc_downloads";
const INDEX: &str = "pc_downloads.json";
/// A track that takes longer than this to download is given up (and can be asked again).
const MAX_WAIT: Duration = Duration::from_secs(600);
/// Hard bounds so huge playlists or long error bodies cannot grow RAM or UI models unboundedly.
const MAX_QUEUED: usize = 1000;
const MAX_FAILED: usize = 64;
const MAX_VISIBLE_JOBS: usize = 64;
const MAX_ERROR_CHARS: usize = 160;
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const RETRY_DELAY: Duration = Duration::from_millis(200);
const ERR_TIMEOUT: &str = "слишком долго";
const ERR_INVALID_ID: &str = "недопустимый идентификатор трека";
const ERR_DELETED: &str = "файл загрузки удалён";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DownloadEntry {
    pub track: Track,
    /// The file's name in `pc_downloads/`.
    pub file: String,
    pub ext: Option<String>,
    pub bytes: u64,
    /// Unix ms.
    pub at: i64,
}

/// State of one item shown in the downloads queue UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadStatus {
    Active,
    Queued,
    Failed,
}

/// One visible job in the downloads queue (active, waiting, or failed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadJob {
    pub id: String,
    pub label: String,
    pub detail: String,
    pub status: DownloadStatus,
}

/// What the downloader does now.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DownloadProgress {
    /// Tracks waiting (the current one included, excluding failed and cancelled ones).
    pub queued: usize,
    pub current: Option<String>,
    /// 0..1 of the current track, when its size is known.
    pub fraction: f32,
    /// Done and failed in this run of the queue.
    pub done: usize,
    pub failed: usize,
    /// Failed jobs currently kept for retry.
    pub failed_count: usize,
    /// Cancelled in this run of the queue.
    pub cancelled: usize,
    /// Bounded list of active, queued, and failed jobs for the UI.
    pub jobs: Vec<DownloadJob>,
    /// Monotonic revision bumped whenever `jobs` (structure or details) changes, not on percent ticks.
    pub jobs_rev: u64,
}

#[derive(Default)]
struct CancelSignal {
    cancelled: Mutex<bool>,
    cv: Condvar,
}

impl CancelSignal {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn trigger(&self) {
        *self.cancelled.lock().expect("download cancel") = true;
        self.cv.notify_all();
    }

    fn is_cancelled(&self) -> bool {
        *self.cancelled.lock().expect("download cancel")
    }

    /// Waits up to `duration`; returns `true` if cancelled.
    fn wait_timeout(&self, duration: Duration) -> bool {
        let guard = self.cancelled.lock().expect("download cancel");
        if *guard {
            return true;
        }
        let (guard, _) = self
            .cv
            .wait_timeout_while(guard, duration, |cancelled| !*cancelled)
            .expect("download cancel");
        *guard
    }
}

struct QueuedTrack {
    token: u64,
    track: Track,
}

struct ActiveJob {
    token: u64,
    track: Track,
    label: String,
    cancel: Arc<CancelSignal>,
    cancelled: bool,
}

struct FailedJob {
    track: Track,
    label: String,
    error: String,
}

enum DownloadAttempt {
    Done,
    Cancelled,
    Failed(String),
}

/// In-memory download queue state guarded by `Inner::download_queue`.
///
/// Lock ordering: never hold `download_queue` and `download_index` at the same time.
/// Either lock may briefly take `playback.downloaded` as a leaf lock.
#[derive(Default)]
pub(crate) struct DownloadQueue {
    next_token: u64,
    running: bool,
    active: Option<ActiveJob>,
    pending: VecDeque<QueuedTrack>,
    failed: Vec<FailedJob>,
    run_done: usize,
    run_failed: usize,
    run_cancelled: usize,
    fraction: f32,
    jobs_rev: u64,
}

impl DownloadQueue {
    fn is_queued(&self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let key = canonical_id(id);
        self.active
            .as_ref()
            .is_some_and(|a| !a.cancelled && canonical_id(&a.track.id).as_ref() == key.as_ref())
            || self
                .pending
                .iter()
                .any(|q| canonical_id(&q.track.id).as_ref() == key.as_ref())
    }

    fn queued_count(&self) -> usize {
        usize::from(self.active.as_ref().is_some_and(|a| !a.cancelled)) + self.pending.len()
    }

    fn queued_keys(&self) -> HashSet<String> {
        self.active
            .iter()
            .filter(|a| !a.cancelled)
            .map(|a| canonical_id(&a.track.id).into_owned())
            .chain(
                self.pending
                    .iter()
                    .map(|q| canonical_id(&q.track.id).into_owned()),
            )
            .collect()
    }

    fn shrink_pending_if_idle(&mut self) {
        if self.pending.is_empty() && self.pending.capacity() > MAX_VISIBLE_JOBS {
            self.pending = VecDeque::new();
        }
    }

    fn reset_run_if_idle(&mut self) {
        if !self.running && self.active.is_none() && self.pending.is_empty() {
            self.run_done = 0;
            self.run_failed = 0;
            self.run_cancelled = 0;
            self.fraction = 0.0;
        }
    }

    /// Enqueues tracks, skipping empty/local/already-downloaded/already-queued ids and honoring `MAX_QUEUED`.
    /// Returns `(accepted_tracks, state_changed, should_spawn_worker)`.
    fn enqueue(
        &mut self,
        tracks: Vec<Track>,
        mut is_downloaded: impl FnMut(&str) -> bool,
    ) -> (Vec<Track>, bool, bool) {
        if tracks.is_empty() {
            return (Vec::new(), false, false);
        }
        let mut fresh = Vec::new();
        let mut failed_changed = false;
        let mut dropped_for_cap = 0usize;
        let mut queued_keys = self.queued_keys();
        for track in tracks {
            if !is_downloadable_id(&track.id) {
                continue;
            }
            let key = canonical_id(&track.id).into_owned();
            if is_downloaded(&track.id) {
                let before = self.failed.len();
                self.failed
                    .retain(|f| canonical_id(&f.track.id).as_ref() != key.as_str());
                if self.failed.len() != before {
                    failed_changed = true;
                }
                continue;
            }
            if queued_keys.contains(&key) {
                continue;
            }
            if queued_keys.len() >= MAX_QUEUED {
                dropped_for_cap += 1;
                continue;
            }
            if fresh.is_empty() {
                self.reset_run_if_idle();
            }
            let before = self.failed.len();
            self.failed
                .retain(|f| canonical_id(&f.track.id).as_ref() != key.as_str());
            if self.failed.len() != before {
                failed_changed = true;
            }
            queued_keys.insert(key);
            self.next_token = self.next_token.wrapping_add(1);
            self.pending.push_back(QueuedTrack {
                token: self.next_token,
                track: track.clone(),
            });
            fresh.push(track);
        }
        if dropped_for_cap > 0 {
            tracing::warn!(
                "download queue cap ({MAX_QUEUED}) reached; skipped {dropped_for_cap} tracks"
            );
        }
        let changed = !fresh.is_empty() || failed_changed;
        if changed {
            self.jobs_rev = self.jobs_rev.wrapping_add(1);
        }
        let spawn = !self.running && !self.pending.is_empty();
        if spawn {
            self.running = true;
        }
        (fresh, changed, spawn)
    }

    fn cancel_one(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let key = canonical_id(id);
        if let Some(active) = self.active.as_mut()
            && !active.cancelled
            && canonical_id(&active.track.id).as_ref() == key.as_ref()
        {
            active.cancelled = true;
            active.cancel.trigger();
            self.run_cancelled += 1;
            self.fraction = 0.0;
            self.jobs_rev = self.jobs_rev.wrapping_add(1);
            return true;
        }
        if let Some(pos) = self
            .pending
            .iter()
            .position(|q| canonical_id(&q.track.id).as_ref() == key.as_ref())
        {
            self.pending.remove(pos);
            self.shrink_pending_if_idle();
            self.run_cancelled += 1;
            self.jobs_rev = self.jobs_rev.wrapping_add(1);
            return true;
        }
        false
    }

    /// Cancels the active download and all pending ones, keeping failed jobs for retry.
    fn cancel_all(&mut self) -> usize {
        let mut n = 0usize;
        if let Some(active) = self.active.as_mut()
            && !active.cancelled
        {
            active.cancelled = true;
            active.cancel.trigger();
            self.fraction = 0.0;
            n += 1;
        }
        let dropped = self.pending.len();
        if dropped > 0 {
            self.pending.clear();
            self.shrink_pending_if_idle();
            n += dropped;
        }
        if n > 0 {
            self.run_cancelled += n;
            self.jobs_rev = self.jobs_rev.wrapping_add(1);
        }
        n
    }

    /// Retries one failed job. Returns `(retried, state_changed, should_spawn_worker)`.
    fn retry_one(
        &mut self,
        id: &str,
        mut is_downloaded: impl FnMut(&str) -> bool,
    ) -> (bool, bool, bool) {
        if id.is_empty() {
            return (false, false, false);
        }
        let key = canonical_id(id);
        let Some(pos) = self
            .failed
            .iter()
            .position(|f| canonical_id(&f.track.id).as_ref() == key.as_ref())
        else {
            return (false, false, false);
        };
        let failed_id = self.failed[pos].track.id.clone();
        if !is_downloadable_id(&failed_id)
            || is_downloaded(id)
            || (failed_id != id && is_downloaded(&failed_id))
            || self.is_queued(id)
        {
            self.failed.remove(pos);
            self.jobs_rev = self.jobs_rev.wrapping_add(1);
            return (false, true, false);
        }
        if self.queued_count() >= MAX_QUEUED {
            tracing::warn!("download queue cap ({MAX_QUEUED}) reached; cannot retry {id}");
            return (false, false, false);
        }
        let job = self.failed.remove(pos);
        self.reset_run_if_idle();
        self.next_token = self.next_token.wrapping_add(1);
        self.pending.push_back(QueuedTrack {
            token: self.next_token,
            track: job.track,
        });
        self.jobs_rev = self.jobs_rev.wrapping_add(1);
        let spawn = !self.running && !self.pending.is_empty();
        if spawn {
            self.running = true;
        }
        (true, true, spawn)
    }

    /// Retries all failed jobs that fit under `MAX_QUEUED`, keeping any overflow in `failed`.
    /// Returns `(retried_count, state_changed, should_spawn_worker)`.
    fn retry_all(&mut self, mut is_downloaded: impl FnMut(&str) -> bool) -> (usize, bool, bool) {
        if self.failed.is_empty() {
            return (0, false, false);
        }
        let old_failed = std::mem::take(&mut self.failed);
        let mut kept_failed = Vec::new();
        let mut retried = 0usize;
        let mut changed = false;
        let mut queued_keys = self.queued_keys();
        for job in old_failed {
            if !is_downloadable_id(&job.track.id) || is_downloaded(&job.track.id) {
                changed = true;
                continue;
            }
            let key = canonical_id(&job.track.id).into_owned();
            if queued_keys.contains(&key) {
                changed = true;
                continue;
            }
            if queued_keys.len() >= MAX_QUEUED {
                kept_failed.push(job);
                continue;
            }
            if retried == 0 {
                self.reset_run_if_idle();
            }
            queued_keys.insert(key);
            self.next_token = self.next_token.wrapping_add(1);
            self.pending.push_back(QueuedTrack {
                token: self.next_token,
                track: job.track,
            });
            retried += 1;
            changed = true;
        }
        self.failed = kept_failed;
        if changed {
            self.jobs_rev = self.jobs_rev.wrapping_add(1);
        }
        let spawn = !self.running && !self.pending.is_empty();
        if spawn {
            self.running = true;
        }
        (retried, changed, spawn)
    }

    /// Pops the next track to download, or atomically marks the worker stopped when `pending` is empty.
    fn next_or_stop(
        &mut self,
    ) -> Result<(u64, Track, Arc<CancelSignal>, DownloadProgress), DownloadProgress> {
        let Some(next) = self.pending.pop_front() else {
            self.running = false;
            self.fraction = 0.0;
            self.shrink_pending_if_idle();
            return Err(self.snapshot());
        };
        let label = job_label(&next.track);
        let cancel = CancelSignal::new();
        self.fraction = 0.0;
        self.active = Some(ActiveJob {
            token: next.token,
            track: next.track.clone(),
            label,
            cancel: cancel.clone(),
            cancelled: false,
        });
        self.jobs_rev = self.jobs_rev.wrapping_add(1);
        Ok((next.token, next.track, cancel, self.snapshot()))
    }

    /// Records a progress fraction update only when the displayed integer percent changes.
    /// Returns `(clamped_fraction, jobs_rev)` if the watch channel should be updated.
    fn set_fraction(&mut self, token: u64, fraction: f32) -> Option<(f32, u64)> {
        let active = self.active.as_ref()?;
        if active.token != token || active.cancelled {
            return None;
        }
        let clamped = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let old_pct = (self.fraction * 100.0).round() as i32;
        let new_pct = (clamped * 100.0).round() as i32;
        if old_pct == new_pct {
            return None;
        }
        self.fraction = clamped;
        Some((clamped, self.jobs_rev))
    }

    fn push_failed(&mut self, track: Track, label: String, error: String) {
        {
            let key = canonical_id(&track.id);
            self.failed
                .retain(|f| canonical_id(&f.track.id).as_ref() != key.as_ref());
        }
        if self.failed.len() >= MAX_FAILED {
            let overflow = self.failed.len() + 1 - MAX_FAILED;
            self.failed.drain(0..overflow);
        }
        self.failed.push(FailedJob {
            track,
            label,
            error: format_error(&error),
        });
    }

    fn drain_pending_to_failed(&mut self, error: &str) -> usize {
        let count = self.pending.len();
        let pending = std::mem::take(&mut self.pending);
        for item in pending {
            let label = job_label(&item.track);
            self.push_failed(item.track, label, error.to_string());
        }
        if count > 0 {
            self.run_failed += count;
            self.jobs_rev = self.jobs_rev.wrapping_add(1);
        }
        count
    }

    fn finish_active(&mut self, token: u64, outcome: DownloadAttempt) -> Option<DownloadProgress> {
        if !self.active.as_ref().is_some_and(|a| a.token == token) {
            return None;
        }
        let active = self.active.take().expect("checked active");
        self.fraction = 0.0;
        if active.cancelled {
            if matches!(outcome, DownloadAttempt::Done) {
                self.run_cancelled = self.run_cancelled.saturating_sub(1);
                self.run_done += 1;
                self.jobs_rev = self.jobs_rev.wrapping_add(1);
                return Some(self.snapshot());
            }
            return None;
        }
        match outcome {
            DownloadAttempt::Done => self.run_done += 1,
            DownloadAttempt::Cancelled => self.run_cancelled += 1,
            DownloadAttempt::Failed(err) => {
                self.run_failed += 1;
                self.push_failed(active.track, active.label, err);
            }
        }
        self.jobs_rev = self.jobs_rev.wrapping_add(1);
        Some(self.snapshot())
    }

    fn snapshot(&self) -> DownloadProgress {
        let active_visible = self.active.as_ref().filter(|a| !a.cancelled);
        let queued = usize::from(active_visible.is_some()) + self.pending.len();
        let current = active_visible.map(|a| a.label.clone());
        let failed_count = self.failed.len();
        let mut jobs = Vec::with_capacity((queued + failed_count).min(MAX_VISIBLE_JOBS));
        if let Some(a) = active_visible {
            jobs.push(DownloadJob {
                id: a.track.id.clone(),
                label: a.label.clone(),
                detail: "Скачивается".into(),
                status: DownloadStatus::Active,
            });
        }
        let room = MAX_VISIBLE_JOBS.saturating_sub(jobs.len());
        // Reserve up to half the remaining slots for failed items so retries stay reachable during big queues.
        let failed_reserve = failed_count.min(room / 2);
        let pending_limit = room.saturating_sub(failed_reserve).min(self.pending.len());
        let failed_limit = room.saturating_sub(pending_limit).min(failed_count);
        for q in self.pending.iter().take(pending_limit) {
            jobs.push(DownloadJob {
                id: q.track.id.clone(),
                label: job_label(&q.track),
                detail: "В очереди".into(),
                status: DownloadStatus::Queued,
            });
        }
        for f in self.failed.iter().rev().take(failed_limit) {
            jobs.push(DownloadJob {
                id: f.track.id.clone(),
                label: f.label.clone(),
                detail: f.error.clone(),
                status: DownloadStatus::Failed,
            });
        }
        DownloadProgress {
            queued,
            current,
            fraction: if active_visible.is_some() {
                self.fraction
            } else {
                0.0
            },
            done: self.run_done,
            failed: self.run_failed,
            failed_count,
            cancelled: self.run_cancelled,
            jobs,
            jobs_rev: self.jobs_rev,
        }
    }
}

struct WorkerGuard<'a>(&'a App);

impl Drop for WorkerGuard<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let snapshot = {
                let mut q = self
                    .0
                    .inner
                    .download_queue
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(active) = q.active.take()
                    && !active.cancelled
                {
                    q.run_failed += 1;
                    q.push_failed(
                        active.track,
                        active.label,
                        "Внутренняя ошибка загрузки".into(),
                    );
                }
                q.drain_pending_to_failed("Загрузка прервана из-за внутренней ошибки");
                q.running = false;
                q.fraction = 0.0;
                q.shrink_pending_if_idle();
                q.jobs_rev = q.jobs_rev.wrapping_add(1);
                q.snapshot()
            };
            self.0.publish_progress(snapshot);
        }
    }
}

pub(crate) fn canonical_id(id: &str) -> Cow<'_, str> {
    if let Some(vk) = drx_core::vk_exclusions::base(id) {
        return Cow::Owned(format!("src:VK:{vk}"));
    }
    if let Some(rest) = id.strip_prefix("mfb:")
        && !rest.is_empty()
    {
        if let Some(sp) = rest
            .strip_prefix("spotify:")
            .filter(|s| crate::songs::is_spotify_id(s))
        {
            return Cow::Borrowed(sp);
        }
        return Cow::Borrowed(rest);
    }
    if let Some(sp) = id
        .strip_prefix("spotify:")
        .filter(|s| crate::songs::is_spotify_id(s))
    {
        return Cow::Borrowed(sp);
    }
    Cow::Borrowed(id)
}

fn is_downloadable_id(id: &str) -> bool {
    let key = canonical_id(id);
    !key.is_empty() && key.as_ref() != "mfb:" && !key.starts_with("local:")
}

fn is_retryable_error(err: &str) -> bool {
    err != ERR_TIMEOUT && err != ERR_INVALID_ID && err != ERR_DELETED
}

fn dedup_downloads(list: &mut Vec<DownloadEntry>, require_dir: Option<&Path>) {
    list.sort_by_key(|b| std::cmp::Reverse(b.at));
    let mut seen = HashSet::with_capacity(list.len());
    list.retain(|e| {
        is_downloadable_id(&e.track.id)
            && is_safe_file_name(&e.file)
            && require_dir.is_none_or(|dir| dir.join(&e.file).is_file())
            && seen.insert(canonical_id(&e.track.id).into_owned())
    });
}

fn job_label(track: &Track) -> String {
    let artists = track.artist_names();
    if artists.trim().is_empty() {
        track.title.clone()
    } else {
        format!("{artists} — {}", track.title)
    }
}

fn format_error(err: &str) -> String {
    let mut out = String::with_capacity(err.len().min(MAX_ERROR_CHARS));
    let mut chars = 0usize;
    let mut truncated = false;
    for word in err.split_whitespace() {
        let sep = usize::from(!out.is_empty());
        let word_chars = word.chars().take(MAX_ERROR_CHARS + 1).count();
        if chars + sep + word_chars <= MAX_ERROR_CHARS {
            if sep == 1 {
                out.push(' ');
                chars += 1;
            }
            out.push_str(word);
            chars += word_chars;
        } else {
            // Reserve the final slot for '…'.
            let budget = MAX_ERROR_CHARS - 1;
            if chars >= budget {
                if chars > budget {
                    out.pop();
                }
                truncated = true;
                break;
            }
            if sep == 1 {
                out.push(' ');
                chars += 1;
            }
            let take = budget.saturating_sub(chars);
            out.extend(word.chars().take(take));
            truncated = true;
            break;
        }
    }
    if out.is_empty() {
        return "Не удалось скачать".into();
    }
    if truncated {
        if out.ends_with(' ') {
            out.pop();
        }
        out.push('…');
    }
    out
}

fn is_safe_file_name(file: &str) -> bool {
    !file.is_empty()
        && file != "."
        && file != ".."
        && !file.contains('/')
        && !file.contains('\\')
        && Path::new(file).file_name() == Some(OsStr::new(file))
}

/// Deletes a file the download thread may still hold for a moment (Windows refuses until it lets go).
fn remove_soon(path: &Path) {
    for _ in 0..30 {
        if std::fs::remove_file(path).is_ok() || !path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

impl App {
    fn downloads_dir(&self) -> PathBuf {
        self.inner.profile.root().join(DIR)
    }

    fn read_downloads_raw_unlocked(&self) -> Vec<DownloadEntry> {
        std::fs::read(self.inner.profile.root().join(INDEX))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn downloads_unlocked(&self) -> Vec<DownloadEntry> {
        let mut v = self.read_downloads_raw_unlocked();
        dedup_downloads(&mut v, None);
        v
    }

    /// Every downloaded track, the newest first.
    pub fn downloads(&self) -> Vec<DownloadEntry> {
        let _guard = self.inner.download_index.lock().expect("download index");
        self.downloads_unlocked()
    }

    fn write_downloads_unlocked(&self, list: &[DownloadEntry]) -> Result<(), String> {
        let b = serde_json::to_vec(list).map_err(|e| e.to_string())?;
        let path = self.inner.profile.root().join(INDEX);
        drx_core::paths::write_atomic(&path, &b).map_err(|e| e.to_string())?;
        self.publish_downloads(list);
        Ok(())
    }

    /// Tells playback which tracks have a file, and the UI that the list changed.
    fn publish_downloads(&self, list: &[DownloadEntry]) {
        let dir = self.downloads_dir();
        let mut map = HashMap::with_capacity(list.len());
        // Walk oldest-to-newest so newer entries win if an un-deduplicated list is ever passed.
        for e in list.iter().rev() {
            if !is_downloadable_id(&e.track.id) || !is_safe_file_name(&e.file) {
                continue;
            }
            let path = dir.join(&e.file);
            if !path.is_file() {
                continue;
            }
            let val = (path, e.ext.clone());
            let key = canonical_id(&e.track.id).into_owned();
            map.insert(key, val);
        }
        *self.inner.playback.downloaded.lock().expect("downloaded") = map;
        self.inner.downloads_version.send_modify(|v| *v += 1);
    }

    fn publish_progress(&self, snapshot: DownloadProgress) {
        self.inner.download_progress.send_if_modified(|p| {
            if snapshot.jobs_rev < p.jobs_rev || *p == snapshot {
                return false;
            }
            *p = snapshot;
            true
        });
    }

    fn publish_fraction(&self, token: u64, fraction: f32) {
        if let Some((f, rev)) = self
            .inner
            .download_queue
            .lock()
            .expect("download queue")
            .set_fraction(token, fraction)
        {
            self.inner.download_progress.send_if_modified(|p| {
                if p.jobs_rev != rev || p.fraction == f {
                    return false;
                }
                p.fraction = f;
                true
            });
        }
    }

    /// Reads the index at launch (files deleted by hand drop out).
    pub fn load_downloads(&self) {
        let worker_running = self
            .inner
            .download_queue
            .lock()
            .expect("download queue")
            .running;
        let _guard = self.inner.download_index.lock().expect("download index");
        let dir = self.downloads_dir();
        let index_path = self.inner.profile.root().join(INDEX);
        let mut list = self.read_downloads_raw_unlocked();
        let raw_len = list.len();
        dedup_downloads(&mut list, Some(&dir));
        // Halves of downloads cut off by a quit or a failure (only when no worker is active).
        if !worker_running && let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.flatten() {
                if e.path().extension().is_some_and(|x| x == "part") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        if list.len() != raw_len && index_path.exists() {
            if let Err(e) = self.write_downloads_unlocked(&list) {
                tracing::warn!("failed to prune downloads index: {e}");
                self.publish_downloads(&list);
            }
        } else {
            self.publish_downloads(&list);
        }
    }

    pub fn is_downloaded(&self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let map = self.inner.playback.downloaded.lock().expect("downloaded");
        map.contains_key(canonical_id(id).as_ref())
    }

    /// True while a track is actively downloading or waiting in the queue (not cancelled or failed).
    pub fn is_downloading(&self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        self.inner
            .download_queue
            .lock()
            .expect("download queue")
            .is_queued(id)
    }

    /// Changes of the downloads (a counter): the downloads page redraws.
    pub fn downloads_version(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.downloads_version.subscribe()
    }

    pub fn download_progress(&self) -> tokio::sync::watch::Receiver<DownloadProgress> {
        self.inner.download_progress.subscribe()
    }

    /// Size of every downloaded file, bytes.
    pub fn downloads_bytes(&self) -> u64 {
        self.downloads().iter().map(|e| e.bytes).sum()
    }

    /// Takes a track's file away.
    pub fn delete_download(&self, id: &str) {
        if id.is_empty() {
            return;
        }
        let key = canonical_id(id);
        let _guard = self.inner.download_index.lock().expect("download index");
        let mut list = self.read_downloads_raw_unlocked();
        let mut removed_files = Vec::new();
        let before = list.len();
        list.retain(|e| {
            if canonical_id(&e.track.id).as_ref() == key.as_ref() {
                if is_safe_file_name(&e.file) {
                    removed_files.push(e.file.clone());
                }
                false
            } else {
                true
            }
        });
        if list.len() != before {
            dedup_downloads(&mut list, None);
            let dir = self.downloads_dir();
            for file in removed_files {
                if !list.iter().any(|e| e.file == file) {
                    let _ = std::fs::remove_file(dir.join(&file));
                }
            }
            if let Err(err) = self.write_downloads_unlocked(&list) {
                tracing::warn!("failed to write downloads index after delete: {err}");
                self.publish_downloads(&list);
            }
        }
    }

    /// Puts tracks in the download queue (already downloaded or queued ones are skipped). Returns how many joined.
    pub fn download_tracks(&self, tracks: Vec<Track>) -> usize {
        let (fresh, spawn, snapshot) = {
            let mut q = self.inner.download_queue.lock().expect("download queue");
            let (fresh, changed, spawn) = q.enqueue(tracks, |id| self.is_downloaded(id));
            let snapshot = changed.then(|| q.snapshot());
            (fresh, spawn, snapshot)
        };
        if !fresh.is_empty() {
            self.remember(fresh.iter());
        }
        if let Some(s) = snapshot {
            self.publish_progress(s);
        }
        if spawn {
            self.spawn_download_worker();
        }
        fresh.len()
    }

    /// Every track of a list into the queue (a page's «Скачать все треки»).
    pub async fn download_list(&self, handle: crate::ListHandle) -> crate::AppResult<usize> {
        let items = self.list_items(handle).await?;
        Ok(self.download_tracks(items.into_iter().map(|p| p.track).collect()))
    }

    /// «Копировать в мои плейлисты» (the phone's import of a playlist): every track of a list into a new playlist of
    /// mine named `name`. Returns its id and how many tracks went in.
    pub async fn copy_list_to_playlist(
        &self,
        handle: crate::ListHandle,
        name: &str,
    ) -> crate::AppResult<(String, usize)> {
        let items = self.list_items(handle).await?;
        if items.is_empty() {
            return Err(crate::AppError::Other("в списке нет треков".into()));
        }
        let id = self.create_playlist(name.trim()).await?;
        let n = self
            .add_to_playlist(&id, items.into_iter().map(|p| p.track).collect())
            .await?;
        Ok((id, n))
    }

    /// Cancels one active or queued download. Returns `true` if a job was cancelled.
    pub fn cancel_download(&self, id: &str) -> bool {
        let (cancelled, snapshot) = {
            let mut q = self.inner.download_queue.lock().expect("download queue");
            let cancelled = q.cancel_one(id);
            let snapshot = cancelled.then(|| q.snapshot());
            (cancelled, snapshot)
        };
        if let Some(s) = snapshot {
            self.publish_progress(s);
        }
        cancelled
    }

    /// Cancels the active download and forgets the rest of the queue. Returns how many jobs were cancelled.
    pub fn cancel_all_downloads(&self) -> usize {
        let (count, snapshot) = {
            let mut q = self.inner.download_queue.lock().expect("download queue");
            let count = q.cancel_all();
            let snapshot = (count > 0).then(|| q.snapshot());
            (count, snapshot)
        };
        if let Some(s) = snapshot {
            self.publish_progress(s);
        }
        count
    }

    /// Stops the active download and forgets the rest of the queue.
    pub fn cancel_downloads(&self) {
        let _ = self.cancel_all_downloads();
    }

    /// Re-queues one failed download. Returns `true` if it joined the queue.
    pub fn retry_download(&self, id: &str) -> bool {
        let (retried, spawn, snapshot) = {
            let mut q = self.inner.download_queue.lock().expect("download queue");
            let (retried, changed, spawn) = q.retry_one(id, |tid| self.is_downloaded(tid));
            let snapshot = changed.then(|| q.snapshot());
            (retried, spawn, snapshot)
        };
        if let Some(s) = snapshot {
            self.publish_progress(s);
        }
        if spawn {
            self.spawn_download_worker();
        }
        retried
    }

    /// Re-queues all failed downloads that fit within the queue bound. Returns how many joined.
    pub fn retry_downloads(&self) -> usize {
        let (retried, spawn, snapshot) = {
            let mut q = self.inner.download_queue.lock().expect("download queue");
            let (retried, changed, spawn) = q.retry_all(|tid| self.is_downloaded(tid));
            let snapshot = changed.then(|| q.snapshot());
            (retried, spawn, snapshot)
        };
        if let Some(s) = snapshot {
            self.publish_progress(s);
        }
        if spawn {
            self.spawn_download_worker();
        }
        retried
    }

    fn spawn_download_worker(&self) {
        let app = self.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("downloads".into())
            .spawn(move || app.download_worker())
        {
            tracing::error!("cannot spawn downloads thread: {e}");
            let snapshot = {
                let mut q = self.inner.download_queue.lock().expect("download queue");
                q.running = false;
                q.drain_pending_to_failed(&format!("Не удалось запустить загрузку: {e}"));
                q.snapshot()
            };
            self.publish_progress(snapshot);
        }
    }

    fn download_worker(&self) {
        let _guard = WorkerGuard(self);
        loop {
            let next = {
                let mut q = self.inner.download_queue.lock().expect("download queue");
                q.next_or_stop()
            };
            let (token, track, cancel, snapshot) = match next {
                Ok(item) => item,
                Err(idle) => {
                    self.publish_progress(idle);
                    return;
                }
            };
            self.publish_progress(snapshot);
            // A stream that breaks off gets one more try (a fresh source from the resolver), unless cancelled.
            let attempt = match self.download_one(token, &track, &cancel) {
                DownloadAttempt::Failed(e) if is_retryable_error(&e) => {
                    self.publish_fraction(token, 0.0);
                    if cancel.wait_timeout(RETRY_DELAY) {
                        DownloadAttempt::Cancelled
                    } else {
                        tracing::info!("download {} retried after: {e}", track.id);
                        self.download_one(token, &track, &cancel)
                    }
                }
                other => other,
            };
            if let DownloadAttempt::Failed(ref e) = attempt {
                tracing::warn!("download {}: {e}", track.id);
            }
            let done_snapshot = {
                let mut q = self.inner.download_queue.lock().expect("download queue");
                q.finish_active(token, attempt)
            };
            if let Some(s) = done_snapshot {
                self.publish_progress(s);
            }
        }
    }

    fn download_one(&self, token: u64, track: &Track, cancel: &CancelSignal) -> DownloadAttempt {
        if cancel.is_cancelled() {
            return DownloadAttempt::Cancelled;
        }
        let dir = self.downloads_dir();
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return if cancel.is_cancelled() {
                DownloadAttempt::Cancelled
            } else {
                DownloadAttempt::Failed(e.to_string())
            };
        }
        let key = canonical_id(&track.id).into_owned();
        let name = cache_name(&key);
        if !is_safe_file_name(&name) {
            return DownloadAttempt::Failed(ERR_INVALID_ID.into());
        }
        // Per-attempt part file so a cancelled attempt releasing its handle on Windows never collides with a retry.
        let part = dir.join(format!("{name}.{token}.part"));
        let p = Playable {
            track: track.clone(),
            url: None,
        };
        let (src, ext, _) = match self
            .inner
            .playback
            .stream_into(&p, &part, || !cancel.is_cancelled())
        {
            Ok(v) => v,
            Err(e) => {
                remove_soon(&part);
                return if cancel.is_cancelled() {
                    DownloadAttempt::Cancelled
                } else {
                    DownloadAttempt::Failed(e)
                };
            }
        };
        if cancel.is_cancelled() {
            drop(src);
            remove_soon(&part);
            return DownloadAttempt::Cancelled;
        }
        let started = Instant::now();
        loop {
            if cancel.is_cancelled() {
                drop(src);
                remove_soon(&part);
                return DownloadAttempt::Cancelled;
            }
            if src.is_complete() {
                break;
            }
            if let Some(e) = src.error() {
                drop(src);
                remove_soon(&part);
                return if cancel.is_cancelled() {
                    DownloadAttempt::Cancelled
                } else {
                    DownloadAttempt::Failed(e)
                };
            }
            if started.elapsed() > MAX_WAIT {
                drop(src);
                remove_soon(&part);
                return if cancel.is_cancelled() {
                    DownloadAttempt::Cancelled
                } else {
                    DownloadAttempt::Failed(ERR_TIMEOUT.into())
                };
            }
            let (have, total) = src.progress();
            if let Some(t) = total.filter(|t| *t > 0) {
                let frac = (have as f64 / t as f64).clamp(0.0, 1.0) as f32;
                self.publish_fraction(token, frac);
            }
            if cancel.wait_timeout(POLL_INTERVAL) {
                drop(src);
                remove_soon(&part);
                return DownloadAttempt::Cancelled;
            }
        }
        drop(src);
        if cancel.is_cancelled() {
            remove_soon(&part);
            return DownloadAttempt::Cancelled;
        }
        let bytes = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if bytes == 0 {
            remove_soon(&part);
            return if cancel.is_cancelled() {
                DownloadAttempt::Cancelled
            } else {
                DownloadAttempt::Failed("получен пустой файл".into())
            };
        }
        if cancel.is_cancelled() {
            remove_soon(&part);
            return DownloadAttempt::Cancelled;
        }
        let file = name;
        let dest = dir.join(&file);
        // The download thread lets go of the file a moment after it finishes.
        let mut moved = std::fs::rename(&part, &dest);
        for _ in 0..30 {
            if moved.is_ok() {
                break;
            }
            if cancel.wait_timeout(Duration::from_millis(100)) {
                remove_soon(&part);
                return DownloadAttempt::Cancelled;
            }
            moved = std::fs::rename(&part, &dest);
        }
        if let Err(e) = moved {
            remove_soon(&part);
            return if cancel.is_cancelled() {
                DownloadAttempt::Cancelled
            } else {
                DownloadAttempt::Failed(e.to_string())
            };
        }
        let guard = self.inner.download_index.lock().expect("download index");
        let mut list = self.read_downloads_raw_unlocked();
        let file_tracked = list.iter().any(|e| e.file == file);
        if cancel.is_cancelled() {
            drop(guard);
            if !file_tracked {
                remove_soon(&dest);
            }
            return DownloadAttempt::Cancelled;
        }
        if !dest.is_file() {
            return DownloadAttempt::Failed(ERR_DELETED.into());
        }
        let old_files: Vec<String> = list
            .iter()
            .filter(|e| {
                canonical_id(&e.track.id).as_ref() == key.as_str()
                    && e.file != file
                    && is_safe_file_name(&e.file)
            })
            .map(|e| e.file.clone())
            .collect();
        list.retain(|e| canonical_id(&e.track.id).as_ref() != key.as_str());
        list.push(DownloadEntry {
            track: track.clone(),
            file,
            ext: ext.map(str::to_string),
            bytes,
            at: crate::songs::now_ms(),
        });
        dedup_downloads(&mut list, None);
        if let Err(e) = self.write_downloads_unlocked(&list) {
            drop(guard);
            if !file_tracked {
                remove_soon(&dest);
            }
            return if cancel.is_cancelled() {
                DownloadAttempt::Cancelled
            } else {
                DownloadAttempt::Failed(e)
            };
        }
        for old in old_files {
            if !list.iter().any(|e| e.file == old) {
                let _ = std::fs::remove_file(dir.join(&old));
            }
        }
        DownloadAttempt::Done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drx_catalog::model::ArtistRef;

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Title {id}"),
            artists: vec![ArtistRef {
                id: String::new(),
                name: "Artist".into(),
            }],
            album: None,
            duration_ms: 120_000,
            isrc: None,
            explicit: false,
            plays: None,
        }
    }

    #[test]
    fn enqueue_deduplicates_filters_and_caps() {
        let mut q = DownloadQueue::default();
        let mut batch = vec![
            track(""),
            track("local:file"),
            track("done"),
            track("a"),
            track("a"),
        ];
        for i in 0..(MAX_QUEUED + 25) {
            batch.push(track(&format!("t{i}")));
        }
        let (fresh, changed, spawn) = q.enqueue(batch, |id| id == "done");
        assert!(changed);
        assert!(spawn);
        assert_eq!(fresh.len(), MAX_QUEUED);
        assert!(q.is_queued("a"));
        assert!(!q.is_queued("done"));
        assert!(!q.is_queued("local:file"));
        assert!(!q.is_queued(""));

        let (more, changed2, spawn2) = q.enqueue(vec![track("overflow")], |_| false);
        assert!(more.is_empty());
        assert!(!changed2);
        assert!(!spawn2);
    }

    #[test]
    fn cancel_pending_and_active_tracks_without_double_worker() {
        let mut q = DownloadQueue::default();
        let (_, _, spawn) = q.enqueue(vec![track("a"), track("b"), track("c")], |_| false);
        assert!(spawn);

        let (tok_a, t_a, cancel_a, snap) = q.next_or_stop().expect("track a");
        assert_eq!(t_a.id, "a");
        assert_eq!(snap.queued, 3);
        assert_eq!(snap.jobs[0].status, DownloadStatus::Active);

        // Cancel pending track.
        assert!(q.cancel_one("b"));
        assert!(!q.is_queued("b"));
        assert!(!q.cancel_one("b"));
        assert_eq!(q.snapshot().queued, 2);

        // Cancel active track.
        assert!(q.cancel_one("a"));
        assert!(cancel_a.is_cancelled());
        assert!(!q.is_queued("a"));
        assert!(!q.cancel_one("a"));
        let after_cancel = q.snapshot();
        assert_eq!(after_cancel.queued, 1);
        assert_eq!(after_cancel.current, None);
        assert_eq!(after_cancel.fraction, 0.0);

        // Re-enqueue `a` while the cancelled worker has not yet returned: no second worker spawns.
        let (fresh, changed, spawn_again) = q.enqueue(vec![track("a")], |_| false);
        assert_eq!(fresh.len(), 1);
        assert!(changed);
        assert!(!spawn_again);
        assert!(q.is_queued("a"));

        // Finishing the old token does not fail or disturb the new queued `a`.
        assert!(q.finish_active(tok_a, DownloadAttempt::Cancelled).is_none());
        assert_eq!(q.snapshot().failed_count, 0);
        assert_eq!(q.snapshot().queued, 2);

        let (tok_c, t_c, _, _) = q.next_or_stop().expect("track c");
        assert_eq!(t_c.id, "c");
        q.finish_active(tok_c, DownloadAttempt::Done).unwrap();

        let (tok_a2, t_a2, _, _) = q.next_or_stop().expect("requeued track a");
        assert_eq!(t_a2.id, "a");
        assert_ne!(tok_a, tok_a2);
        q.finish_active(tok_a2, DownloadAttempt::Done).unwrap();

        let idle = q.next_or_stop().err().expect("queue should stop");
        assert!(!q.running);
        assert_eq!(idle.queued, 0);
        assert_eq!(idle.done, 2);
        assert_eq!(idle.cancelled, 2);
    }

    #[test]
    fn cancel_all_clears_queue_and_keeps_failed() {
        let mut q = DownloadQueue::default();
        q.enqueue(vec![track("f"), track("a"), track("b")], |_| false);
        let (tok_f, _, _, _) = q.next_or_stop().unwrap();
        q.finish_active(tok_f, DownloadAttempt::Failed("boom".into()));

        let (tok_a, _, cancel_a, _) = q.next_or_stop().unwrap();
        assert_eq!(q.cancel_all(), 2);
        assert!(cancel_a.is_cancelled());
        assert_eq!(q.snapshot().queued, 0);
        assert_eq!(q.snapshot().failed_count, 1);
        assert_eq!(q.snapshot().jobs.len(), 1);
        assert_eq!(q.snapshot().jobs[0].id, "f");
        assert_eq!(q.snapshot().jobs[0].status, DownloadStatus::Failed);

        assert!(q.finish_active(tok_a, DownloadAttempt::Cancelled).is_none());
        assert!(q.next_or_stop().is_err());
        assert!(!q.running);
    }

    #[test]
    fn retry_single_and_all_respect_bounds_and_downloaded() {
        let mut q = DownloadQueue::default();
        q.enqueue(vec![track("a"), track("b"), track("c")], |_| false);
        for _ in 0..3 {
            let (tok, _, _, _) = q.next_or_stop().unwrap();
            q.finish_active(tok, DownloadAttempt::Failed("err".into()));
        }
        assert!(q.next_or_stop().is_err());
        assert_eq!(q.snapshot().failed_count, 3);

        // Retrying an already downloaded track drops the stale failed job without spawning.
        let (retried, changed, spawn) = q.retry_one("c", |id| id == "c");
        assert!(!retried);
        assert!(changed);
        assert!(!spawn);
        assert_eq!(q.snapshot().failed_count, 2);

        // Retrying one failed job resets run counters from idle and spawns one worker.
        let (retried_a, changed_a, spawn_a) = q.retry_one("a", |_| false);
        assert!(retried_a);
        assert!(changed_a);
        assert!(spawn_a);
        let snap = q.snapshot();
        assert_eq!(snap.queued, 1);
        assert_eq!(snap.failed_count, 1);
        assert_eq!(snap.failed, 0);
        assert_eq!(snap.done, 0);

        // Retry all keeps overflow failed entries instead of losing them.
        for i in 0..MAX_QUEUED {
            q.enqueue(vec![track(&format!("q{i}"))], |_| false);
        }
        let (retried_all, _, _) = q.retry_all(|_| false);
        assert_eq!(retried_all, 0);
        assert_eq!(q.snapshot().failed_count, 1);

        // Re-enqueueing a failed track after clearing removes it from failed.
        q.cancel_all();
        assert!(q.next_or_stop().is_err());
        let (fresh, _, spawn_b) = q.enqueue(vec![track("b")], |_| false);
        assert_eq!(fresh.len(), 1);
        assert!(spawn_b);
        assert_eq!(q.snapshot().failed_count, 0);
        let (tok, _, _, _) = q.next_or_stop().unwrap();
        assert!(q.finish_active(tok, DownloadAttempt::Done).is_some());
    }

    #[test]
    fn failed_list_visible_jobs_and_errors_are_bounded() {
        let mut q = DownloadQueue::default();
        let long_err = format!("line1\n  line2\t{}", "x".repeat(MAX_ERROR_CHARS * 2));
        for i in 0..(MAX_FAILED + 20) {
            q.push_failed(track(&format!("f{i}")), format!("F{i}"), long_err.clone());
        }
        assert_eq!(q.failed.len(), MAX_FAILED);
        assert_eq!(q.failed[0].track.id, "f20");
        assert!(!q.failed[0].error.contains('\n'));
        assert!(q.failed[0].error.chars().count() <= MAX_ERROR_CHARS);

        let batch: Vec<Track> = (0..MAX_QUEUED).map(|i| track(&format!("p{i}"))).collect();
        q.enqueue(batch, |_| false);
        let _ = q.next_or_stop().unwrap();
        let snap = q.snapshot();
        assert_eq!(snap.jobs.len(), MAX_VISIBLE_JOBS);
        assert_eq!(snap.jobs[0].status, DownloadStatus::Active);
        assert!(snap.jobs.iter().any(|j| j.status == DownloadStatus::Failed));
    }

    #[test]
    fn set_fraction_filters_stale_invalid_and_duplicate_updates() {
        let mut q = DownloadQueue::default();
        q.enqueue(vec![track("a")], |_| false);
        let (tok, _, _, snap) = q.next_or_stop().unwrap();
        let rev = snap.jobs_rev;

        assert!(q.set_fraction(tok + 99, 0.5).is_none());
        assert_eq!(q.set_fraction(tok, 0.421), Some((0.421, rev)));
        assert!(q.set_fraction(tok, 0.424).is_none());
        assert_eq!(q.set_fraction(tok, 2.0), Some((1.0, rev)));
        assert_eq!(q.set_fraction(tok, f32::NAN), Some((0.0, rev)));

        q.cancel_one("a");
        assert!(q.set_fraction(tok, 0.5).is_none());
    }

    #[test]
    fn cancel_done_race_adjusts_counters() {
        let mut q = DownloadQueue::default();
        q.enqueue(vec![track("a")], |_| false);
        let (tok, _, _, _) = q.next_or_stop().unwrap();
        assert!(q.cancel_one("a"));
        assert_eq!(q.run_cancelled, 1);
        let snap = q.finish_active(tok, DownloadAttempt::Done).unwrap();
        assert_eq!(snap.done, 1);
        assert_eq!(snap.cancelled, 0);
    }

    #[test]
    fn cancel_signal_wakes_immediately() {
        let sig = CancelSignal::new();
        let sig2 = sig.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            sig2.trigger();
        });
        let started = Instant::now();
        assert!(sig.wait_timeout(Duration::from_secs(5)));
        assert!(started.elapsed() < Duration::from_secs(2));
        t.join().unwrap();
    }

    #[test]
    fn safe_file_name_rejects_traversal() {
        assert!(is_safe_file_name("abc_123"));
        assert!(!is_safe_file_name(""));
        assert!(!is_safe_file_name("."));
        assert!(!is_safe_file_name(".."));
        assert!(!is_safe_file_name("dir/file"));
        assert!(!is_safe_file_name("dir\\file"));
    }

    #[test]
    fn canonical_id_and_album_dedup_collapse_mfb_and_vk_keys() {
        let sp = "0tu9Ra97hNCaD20tw93xQu";
        assert_eq!(canonical_id("src:VK:10_20_k1").as_ref(), "src:VK:10_20");
        assert_eq!(canonical_id("mfb:src:VK:10_20_k2").as_ref(), "src:VK:10_20");
        assert_eq!(
            canonical_id("mfb:src:VK:-47_81_k1").as_ref(),
            "src:VK:-47_81"
        );
        assert_eq!(canonical_id("src:VK:47_81_k1").as_ref(), "src:VK:47_81");
        assert_eq!(canonical_id("src:VK:0_1").as_ref(), "src:VK:0_1");
        assert_eq!(canonical_id(&format!("mfb:{sp}")).as_ref(), sp);
        assert_eq!(canonical_id(&format!("spotify:{sp}")).as_ref(), sp);
        assert_eq!(canonical_id(&format!("mfb:spotify:{sp}")).as_ref(), sp);
        assert!(!is_downloadable_id(""));
        assert!(!is_downloadable_id("mfb:"));
        assert!(!is_downloadable_id("local:file"));
        assert!(!is_downloadable_id("mfb:local:file"));

        let mut q = DownloadQueue::default();
        let album = vec![
            track("src:VK:10_20_k1"),
            track("mfb:src:VK:10_20_k2"),
            track("src:VK:10_20"),
            track(sp),
            track(&format!("mfb:{sp}")),
            track(&format!("spotify:{sp}")),
            track("mfb:local:song"),
            track("mfb:"),
        ];
        let (fresh, changed, spawn) = q.enqueue(album, |_| false);
        assert!(changed);
        assert!(spawn);
        assert_eq!(fresh.len(), 2);
        assert!(q.is_queued("mfb:src:VK:10_20_k9"));
        assert!(q.is_queued(&format!("spotify:{sp}")));

        let (tok_vk, _, cancel_vk, _) = q.next_or_stop().unwrap();
        assert!(q.cancel_one("mfb:src:VK:10_20_k9"));
        assert!(cancel_vk.is_cancelled());
        assert!(
            q.finish_active(tok_vk, DownloadAttempt::Cancelled)
                .is_none()
        );

        let (tok_sp, _, _, _) = q.next_or_stop().unwrap();
        q.finish_active(tok_sp, DownloadAttempt::Failed("net".into()));
        assert!(q.next_or_stop().is_err());
        assert_eq!(q.snapshot().failed_count, 1);

        // Retry by mfb: alias finds the raw failed entry.
        let (retried, changed_r, spawn_r) = q.retry_one(&format!("mfb:{sp}"), |_| false);
        assert!(retried);
        assert!(changed_r);
        assert!(spawn_r);
        assert_eq!(q.snapshot().failed_count, 0);

        // Duplicate failure under rotated VK key replaces the existing failed row.
        let (tok_sp2, _, _, _) = q.next_or_stop().unwrap();
        q.finish_active(tok_sp2, DownloadAttempt::Done);
        q.push_failed(track("src:VK:10_20_k1"), "VK1".into(), "e1".into());
        q.push_failed(track("mfb:src:VK:10_20_k2"), "VK2".into(), "e2".into());
        assert_eq!(q.failed.len(), 1);
        assert_eq!(q.failed[0].track.id, "mfb:src:VK:10_20_k2");
        assert!(q.next_or_stop().is_err());

        // Enqueueing only already-downloaded tracks while idle does not wipe run counters.
        assert_eq!(q.run_done, 1);
        let (fresh_empty, changed_empty, spawn_empty) =
            q.enqueue(vec![track("already")], |id| id == "already");
        assert!(fresh_empty.is_empty());
        assert!(!changed_empty);
        assert!(!spawn_empty);
        assert_eq!(q.run_done, 1);
    }

    #[test]
    fn retry_all_does_not_reset_counters_when_nothing_retried() {
        let mut q = DownloadQueue::default();
        q.enqueue(vec![track("ok"), track("bad")], |_| false);
        let (tok_ok, _, _, _) = q.next_or_stop().unwrap();
        q.finish_active(tok_ok, DownloadAttempt::Done);
        let (tok_bad, _, _, _) = q.next_or_stop().unwrap();
        q.finish_active(tok_bad, DownloadAttempt::Failed("err".into()));
        assert!(q.next_or_stop().is_err());
        assert_eq!((q.run_done, q.run_failed), (1, 1));

        let (retried, changed, spawn) = q.retry_all(|id| id == "bad");
        assert_eq!(retried, 0);
        assert!(changed);
        assert!(!spawn);
        assert_eq!(q.snapshot().failed_count, 0);
        assert_eq!((q.run_done, q.run_failed), (1, 1));
    }

    #[test]
    fn format_error_bounds_huge_and_single_token_inputs() {
        assert_eq!(format_error("   \n\t "), "Не удалось скачать");
        let huge_words = "word ".repeat(20_000);
        let formatted_words = format_error(&huge_words);
        assert!(formatted_words.ends_with('…'));
        assert!(!formatted_words.ends_with(" …"));
        assert!(formatted_words.chars().count() <= MAX_ERROR_CHARS);

        let huge_single = "x".repeat(200_000);
        let formatted_single = format_error(&huge_single);
        assert!(formatted_single.ends_with('…'));
        assert_eq!(formatted_single.chars().count(), MAX_ERROR_CHARS);

        let exact: String = "a".repeat(MAX_ERROR_CHARS);
        assert_eq!(format_error(&exact), exact);

        let space_before_cut = format!("{} xy", "a".repeat(MAX_ERROR_CHARS - 2));
        let cut = format_error(&space_before_cut);
        assert!(cut.ends_with('…'));
        assert!(!cut.ends_with(" …"));
        assert!(cut.chars().count() <= MAX_ERROR_CHARS);
    }

    #[test]
    fn cancel_all_shrinks_large_pending_buffer() {
        let mut q = DownloadQueue::default();
        let batch: Vec<Track> = (0..MAX_QUEUED).map(|i| track(&format!("p{i}"))).collect();
        q.enqueue(batch, |_| false);
        assert!(q.pending.capacity() >= MAX_QUEUED);
        assert_eq!(q.cancel_all(), MAX_QUEUED);
        assert!(q.pending.capacity() <= MAX_VISIBLE_JOBS);
    }

    #[test]
    fn retry_errors_filter_non_retryable_failures() {
        assert!(!is_retryable_error(ERR_TIMEOUT));
        assert!(!is_retryable_error(ERR_INVALID_ID));
        assert!(!is_retryable_error(ERR_DELETED));
        assert!(is_retryable_error("connection reset"));
    }

    #[test]
    fn temp_profile_dedups_aliases_and_resets_fraction() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::start(
            drx_core::paths::Profile::at(dir.path()),
            crate::EditionProfile::mini(),
        )
        .unwrap();
        let dl_dir = app.downloads_dir();
        std::fs::create_dir_all(&dl_dir).unwrap();
        let write_file = |name: &str, bytes: &[u8]| {
            std::fs::write(dl_dir.join(name), bytes).unwrap();
        };
        let sp = "0tu9Ra97hNCaD20tw93xQu";
        write_file("src_VK_10_20_k2", b"new-vk");
        write_file("src_VK_10_20_k1", b"old-vk");
        write_file("mfb_sp", b"new-sp");
        write_file("sp_raw", b"old-sp");
        write_file("src_VK__47_81_a", b"neg");
        write_file("src_VK_47_81_a", b"pos");
        write_file("stale.1.part", b"partial");

        let entries = vec![
            DownloadEntry {
                track: track("src:VK:10_20_k2"),
                file: "src_VK_10_20_k2".into(),
                ext: Some("mp3".into()),
                bytes: 6,
                at: 200,
            },
            DownloadEntry {
                track: track("mfb:src:VK:10_20_k1"),
                file: "src_VK_10_20_k1".into(),
                ext: Some("mp3".into()),
                bytes: 6,
                at: 100,
            },
            DownloadEntry {
                track: track(&format!("mfb:{sp}")),
                file: "mfb_sp".into(),
                ext: Some("m4a".into()),
                bytes: 6,
                at: 150,
            },
            DownloadEntry {
                track: track(sp),
                file: "sp_raw".into(),
                ext: Some("m4a".into()),
                bytes: 6,
                at: 140,
            },
            DownloadEntry {
                track: track("src:VK:-47_81_a"),
                file: "src_VK__47_81_a".into(),
                ext: Some("mp3".into()),
                bytes: 3,
                at: 120,
            },
            DownloadEntry {
                track: track("src:VK:47_81_a"),
                file: "src_VK_47_81_a".into(),
                ext: Some("mp3".into()),
                bytes: 3,
                at: 110,
            },
        ];
        std::fs::write(
            dir.path().join(INDEX),
            serde_json::to_vec(&entries).unwrap(),
        )
        .unwrap();

        // While a worker is marked running, load_downloads must leave active .part files alone.
        app.inner.download_queue.lock().unwrap().running = true;
        app.load_downloads();
        assert!(dl_dir.join("stale.1.part").exists());

        // When idle, stale .part files are cleaned up.
        app.inner.download_queue.lock().unwrap().running = false;
        app.load_downloads();
        assert!(!dl_dir.join("stale.1.part").exists());

        let loaded = app.downloads();
        assert_eq!(loaded.len(), 4);
        assert_eq!(loaded[0].track.id, "src:VK:10_20_k2");
        assert_eq!(loaded[1].track.id, format!("mfb:{sp}"));
        assert_eq!(app.downloads_bytes(), 18);

        assert!(app.is_downloaded("src:VK:10_20"));
        assert!(app.is_downloaded("src:VK:10_20_k9"));
        assert!(app.is_downloaded("mfb:src:VK:10_20_k9"));
        assert!(app.is_downloaded(sp));
        assert!(app.is_downloaded(&format!("spotify:{sp}")));
        assert!(app.is_downloaded(&format!("mfb:{sp}")));
        assert!(app.is_downloaded("src:VK:-47_81_other"));
        assert!(app.is_downloaded("src:VK:47_81_other"));

        // Playback resolves aliases on lookup, keeping a single entry per file.
        {
            let map = app.inner.playback.downloaded.lock().unwrap();
            assert!(map.contains_key("src:VK:10_20"));
            assert!(!map.contains_key("src:VK:10_20_k2"));
            assert!(map.contains_key(canonical_id("mfb:src:VK:10_20_next").as_ref()));
            assert!(map.contains_key(sp));
        }

        // Re-enqueueing aliases skips already-downloaded tracks without spawning a worker.
        assert_eq!(
            app.download_tracks(vec![
                track("mfb:src:VK:10_20_k9"),
                track(&format!("spotify:{sp}")),
            ]),
            0
        );

        // Deleting via alias removes the entry and file while keeping opposite-sign VK owner.
        app.delete_download("mfb:src:VK:10_20_k9");
        assert!(!app.is_downloaded("src:VK:10_20_k2"));
        assert!(!dl_dir.join("src_VK_10_20_k2").exists());
        assert!(app.is_downloaded("src:VK:-47_81_a"));
        assert!(app.is_downloaded("src:VK:47_81_a"));

        // Raw index with duplicate alias files: deleting one alias cleans up both files.
        let dup_entries = vec![
            DownloadEntry {
                track: track("src:VK:55_66_k2"),
                file: "src_VK_55_66_k2".into(),
                ext: Some("mp3".into()),
                bytes: 4,
                at: 200,
            },
            DownloadEntry {
                track: track("mfb:src:VK:55_66_k1"),
                file: "src_VK_55_66_k1".into(),
                ext: Some("mp3".into()),
                bytes: 4,
                at: 100,
            },
        ];
        write_file("src_VK_55_66_k2", b"abcd");
        write_file("src_VK_55_66_k1", b"efgh");
        std::fs::write(
            dir.path().join(INDEX),
            serde_json::to_vec(&dup_entries).unwrap(),
        )
        .unwrap();
        app.delete_download("mfb:src:VK:55_66_k9");
        assert!(!dl_dir.join("src_VK_55_66_k2").exists());
        assert!(!dl_dir.join("src_VK_55_66_k1").exists());
        assert!(!app.is_downloaded("src:VK:55_66_k2"));

        // Retry progress reset updates the watch channel immediately and ignores stale revs.
        let rx = app.download_progress();
        let (tok, snap) = {
            let mut q = app.inner.download_queue.lock().unwrap();
            q.enqueue(vec![track("prog")], |_| false);
            let (tok, _, _, snap) = q.next_or_stop().unwrap();
            (tok, snap)
        };
        app.publish_progress(snap);
        app.publish_fraction(tok, 0.72);
        assert!((rx.borrow().fraction - 0.72).abs() < 1e-4);
        app.publish_fraction(tok, 0.0);
        assert_eq!(rx.borrow().fraction, 0.0);
        app.cancel_all_downloads();
        app.publish_fraction(tok, 0.5);
        assert_eq!(rx.borrow().fraction, 0.0);
    }
}
