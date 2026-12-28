//! Playback in the core: queue, turning a catalog track into a byte source, the player, now-playing state.
//! The UIs only send commands (play list from index, toggle, next, previous, seek, volume) and render
//! [`NowPlaying`] plus the player clock.

mod streams;
mod versions;
pub use versions::AudioVersion;

use drx_audio::decode::Decoder;
use drx_audio::hls::{Fetcher, HlsOpener, parse_media_playlist};
use drx_audio::player::{PlaybackClock, Player, PlayerEvent};
use drx_audio::source::{CachedSource, RangeOpener};
use drx_catalog::model::Track;
use drx_core::http::{Http, Method};
use drx_resolver::parallel::PickMode;
use drx_resolver::provider::{
    AudioProvider, AudioQuery, AudioStream, ProviderId, ProviderMatch,
};
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::watch;

/// The cable output's settings.
#[derive(Default, Clone)]
pub struct CableCfg {
    pub device: Option<String>,
    pub eq: Option<drx_audio::dsp::EqProfile>,
    pub drive: f32,
    pub gain_db: f32,
}

/// A track the player can start: catalog metadata plus where its audio is (when already known).
#[derive(Debug, Clone, PartialEq)]
pub struct Playable {
    pub track: Track,
    /// Direct stream URL (VK gives one with the track). None: the resolver has to find audio (milestone 5).
    pub url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NowPlaying {
    pub track: Option<Track>,
    pub index: Option<usize>,
    pub playing: bool,
    pub error: Option<String>,
    /// The next tracks of the queue (up to 5), for «Далее».
    pub upcoming: Vec<Track>,
    /// Lyrics of the current track, when found (LRCLIB).
    pub lyrics: Option<Arc<drx_lyrics::Lyrics>>,
    pub shuffle: bool,
    pub repeat: Repeat,
    /// Moves on every change of the queue (the queue panel redraws on it).
    pub queue_rev: u64,
}

/// Repeat mode (Media3 REPEAT_MODE_*: the numbers are the phone's `repeatMode` setting).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Repeat {
    #[default]
    Off = 0,
    One = 1,
    All = 2,
}

impl Repeat {
    pub fn from_i32(v: i32) -> Repeat {
        match v {
            1 => Repeat::One,
            2 => Repeat::All,
            _ => Repeat::Off,
        }
    }
    /// The next mode of the repeat button: off → all → one → off (as Android's player).
    pub fn next(self) -> Repeat {
        match self {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        }
    }
}

/// Shuffles in place (xorshift seeded by the clock: no random crate needed for a queue).
pub(crate) fn shuffle_in_place<T>(v: &mut [T]) {
    let mut x = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x2545_F491_4F6C_DD1D)
        | 1;
    for i in (1..v.len()).rev() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.swap(i, (x % (i as u64 + 1)) as usize);
    }
}

/// Blocking body reader for the download thread (it is not a runtime thread, so `block_on` is fine).
struct BlockingBody {
    handle: Handle,
    resp: reqwest::Response,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for BlockingBody {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.handle.block_on(async { tokio::time::timeout(Duration::from_secs(8), self.resp.chunk()).await })
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "audio data"))? {
                Ok(Some(b)) => {
                    self.buf = b.to_vec();
                    self.pos = 0;
                }
                Ok(None) => return Ok(0),
                Err(e) => return Err(std::io::Error::other(e)),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Progressive HTTP with Range requests (MP3/M4A/WebM).
struct HttpOpener {
    http: Http,
    handle: Handle,
    url: String,
    user_agent: Option<&'static str>,
}

/// YouTube's stream hosts pace one long request to about the bitrate (~25 KB/s), but answer each ranged request at
/// full speed: 3 MB ranges give >30 MB/s download and instant buffering while keeping latency minimal.
const YT_CHUNK: u64 = 3 << 20;

struct ChunkedBody {
    opener: HttpOpener,
    pos: u64,
    total: u64,
    buf: Vec<u8>,
    at: usize,
}

fn validate_audio_response(status: u16, len: Option<u64>, content_type: Option<&str>, offset: u64) -> std::io::Result<()> {
    if !matches!(status, 200 | 206) || (offset > 0 && status != 206) {
        return Err(std::io::Error::other(format!("HTTP {status} for audio range")));
    }
    let kind = content_type.unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if len == Some(0) || kind.starts_with("text/") || kind.contains("json") || kind.contains("xml") {
        return Err(std::io::Error::other("expected an audio stream"));
    }
    Ok(())
}

impl HttpOpener {
    /// One range of the stream: (its bytes, the whole length).
    fn range(&self, from: u64, to: u64) -> std::io::Result<(Vec<u8>, Option<u64>)> {
        let mut req = self
            .http
            .client()
            .request(Method::GET, &self.url)
            .timeout(Duration::from_secs(if from==0 {8} else {30}))
            .header("Range", format!("bytes={from}-{to}"));
        if let Some(ua) = self.user_agent {
            req = req.header("User-Agent", ua);
        }
        self.handle.block_on(async move {
            let resp = req.send().await.map_err(std::io::Error::other)?;
            validate_audio_response(resp.status().as_u16(),resp.content_length(),
                resp.headers().get("content-type").and_then(|v|v.to_str().ok()),from)?;
            let total = resp
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('/').next())
                .and_then(|t| t.parse().ok());
            let limit = to - from + 1;
            if resp.content_length().is_some_and(|n| n > limit) {
                return Err(std::io::Error::other("server ignored audio range"));
            }
            let mut resp = resp;
            let mut body = Vec::with_capacity(resp.content_length().unwrap_or(0) as usize);
            while let Some(part) = resp.chunk().await.map_err(std::io::Error::other)? {
                if (body.len() + part.len()) as u64 > limit {
                    return Err(std::io::Error::other("audio range too large"));
                }
                body.extend_from_slice(&part);
            }
            if body.is_empty() { return Err(std::io::Error::other("empty audio range")); }
            Ok((body, total))
        })
    }

    fn clone_opener(&self) -> HttpOpener {
        HttpOpener {
            http: self.http.clone(),
            handle: self.handle.clone(),
            url: self.url.clone(),
            user_agent: self.user_agent,
        }
    }
}

impl Read for ChunkedBody {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.at >= self.buf.len() {
            if self.pos >= self.total {
                return Ok(0);
            }
            let to = (self.pos + YT_CHUNK).min(self.total) - 1;
            // A dropped range is asked again once (a flaky connection).
            let (b, _) = self
                .opener
                .range(self.pos, to)
                .or_else(|_| self.opener.range(self.pos, to))?;
            if b.is_empty() {
                return Ok(0);
            }
            self.pos += b.len() as u64;
            self.buf = b;
            self.at = 0;
        }
        let n = out.len().min(self.buf.len() - self.at);
        out[..n].copy_from_slice(&self.buf[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

impl RangeOpener for HttpOpener {
    fn open(&self, offset: u64) -> std::io::Result<(Option<u64>, Box<dyn Read + Send>)> {
        if self.url.contains(".googlevideo.com/") {
            let (first, total) = self.range(offset, offset + YT_CHUNK - 1)?;
            let total = total.unwrap_or(offset + first.len() as u64);
            return Ok((
                Some(total),
                Box::new(ChunkedBody {
                    opener: self.clone_opener(),
                    pos: offset + first.len() as u64,
                    total,
                    buf: first,
                    at: 0,
                }),
            ));
        }
        let mut req = self
            .http
            .client()
            .request(Method::GET, &self.url)
            .timeout(Duration::from_secs(60 * 30));
        if offset > 0 {
            req = req.header("Range", format!("bytes={offset}-"));
        }
        if let Some(ua) = self.user_agent {
            req = req.header("User-Agent", ua);
        }
        // send() must run inside the runtime: reqwest creates its timeout timer when the request is made.
        let resp = self
            .handle
            .block_on(async move { tokio::time::timeout(Duration::from_secs(6),req.send()).await })
            .map_err(|_|std::io::Error::new(std::io::ErrorKind::TimedOut, "audio headers"))?
            .map_err(std::io::Error::other)?;
        validate_audio_response(resp.status().as_u16(), resp.content_length(),
            resp.headers().get("content-type").and_then(|v|v.to_str().ok()),offset)?;
        let total = if offset == 0 {
            resp.content_length()
        } else {
            resp.headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.rsplit('/').next())
                .and_then(|t| t.parse().ok())
        };
        Ok((
            total,
            Box::new(BlockingBody {
                handle: self.handle.clone(),
                resp,
                buf: Vec::new(),
                pos: 0,
            }),
        ))
    }
}

struct HttpFetcher {
    http: Http,
    handle: Handle,
    user_agent: Option<&'static str>,
}

impl Fetcher for HttpFetcher {
    fn get(&self, url: &str) -> std::io::Result<Vec<u8>> {
        let mut req = self.http.client().request(Method::GET, url).timeout(Duration::from_secs(8));
        if let Some(ua) = self.user_agent {
            req = req.header("User-Agent", ua);
        }
        self.handle.block_on(async {
            let r = req.send().await.map_err(std::io::Error::other)?;
            if !r.status().is_success() {
                return Err(std::io::Error::other(format!("HTTP {}", r.status())));
            }
            r.bytes()
                .await
                .map(|b| b.to_vec())
                .map_err(std::io::Error::other)
        })
    }
}

// Only a successfully opened decoder is eligible for caching, gapless or crossfade.
type Source = (Decoder, f32);

/// The next track got ready before the current one ends (Android: ExoPlayer's gapless playlist and the crossfade
/// trigger in MusicService.scheduleCrossfade).
struct Prep {
    /// The player track it follows.
    after: drx_audio::player::TrackId,
    index: usize,
    track_id: String,
    /// Crossfade into it (else a gapless start).
    fade: bool,
    /// Gapless: the player track queued in the mixer.
    queued: Option<drx_audio::player::TrackId>,
    /// Crossfade: the opened source, waiting for its moment.
    ready: Option<Source>,
}

/// How tracks follow each other (settings).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transitions {
    /// Crossfade length, seconds; 0 = off.
    pub crossfade_s: f32,
    /// No crossfade between tracks of one album (crossfadeGapless).
    pub album_gapless: bool,
}

pub(crate) fn cache_name(id: &str) -> String {
    // Distinct URLs, dashes and underscores must never alias the same file.
    // Keep private access keys out of names and stay under Windows path limits.
    use sha2::{Digest, Sha256};
    format!("track-{:x}", Sha256::digest(id.as_bytes()))
}

pub(crate) struct Playback {
    http: Http,
    handle: Handle,
    cache_dir: PathBuf,
    player: Mutex<Option<Arc<Player>>>,
    queue: Mutex<(Vec<Playable>, usize)>,
    /// The queue in its own order while shuffle is on (to go back to it).
    original: Mutex<Option<Vec<Playable>>>,
    current_id: Mutex<Option<drx_audio::player::TrackId>>,
    /// A seek on a track not started yet (restored after launch): (its id, where), used when it starts.
    start_at: Mutex<Option<(String, f64)>>,
    pub now: Arc<watch::Sender<NowPlaying>>,
    volume: Mutex<f32>,
    /// A track that cannot start: go on to the next one (Android autoSkipNextOnError) instead of stopping.
    pub skip_on_error: std::sync::atomic::AtomicBool,
    /// Tracks skipped in a row for errors (a run of them stops: the network is likely down).
    skipped: std::sync::atomic::AtomicU32,
    /// Generation counter: incremented on every start_index; stale threads check this before playing.
    pub(crate) personal: watch::Sender<u64>,
    waiting_for_more: std::sync::atomic::AtomicBool,
    epoch: std::sync::atomic::AtomicU64,
    // Serialise only the mixer handoff. No stream or decoder I/O under this lock.
    handoff: Mutex<()>,
    prefetch: Mutex<Option<tokio::task::JoinHandle<()>>>,
    hint: Mutex<Option<streams::Hint>>,
    // The failed match of a mid-track retry. One recovery per start.
    recovering: std::sync::atomic::AtomicBool,
    /// Downloaded tracks: track id → (file, format hint). Played from disk, no network.
    pub downloaded: Mutex<std::collections::HashMap<String, (PathBuf, Option<String>)>>,
    /// The sleep timer's fade (0..1) on top of the volume.
    fade: Mutex<f32>,
    /// Audio providers for tracks without a URL (the resolver asks them all at once).
    pub providers: Mutex<Vec<Arc<dyn AudioProvider>>>,
    /// The music database: stored matches (`audio_fallback_match`, shared with Android) are tried before a search.
    pub store: Mutex<Option<drx_core::store::Store>>,
    pick_mode: Mutex<(PickMode, bool)>,
    stream_revision: std::sync::atomic::AtomicU64,
    // Manual choices invalidate pending writes, without interrupting an unrelated song or download.
    choice_revision: Arc<std::sync::atomic::AtomicU64>,
    resolved_streams: Mutex<std::collections::HashMap<String, streams::Cached>>,
    /// Loudness normalisation of YouTube streams (audioNormalization).
    pub normalize: std::sync::atomic::AtomicBool,
    transitions: Mutex<Transitions>,
    /// The sleep timer waits for the track's end: the next one must not start on its own.
    pub hold_next: std::sync::atomic::AtomicBool,
    prep: Mutex<Option<Prep>>,
    /// Equaliser profile and balance, set again when the device opens.
    effects: Mutex<(Option<drx_audio::dsp::EqProfile>, f32)>,
    /// The second output: device id, its equaliser, distortion 0..1, loudness in dB.
    cable: Mutex<CableCfg>,
    /// Lyrics sources switched on: (LrcLib, KuGou) — enableLrclib / enableKugou.
    pub lyrics_sources: Mutex<drx_lyrics::Sources>,
}

impl Playback {
    pub fn new(http: Http, handle: Handle, cache_dir: PathBuf) -> Arc<Self> {
        let pb = Arc::new(Self {
            http,
            handle,
            cache_dir,
            player: Mutex::new(None),
            queue: Mutex::new((Vec::new(), 0)),
            original: Mutex::new(None),
            current_id: Mutex::new(None),
            start_at: Mutex::new(None),
            now: Arc::new(watch::channel(NowPlaying::default()).0),
            volume: Mutex::new(0.8),
            fade: Mutex::new(1.0),
            downloaded: Mutex::new(std::collections::HashMap::new()),
            skip_on_error: std::sync::atomic::AtomicBool::new(false),
            skipped: std::sync::atomic::AtomicU32::new(0),
            personal: watch::channel(0).0,
            waiting_for_more: std::sync::atomic::AtomicBool::new(false),
            epoch: std::sync::atomic::AtomicU64::new(0),
            handoff: Mutex::default(),
            prefetch: Mutex::default(),
            hint: Mutex::default(),
            recovering: std::sync::atomic::AtomicBool::new(false),
            providers: Mutex::new(Vec::new()),
            store: Mutex::new(None),
            stream_revision: std::sync::atomic::AtomicU64::new(0),
            pick_mode: Mutex::new((PickMode::Auto, false)),
            choice_revision: Arc::default(),
            resolved_streams: Mutex::new(std::collections::HashMap::new()),
            normalize: std::sync::atomic::AtomicBool::new(true),
            transitions: Mutex::new(Transitions {
                crossfade_s: 0.0,
                album_gapless: true,
            }),
            hold_next: std::sync::atomic::AtomicBool::new(false),
            prep: Mutex::new(None),
            effects: Mutex::new((None, 0.0)),
            cable: Mutex::new(CableCfg::default()),
            lyrics_sources: Mutex::new(drx_lyrics::Sources::default()),
        });
        pb.prune_audio_cache(500 * 1024 * 1024);
        pb
    }

    /// Keeps audio cache directory bounded to at most `max_bytes` (default: 500 MB).
    pub fn prune_audio_cache(&self, max_bytes: u64) {
        let dir = self.cache_dir.join("audio");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
        let mut total = 0u64;
        for entry in rd.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    let len = meta.len();
                    total += len;
                    let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
                    files.push((entry.path(), len, mtime));
                }
            }
        }
        if total > max_bytes {
            // Oldest modified first
            files.sort_by_key(|f| f.2);
            for (path, len, _) in files {
                if total <= max_bytes {
                    break;
                }
                if std::fs::remove_file(&path).is_ok() {
                    total = total.saturating_sub(len);
                }
            }
        }
    }

    pub fn set_transitions(&self, t: Transitions) {
        *self.transitions.lock().expect("transitions") = t;
        self.drop_prep();
    }

    /// Equaliser (None = flat) and stereo balance −1..1.
    pub fn set_effects(&self, eq: Option<drx_audio::dsp::EqProfile>, balance: f32) {
        if let Some(p) = self.player.lock().expect("player lock").as_ref() {
            p.set_effects(eq.as_ref(), balance);
        }
        *self.effects.lock().expect("effects") = (eq, balance);
    }

    /// The cable output (a virtual audio cable next to the speakers): its device and its own sound.
    pub fn set_cable(&self, cfg: CableCfg) {
        if let Some(p) = self.player.lock().expect("player lock").as_ref() {
            p.set_cable_fx(cfg.eq.as_ref(), cfg.drive, cfg.gain_db);
            p.set_cable_device(cfg.device.as_deref());
        }
        *self.cable.lock().expect("cable") = cfg;
    }

    /// Forgets the prepared next track (the queue or the settings changed, or another track was asked for).
    fn drop_prep(&self) {
        let old = self.prep.lock().expect("prep").take();
        if old.is_some_and(|p| p.queued.is_some())
            && let Some(pl) = self.player.lock().expect("player lock").as_ref()
        {
            pl.drop_queued();
        }
    }

    /// The queue index that follows the playing one on its own, if any.
    fn natural_next(&self) -> Option<(usize, Playable, Playable)> {
        let q = self.queue.lock().expect("queue");
        let (i, len) = (q.1, q.0.len());
        let next = match self.now.borrow().repeat {
            // The same track again: its stream is still being written; started anew at the end.
            Repeat::One => None,
            Repeat::All if i + 1 >= len => (len > 1).then_some(0),
            _ => (i + 1 < len).then_some(i + 1),
        }?;
        Some((next, q.0.get(i)?.clone(), q.0[next].clone()))
    }

    /// Watches the end of the playing track: opens the next one ahead of time and queues it for a gapless start,
    /// or starts the crossfade into it at the right moment.
    fn watch_transitions(me: std::sync::Weak<Self>, player: Arc<Player>) {
        use std::sync::atomic::Ordering::Relaxed;
        loop {
            std::thread::sleep(Duration::from_millis(200));
            let Some(this) = me.upgrade() else { return };
            let Some(cur) = *this.current_id.lock().expect("current") else {
                continue;
            };
            let c = this.clock();
            if c.track != Some(cur) || !c.playing {
                continue;
            }
            let d = match c.duration_s {
                Some(d) if d > 0.0 => d,
                _ => {
                    let q = this.queue.lock().expect("queue");
                    q.0.get(q.1)
                        .and_then(|it| {
                            (it.track.duration_ms > 0)
                                .then_some(it.track.duration_ms as f64 / 1000.0)
                        })
                        .unwrap_or(0.0)
                }
            };
            if d <= 0.0 {
                continue;
            }
            let rem = d - c.position_s;
            if this.hold_next.load(Relaxed) {
                this.drop_prep();
                continue;
            }
            let t = *this.transitions.lock().expect("transitions");
            // Most of a track needs no queue clones or album comparisons.
            if rem > t.crossfade_s.max(0.0) as f64 + 20.0 {
                if this.prep.lock().expect("prep").is_some() { this.drop_prep(); }
                continue;
            }
            let generation = this.epoch.load(Ordering::Acquire);
            let Some((ni, cur_item, next)) = this
                .natural_next()
                .filter(|(_, c, n)| c.track.id != n.track.id)
            else {
                this.drop_prep();
                continue;
            };
            let album = |p: &Playable| {
                p.track
                    .album
                    .as_ref()
                    .map(|a| a.name.to_lowercase())
                    .filter(|a| !a.is_empty())
            };
            let same_album = album(&cur_item).is_some() && album(&cur_item) == album(&next);
            let cf = t.crossfade_s as f64;
            let fade = cf > 0.0 && d > cf + 2.0 && !(t.album_gapless && same_album);
            let fits = |p: &Prep| {
                p.after == cur && p.index == ni && p.track_id == next.track.id && p.fade == fade
            };
            let have = this.prep.lock().expect("prep").as_ref().map(fits);
            match have {
                Some(true) => {}
                stale => {
                    if stale.is_some() {
                        this.drop_prep();
                    }
                    // Opened 20 s ahead: enough for a slow resolver, little wasted when skipped.
                    if rem > (if fade { cf } else { 0.0 }) + 20.0 {
                        continue;
                    }
                    {
                    let _gate = this.handoff.lock().expect("playback handoff");
                    if this.epoch.load(Ordering::Acquire) != generation
                        || *this.current_id.lock().expect("current") != Some(cur)
                        || !this.natural_next().is_some_and(|(idx,_,n)|idx==ni && n.track.id==next.track.id)
                        || !this.now.borrow().playing { continue; }
                    *this.prep.lock().expect("prep") = Some(Prep {
                        after: cur,
                        index: ni,
                        track_id: next.track.id.clone(),
                        fade,
                        queued: None,
                        ready: None,
                    });
                    }
                    let opened = this.source_for(&next, generation, None, true);
                    let _gate = this.handoff.lock().expect("playback handoff");
                    if this.epoch.load(Ordering::Acquire) != generation {continue;}
                    let mut prep = this.prep.lock().expect("prep");
                    let Some(p) = prep.as_mut().filter(|p| fits(p)) else {
                        continue;
                    };
                    match opened {
                        Ok(src) if fade => p.ready = Some(src),
                        Ok((decoder, gain)) => match player.queue_decoded(decoder, gain) {
                            Ok(id) => p.queued = Some(id),
                            Err(e) => tracing::info!("next track not queued: {e}"),
                        },
                        // Left for the usual start at the end (which may skip it).
                        Err(e) => tracing::info!("next track not opened ahead: {e}"),
                    }
                    continue;
                }
            }
            if fade && rem <= cf {
                let _gate = this.handoff.lock().expect("playback handoff");
                if this.epoch.load(Ordering::Acquire) != generation {continue;}
                let ready = this
                    .prep
                    .lock()
                    .expect("prep")
                    .as_mut()
                    .and_then(|p| p.ready.take());
                if let Some((decoder, gain)) = ready {
                    *this.prep.lock().expect("prep") = None;
                    match player.crossfade_decoded(decoder, gain, cf as f32) {
                        Ok(id) => {
                            *this.current_id.lock().expect("current") = Some(id);
                            this.skipped.store(0, Relaxed);
                            this.recovering.store(false, Ordering::Release);
                            this.announce(ni);
                            this.trigger_prefetch();
                        }
                        Err(e) => tracing::info!("crossfade failed: {e}"),
                    }
                }
            }
        }
    }

    /// The audio device opens on first use, so an idle app does not hold it.
    fn player(self: &Arc<Self>) -> Result<Arc<Player>, String> {
        let mut p = self.player.lock().expect("player lock");
        if let Some(x) = p.as_ref() {
            return Ok(x.clone());
        }
        let player = Player::new()?;
        player.set_volume(*self.volume.lock().expect("volume") * *self.fade.lock().expect("fade"));
        {
            let fx = self.effects.lock().expect("effects");
            player.set_effects(fx.0.as_ref(), fx.1);
        }
        {
            let c = self.cable.lock().expect("cable");
            player.set_cable_fx(c.eq.as_ref(), c.drive, c.gain_db);
            player.set_cable_device(c.device.as_deref());
        }
        {
            let (me, pl) = (Arc::downgrade(self), player.clone());
            let _ = std::thread::Builder::new()
                .name("playback-next".into())
                .spawn(move || Self::watch_transitions(me, pl));
        }
        let me = Arc::downgrade(self);
        let pl = player.clone();
        std::thread::Builder::new()
            .name("playback-events".into())
            .spawn(move || {
                loop {
                    let Some(ev) = pl.next_event(Duration::from_millis(500)) else {
                        if me.strong_count() == 0 {
                            return;
                        }
                        continue;
                    };
                    let Some(this) = me.upgrade() else { return };
                    let _gate = this.handoff.lock().expect("playback handoff");
                    if let PlayerEvent::Failed { track, position_s, ref error } = ev {
                        // Only a decoder failure of the *active* voice may restart playback.
                        // A queued follower might already have taken over in the mixer.
                        if *this.current_id.lock().expect("current") != Some(track) { continue; }
                        if this.prep.lock().expect("prep").as_ref().is_some_and(|p|p.after==track && p.queued.is_some()) {continue;}
                        let (index, id) = {
                            let q=this.queue.lock().expect("queue");
                            let Some(item)=q.0.get(q.1) else {continue};
                            (q.1,item.track.id.clone())
                        };
                        let failed = this.resolved_streams.lock().expect("streams").remove(versions::key(&id)).map(|hit|hit.choice);
                        if let Some(m)=&failed && let Some(provider)=this.providers.lock().expect("providers").iter().find(|p|p.id()==m.provider) {
                            provider.invalidate(&m.track_id);
                        }
                        if this.recovering.load(Ordering::Acquire) {
                            *this.current_id.lock().expect("current") = None;
                            this.failure_locked(index, error.clone());
                        } else {
                            *this.start_at.lock().expect("start at")=Some((id,position_s));
                            this.start_locked(index, true, failed);
                        }
                        continue;
                    }
                    // The track queued for a gapless start began: it is the current one now.
                    if let PlayerEvent::Started(id) = ev {
                        let mut prep = this.prep.lock().expect("prep");
                        if prep.as_ref().is_some_and(|p| p.queued == Some(id)) {
                            let p = prep.take().expect("prep");
                            drop(prep);
                            let index = {
                                let q = this.queue.lock().expect("queue");
                                q.0.iter()
                                    .enumerate()
                                    .skip(p.index.min(q.1 + 1))
                                    .find(|(_, x)| x.track.id == p.track_id)
                                    .map_or(p.index, |(i, _)| i)
                            };
                            *this.current_id.lock().expect("current") = Some(id);
                            this.skipped.store(0, std::sync::atomic::Ordering::Relaxed);
                            this.recovering.store(false, Ordering::Release);
                            this.announce(index);
                            this.trigger_prefetch();
                        }
                    }
                    if let PlayerEvent::Ended(id) = ev {
                        let mut cur_guard = this.current_id.lock().expect("current");
                        let cur = *cur_guard;
                        // A gapless follower is queued: the mixer starts it on this very frame.
                        let follows = this
                            .prep
                            .lock()
                            .expect("prep")
                            .as_ref()
                            .is_some_and(|p| p.after == id && p.queued.is_some());
                        if cur == Some(id) && !follows {
                            *cur_guard = None;
                            drop(cur_guard);
                            // Track finished on its own: repeat one, or continue (wrapping with repeat all).
                            let (i, len) = {
                                let q = this.queue.lock().expect("queue");
                                (q.1, q.0.len())
                            };
                            let next = match this.now.borrow().repeat {
                                Repeat::One => i,
                                Repeat::All if i + 1 >= len => 0,
                                _ => i + 1,
                            };
                            this.start_locked(next, false, None);
                        }
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        *p = Some(player.clone());
        Ok(player)
    }

    pub(crate) fn set_pick_mode(&self, mode: PickMode, low: bool) {
        let mut current = self.pick_mode.lock().expect("pick mode");
        if *current != (mode, low) {
            *current = (mode, low);
            drop(current);
            self.clear_streams();
        }
    }

    pub(crate) fn clear_streams(&self) {
        self.stream_revision.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.cancel_prefetch();
        self.hint.lock().expect("stream hint").take();
        self.resolved_streams.lock().expect("streams").clear();
        self.drop_prep();
    }

    /// Hand off an opened decoder, so an empty/invalid file or the first bad
    /// segment of an HLS playlist is still a recoverable provider failure.
    fn source_for(&self, p: &Playable, generation: u64, skip: Option<&ProviderMatch>, preparing: bool) -> Result<Source, String> {
        let local = self.downloaded.lock().expect("downloaded")
            .get(crate::downloads::canonical_id(&p.track.id).as_ref()).cloned();
        if (preparing || !self.recovering.load(Ordering::Acquire)) && let Some((path, ext)) = local
            && let Ok(f) = std::fs::File::open(&path)
            && let Ok(decoder) = Decoder::open(f, static_ext(ext.as_deref()))
        {
            return Ok((decoder, 1.0));
        }
        let current = || self.epoch.load(Ordering::Acquire) == generation
            && (!preparing || self.prep.lock().expect("prep").as_ref().is_some_and(|next| next.track_id==p.track.id));
        self.resolve_while(p, current, skip, |stream, gain| {
            if !current() { return Err("cancelled".into()); }
            // One writer per decoder, including rapid skips/retries of the same id.
            static OPEN_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let file = self.cache_dir.join("audio").join(format!("play-{}-{}.tmp",std::process::id(),OPEN_ID.fetch_add(1,Ordering::Relaxed)));
            let result = self.open_stream(stream, gain, &file);
            let (mut src, ext, gain) = match result {
                Ok(opened) => opened,
                Err(e) => {let _ = std::fs::remove_file(file);return Err(e);}
            };
            src.discard_on_drop();
            if !current() { return Err("cancelled".into()); }
            let decoder = Decoder::open(src, ext).map_err(|e|e.to_string())?;
            Ok((decoder, if self.normalize.load(Ordering::Relaxed) { gain } else { 1.0 }))
        })
    }

    /// Opens a track's stream, written into `file` as it comes (playback cache, or a download's file).
    pub(crate) fn stream_into(
        &self,
        p: &Playable,
        file: &std::path::Path,
        active: impl Fn() -> bool,
    ) -> Result<(CachedSource, Option<&'static str>, f32), String> {
        self.resolve_while(p, active, None, |stream, gain| self.open_stream(stream, gain, file))
    }

    fn open_stream(
        &self,
        stream: &AudioStream,
        gain: f32,
        file: &std::path::Path,
    ) -> Result<(CachedSource, Option<&'static str>, f32), String> {
        let url = stream.url.clone();
        let ua = stream.user_agent;
        if url.contains(".m3u8") {
            // VK: try the MP3 next to the HLS playlist first (as Android), else play the HLS itself.
            let mp3 = if ua == Some(drx_catalog::vk::CLIENT_USER_AGENT) { drx_catalog::vk::to_mp3_url(&url) } else { url.clone() };
            if mp3 != url {
                let opener = Arc::new(HttpOpener {
                    http: self.http.clone(),
                    handle: self.handle.clone(),
                    url: mp3,
                    user_agent: ua,
                });
                if let Ok(src) = CachedSource::start(opener, file) {
                    return Ok((src, Some("mp3"), gain));
                }
            }
            let fetcher = Arc::new(HttpFetcher {
                http: self.http.clone(),
                handle: self.handle.clone(),
                user_agent: ua,
            });
            let text =
                String::from_utf8_lossy(&fetcher.get(&url).map_err(|e| e.to_string())?).to_string();
            let playlist = parse_media_playlist(&text, &url)?;
            let opener = Arc::new(HlsOpener { fetcher, playlist });
            let src = CachedSource::start(opener, file).map_err(|e| e.to_string())?;
            return Ok((src, None, gain));
        }
        let opener = Arc::new(HttpOpener {
            http: self.http.clone(),
            handle: self.handle.clone(),
            url,
            user_agent: ua,
        });
        Ok((
            CachedSource::start(opener, file).map_err(|e| e.to_string())?,
            None,
            gain,
        ))
    }

    /// Plays `list` from `index` (the queue becomes this list).
    /// Plays `list` from `index`. With shuffle on, that track plays first and the rest follow in random order.
    pub(crate) fn begin_personal(&self) -> u64 {
        let mut ticket = 0;
        self.personal.send_modify(|g| { *g = (*g + 1) | 1; ticket = *g; });
        ticket
    }

    pub(crate) fn finish_personal(&self, ticket: u64) {
        self.personal.send_if_modified(|g| {
            if *g != ticket { return false; }
            *g += 1;
            true
        });
    }

    pub(crate) fn personal_push(self: &Arc<Self>, ticket:u64, tracks:Vec<Track>, first:bool) -> bool {
        let items:Vec<_> = tracks.into_iter().map(|track| Playable {track,url:None}).collect();
        let guard = self.personal.borrow();
        if *guard != ticket { return false; }
        if first {
            self.install_list(items,0);
        } else {
            // Serialize late arrivals with Ended / Next. A manual pause never sets this flag.
            let _gate = self.handoff.lock().expect("playback handoff");
            let next = self.queue.lock().expect("queue").0.len();
            self.append(items);
            if self.waiting_for_more.swap(false, Ordering::AcqRel) {
                self.start_locked(next,false,None);
            }
        }
        true
    }

    pub fn play_list(self: &Arc<Self>, list: Vec<Playable>, index: usize) {
        self.personal.send_modify(|g| *g = (*g | 1) + 1);
        self.install_list(list,index);
    }

    fn install_list(self: &Arc<Self>, list: Vec<Playable>, index: usize) {
        if self.now.borrow().shuffle && index < list.len() {
            let mut rest = list.clone();
            let first = rest.remove(index);
            shuffle_in_place(&mut rest);
            rest.insert(0, first);
            *self.original.lock().expect("original") = Some(list);
            *self.queue.lock().expect("queue") = (rest, 0);
            self.start_index(0);
        } else {
            *self.original.lock().expect("original") = None;
            *self.queue.lock().expect("queue") = (list, index);
            self.start_index(index);
        }
    }

    /// «Перемешать» on a page: shuffle on and the list from a random track.
    pub fn play_shuffled(self: &Arc<Self>, list: Vec<Playable>) {
        if list.is_empty() {
            return;
        }
        self.now.send_modify(|n| n.shuffle = true);
        let mut order: Vec<usize> = (0..list.len()).collect();
        shuffle_in_place(&mut order);
        self.play_list(list, order[0]);
    }

    /// Shuffle on: the current track stays, everything else is mixed. Off: the list's own order comes back, at
    /// the current track.
    pub fn set_shuffle(self: &Arc<Self>, on: bool) {
        if self.now.borrow().shuffle == on {
            return;
        }
        {
            let mut q = self.queue.lock().expect("queue");
            let mut orig = self.original.lock().expect("original");
            if on {
                if !q.0.is_empty() {
                    let mut rest = q.0.clone();
                    let cur = rest.remove(q.1.min(rest.len() - 1));
                    shuffle_in_place(&mut rest);
                    rest.insert(0, cur);
                    *orig = Some(std::mem::replace(&mut q.0, rest));
                    q.1 = 0;
                }
            } else if let Some(list) = orig.take() {
                let cur_id = q.0.get(q.1).map(|p| p.track.id.clone());
                let at = cur_id
                    .and_then(|id| list.iter().position(|p| p.track.id == id))
                    .unwrap_or(0);
                *q = (list, at);
            }
        }
        let upcoming = self.upcoming();
        self.now.send_modify(|n| {
            n.shuffle = on;
            n.upcoming = upcoming;
            n.queue_rev += 1;
            n.index = Some(self.queue.lock().expect("queue").1);
        });
    }

    pub fn set_repeat(&self, r: Repeat) {
        self.now.send_modify(|n| n.repeat = r);
    }

    /// Puts a track right after the playing one («Играть дальше»), or at the end of the queue.
    pub fn enqueue(&self, item: Playable, next: bool) {
        {
            let mut q = self.queue.lock().expect("queue");
            if q.0.is_empty() {
                q.0.push(item.clone());
            } else if next {
                let at = (q.1 + 1).min(q.0.len());
                q.0.insert(at, item.clone());
            } else {
                q.0.push(item.clone());
            }
            if let Some(o) = self.original.lock().expect("original").as_mut() {
                o.push(item);
            }
        }
        let up = self.upcoming();
        self.now.send_modify(|n| {
            n.upcoming = up;
            n.queue_rev += 1;
        });
    }

    /// Replaces what is queued after the track `current_id` (radio after the current track). If that track
    /// ended meanwhile, the new tracks follow the one playing by then.
    pub fn replace_upcoming(&self, current_id: &str, items: Vec<Playable>) {
        {
            let mut q = self.queue.lock().expect("queue");
            let at =
                q.0.iter()
                    .position(|p| p.track.id == current_id)
                    .filter(|i| *i <= q.1)
                    .unwrap_or(q.1);
            let keep = (at.max(q.1) + 1).min(q.0.len());
            q.0.truncate(keep);
            q.0.extend(items);
        }
        *self.original.lock().expect("original") = None;
        let up = self.upcoming();
        self.now.send_modify(|n| {
            n.upcoming = up;
            n.queue_rev += 1;
        });
    }

    /// The queue of the last run (PersistentQueue): shown paused; «play» starts it at `position_s`.
    pub fn restore(&self, items: Vec<Playable>, index: usize, position_s: f64) {
        if items.is_empty() {
            return;
        }
        let index = index.min(items.len() - 1);
        let track = items[index].track.clone();
        *self.queue.lock().expect("queue") = (items, index);
        *self.original.lock().expect("original") = None;
        *self.start_at.lock().expect("start at") = Some((track.id.clone(), position_s.max(0.0)));
        let up = self.upcoming();
        self.now.send_modify(|n| {
            n.track = Some(track);
            n.index = Some(index);
            n.playing = false;
            n.upcoming = up;
            n.queue_rev += 1;
        });
    }

    /// Where a track shown but not started yet will start (the restored one), else None.
    fn pending_start(&self) -> Option<f64> {
        if self.current_id.lock().expect("current").is_some() {
            return None;
        }
        let id = self.now.borrow().track.as_ref().map(|t| t.id.clone())?;
        self.start_at
            .lock()
            .expect("start at")
            .as_ref()
            .filter(|(t, _)| *t == id)
            .map(|(_, s)| *s)
    }

    /// Only clone the requested slice. The returned cursor is relative to that slice.
    pub(crate) fn queue_window(&self, before: usize, limit: usize) -> (Vec<Track>, usize, usize) {
        let q = self.queue.lock().expect("queue");
        let len = q.0.len();
        let start = if before == 0 { q.1.min(len) } else { q.1.saturating_sub(before).min(len.saturating_sub(limit)) };
        let end = start.saturating_add(limit).min(len);
        (q.0[start..end].iter().map(|p| p.track.clone()).collect(), q.1 - start, len - end)
    }

    pub(crate) fn queue_position(&self) -> (usize, usize) {
        let q = self.queue.lock().expect("queue");
        (q.1, q.0.len())
    }

    pub fn queue_snapshot(&self) -> (Vec<Track>, usize) {
        let q = self.queue.lock().expect("queue");
        (q.0.iter().map(|p| p.track.clone()).collect(), q.1)
    }

    fn queue_changed(&self) {
        let up = self.upcoming();
        let index = self.queue.lock().expect("queue").1;
        self.now.send_modify(|n| {
            if n.index.is_some() { n.index = Some(index); }
            n.upcoming = up;
            n.queue_rev += 1;
        });
    }

    /// Takes a track out of the queue (not the playing one).
    pub fn queue_remove(&self, index: usize) {
        {
            let mut q = self.queue.lock().expect("queue");
            if index >= q.0.len() || index == q.1 {
                return;
            }
            let gone = q.0.remove(index);
            if index < q.1 {
                q.1 -= 1;
            }
            if let Some(o) = self.original.lock().expect("original").as_mut()
                && let Some(i) = o.iter().position(|p| p.track.id == gone.track.id)
            {
                o.remove(i);
            }
        }
        self.queue_changed();
    }

    /// Moves a queued track to another place (the playing one keeps playing wherever it ends up).
    pub fn queue_move(&self, from: usize, to: usize) {
        {
            let mut q = self.queue.lock().expect("queue");
            let len = q.0.len();
            if from >= len || to >= len || from == to {
                return;
            }
            let item = q.0.remove(from);
            q.0.insert(to, item);
            let cur = q.1;
            q.1 = if cur == from {
                to
            } else if from < cur && to >= cur {
                cur - 1
            } else if from > cur && to <= cur {
                cur + 1
            } else {
                cur
            };
        }
        self.queue_changed();
    }

    /// The YouTube video a track plays from: its own id, or the resolver's YouTube match (None for other sources).
    pub fn youtube_id_of(&self, t: &Track) -> Option<String> {
        let key = versions::key(&t.id);
        let streams = self.resolved_streams.lock().expect("streams");
        match streams.get(key) {
            Some(s) if s.choice.provider == ProviderId::Youtube => Some(s.choice.track_id.clone()),
            None if is_youtube_video_id(key) => Some(key.to_owned()),
            _ => None,
        }
    }

    /// Adds tracks at the end of the queue (the endless radio after the last track).
    pub fn append(&self, items: Vec<Playable>) {
        if items.is_empty() {
            return;
        }
        {
            let mut q = self.queue.lock().expect("queue");
            q.0.extend(items.iter().cloned());
            if let Some(o) = self.original.lock().expect("original").as_mut() {
                o.extend(items);
            }
        }
        self.queue_changed();
    }

    /// Everything after the playing track goes.
    pub fn queue_clear_upcoming(&self) {
        self.waiting_for_more.store(false, Ordering::Release);
        self.personal.send_modify(|g| *g = (*g | 1) + 1);
        {
            let mut q = self.queue.lock().expect("queue");
            let keep = (q.1 + 1).min(q.0.len());
            q.0.truncate(keep);
        }
        *self.original.lock().expect("original") = None;
        self.queue_changed();
    }

    /// Plays the queue from `index` (a click in the queue panel).
    pub fn play_index(self: &Arc<Self>, index: usize) {
        self.start_index(index);
    }

    fn upcoming(&self) -> Vec<Track> {
        let q = self.queue.lock().expect("queue");
        q.0.iter()
            .skip(q.1 + 1)
            .take(5)
            .map(|p| p.track.clone())
            .collect()
    }

    fn start_index(self: &Arc<Self>, index: usize) {
        let _gate = self.handoff.lock().expect("playback handoff");
        self.start_locked(index, false, None);
    }

    /// The caller holds handoff. Opening the decoder is deliberately outside it.
    fn start_locked(self: &Arc<Self>, index: usize, retry: bool, failed: Option<ProviderMatch>) {
        self.waiting_for_more.store(false, Ordering::Release);
        let generation = self.epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.recovering.store(retry,Ordering::Release);
        self.cancel_prefetch();
        // A replaced queue can reuse the same index with a completely different track.
        {
            let mut prep = self.prep.lock().expect("prep");
            if let Some(p) = prep.as_mut() {
                if p.index == index && p.queued.is_some()
                    && self.queue.lock().expect("queue").0.get(index).is_some_and(|item|item.track.id == p.track_id) {
                    *prep = None;
                    drop(prep);
                    if let Ok(player) = self.player() {
                        if let Some(id) = player.play_queued() {
                            *self.current_id.lock().expect("current") = Some(id);
                            self.skipped.store(0, std::sync::atomic::Ordering::Relaxed);
                            self.announce(index);
                            self.trigger_prefetch();
                            return;
                        }
                    }
                }
            }
        }
        self.drop_prep();
        // Clear current_id BEFORE stopping so any Ended event from the stopped track is ignored
        *self.current_id.lock().expect("current") = None;
        // Stop current audio immediately so old sound does not linger while new stream is resolving
        if let Some(player) = self.player.lock().expect("player lock").as_ref() {
            player.stop();
        }
        let Some(item) = self.announce(index) else {
            self.waiting_for_more.store(true, Ordering::Release);
            return;
        };
        let this = self.clone();
        // Opening a stream does network round-trips; never on the UI thread.
        std::thread::spawn(move || this.open_and_play(item, generation, failed));
    }

    /// Makes `index` the playing entry for everyone (queue, now playing, lyrics) without touching the sound.
    fn announce(&self, index: usize) -> Option<Playable> {
        let item = {
            let mut q = self.queue.lock().expect("queue");
            if index >= q.0.len() {
                self.now.send_modify(|n| n.playing = false);
                return None;
            }
            q.1 = index;
            q.0[index].clone()
        };
        let upcoming: Vec<Track> = {
            let q = self.queue.lock().expect("queue");
            q.0.iter()
                .skip(index + 1)
                .take(5)
                .map(|p| p.track.clone())
                .collect()
        };
        self.now.send_modify(|n| {
            n.track = Some(item.track.clone());
            n.index = Some(index);
            n.playing = true;
            n.error = None;
            n.upcoming = upcoming;
            n.queue_rev += 1;
            n.lyrics = None;
        });
        // Lyrics in the background; dropped if the track changed meanwhile.
        {
            let (now, http, t) = (self.now.clone(), self.http.clone(), item.track.clone());
            let sources = *self.lyrics_sources.lock().expect("lyrics sources");
            self.handle.spawn(async move {
                let found = drx_lyrics::find_any(
                    &http,
                    &t.title,
                    t.artists.first().map(|a| a.name.as_str()).unwrap_or(""),
                    Some(t.duration_ms / 1000).filter(|d| *d > 0),
                    sources,
                )
                .await;
                if let Some(l) = found {
                    now.send_if_modified(|n| {
                        let same = n.track.as_ref().is_some_and(|x| x.id == t.id);
                        if same {
                            n.lyrics = Some(Arc::new(l));
                        }
                        same
                    });
                }
            });
        }
        Some(item)
    }

    fn open_and_play(self: &Arc<Self>, item: Playable, generation: u64, failed: Option<ProviderMatch>) {
        if self.epoch.load(Ordering::Acquire) != generation { return; }
        let source = self.source_for(&item, generation, failed.as_ref(), false);
        if self.epoch.load(Ordering::Acquire) != generation {return;}
        let ready = source.and_then(|(decoder,gain)| Ok((decoder, gain, self.player()?)));
        // A skip may have happened inside Decoder::open or while opening the device.
        // No obsolete voice can enter the mixer after a newer handoff.
        let _gate = self.handoff.lock().expect("playback handoff");
        if self.epoch.load(Ordering::Acquire) != generation {return;}
        let result = ready.and_then(|(decoder,gain,player)|{
            player.play_decoded(decoder,0.0,gain).map(|id|(id,player))
        });
        match result {
            Ok((id,player)) => {
                *self.current_id.lock().expect("current") = Some(id);
                self.skipped.store(0, Ordering::Relaxed);
                let at = self.start_at.lock().expect("start at").take()
                    .filter(|(track,_)|*track == item.track.id).map_or(0.0,|(_,at)|at);
                // Seeking is an asynchronous decoder command. Send it to this voice
                // under the gate, so it cannot jump a track selected meanwhile.
                if at > 0.5 {player.seek(at);}
                self.trigger_prefetch();
            }
            Err(e) => {
                let current=self.queue.lock().expect("queue").1;
                self.failure_locked(current, e);
            }
        }
    }

    fn failure_locked(self:&Arc<Self>, index: usize, error: String) {
        let more = {
            let q = self.queue.lock().expect("queue");
            q.1 == index && index + 1 < q.0.len()
        };
        let skip = self.skip_on_error.load(Ordering::Relaxed)
            && more && self.skipped.fetch_add(1, Ordering::Relaxed) < 5;
        self.now.send_modify(|n| {
            n.playing = skip;
            n.error = Some(error);
        });
        if skip {
            self.start_locked(index + 1, false, None);
        } else {
            self.skipped.store(0, Ordering::Relaxed);
        }
    }

    pub fn toggle(self: &Arc<Self>) {
        let _gate = self.handoff.lock().expect("playback handoff");
        // The queue restored after launch: nothing is loaded yet, «play» starts its track (where it was left).
        if self.current_id.lock().expect("current").is_none() {
            let (has, i) = {
                let q = self.queue.lock().expect("queue");
                (q.1 < q.0.len(), q.1)
            };
            let playing = self.now.borrow().playing;
            if playing {
                // A pause during slow initial buffering cancels this request.
                self.epoch.fetch_add(1,Ordering::AcqRel);
                self.cancel_prefetch();
                self.now.send_modify(|n|n.playing=false);
            } else if has {
                self.start_locked(i,false,None);
            }
            return;
        }
        let Some(p) = self.player.lock().expect("player lock").clone() else {
            return;
        };
        let playing = self.now.borrow().playing;
        if playing {
            self.cancel_prefetch();
            p.pause();
        } else {
            p.resume();
        }
        self.now.send_modify(|n| n.playing = !playing);
        if !playing { self.trigger_prefetch(); }
    }

    pub fn next(self: &Arc<Self>) {
        let (i, len) = {
            let q = self.queue.lock().expect("queue");
            (q.1 + 1, q.0.len())
        };
        // Past the end: back to the start with repeat all.
        let i = if i >= len && self.now.borrow().repeat == Repeat::All {
            0
        } else {
            i
        };
        self.start_index(i);
    }

    pub fn previous(self: &Arc<Self>) {
        // Like every player: past 3 seconds «previous» restarts the track.
        if self.clock().position_s > 3.0 {
            self.seek(0.0);
            return;
        }
        let (i, len) = {
            let q = self.queue.lock().expect("queue");
            (q.1, q.0.len())
        };
        let i = if i == 0 && self.now.borrow().repeat == Repeat::All {
            len.saturating_sub(1)
        } else {
            i.saturating_sub(1)
        };
        self.start_index(i);
    }

    pub fn seek(&self, secs: f64) {
        let loaded = self.current_id.lock().expect("current").is_some();
        match self.player.lock().expect("player lock").as_ref() {
            Some(p) if loaded => p.seek(secs),
            // Nothing loaded yet (the track shown after launch): it starts there when played.
            _ => {
                if let Some(t) = self.now.borrow().track.as_ref() {
                    *self.start_at.lock().expect("start at") = Some((t.id.clone(), secs.max(0.0)));
                }
            }
        }
    }

    pub fn set_volume(&self, v: f32) {
        *self.volume.lock().expect("volume") = v;
        let fade = *self.fade.lock().expect("fade");
        if let Some(p) = self.player.lock().expect("player lock").as_ref() {
            p.set_volume(v * fade);
        }
    }

    /// The sleep timer's fade-out: the volume times `m` (1 = as set).
    pub fn set_fade(&self, m: f32) {
        let m = m.clamp(0.0, 1.0);
        *self.fade.lock().expect("fade") = m;
        let v = *self.volume.lock().expect("volume");
        if let Some(p) = self.player.lock().expect("player lock").as_ref() {
            p.set_volume(v * m);
        }
    }

    pub fn clock(&self) -> PlaybackClock {
        match self.player.lock().expect("player lock").as_ref() {
            Some(p) => {
                let mut c = p.clock();
                // MP3 streams without a Xing header have no length until fully read: use the catalog's.
                if c.duration_s.is_none() {
                    c.duration_s = self
                        .now
                        .borrow()
                        .track
                        .as_ref()
                        .map(|t| t.duration_ms as f64 / 1000.0)
                        .filter(|d| *d > 0.0);
                }
                c
            }
            None => PlaybackClock {
                track: None,
                position_s: self.pending_start().unwrap_or(0.0),
                duration_s: self
                    .now
                    .borrow()
                    .track
                    .as_ref()
                    .map(|t| t.duration_ms as f64 / 1000.0)
                    .filter(|d| *d > 0.0),
                playing: false,
                at: std::time::Instant::now(),
            },
        }
    }
}

use crate::songs::is_youtube_video_id;

/// A format hint as the decoder takes it.
fn static_ext(ext: Option<&str>) -> Option<&'static str> {
    match ext? {
        "mp3" => Some("mp3"),
        "m4a" => Some("m4a"),
        "mp4" => Some("mp4"),
        "webm" => Some("webm"),
        "ogg" => Some("ogg"),
        "opus" => Some("opus"),
        "flac" => Some("flac"),
        _ => None,
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;

    #[test]
    fn rejects_empty_text_and_ignored_seek_responses_before_caching() {
        for (status, len, mime, from) in [
            (204,None,None,0),
            (200,Some(0),Some("audio/webm"),0),
            (200,Some(30),Some(" TeXt/HTML; charset=utf-8"),0),
            (200,None,Some("text/plain"),0),
            (206,None,Some("application/problem+JSON"),0),
            (206,None,Some("application/xml; charset=utf-8"),0),
            (200,Some(30),Some("audio/mpeg"),8),
        ] {assert!(validate_audio_response(status,len,mime,from).is_err());}
        assert!(validate_audio_response(200,None,None,0).is_ok());
        assert!(validate_audio_response(206,Some(10),Some("application/octet-stream"),50).is_ok());
    }

    #[test]
    fn shuffle_keeps_every_item() {
        let mut v: Vec<u32> = (0..200).collect();
        shuffle_in_place(&mut v);
        assert_ne!(v, (0..200).collect::<Vec<_>>());
        v.sort();
        assert_eq!(v, (0..200).collect::<Vec<_>>());
    }

    #[test]
    fn repeat_button_cycles_like_android() {
        assert_eq!(Repeat::Off.next(), Repeat::All);
        assert_eq!(Repeat::All.next(), Repeat::One);
        assert_eq!(Repeat::One.next(), Repeat::Off);
        assert_eq!(Repeat::from_i32(2), Repeat::All);
        assert_eq!(Repeat::from_i32(7), Repeat::Off);
    }
}

#[cfg(test)]
mod id_tests {
    #[test]
    fn youtube_video_ids() {
        assert!(super::is_youtube_video_id("GAqvJ6FhllE"));
        assert!(super::is_youtube_video_id("_LU6OTVCgvw"));
        assert!(!super::is_youtube_video_id("src:VK:1_2"));
        assert!(!super::is_youtube_video_id("SP_30F1234"));
        assert!(!super::is_youtube_video_id("MPREb_0Cabcdef"));
    }
}
