//! A seekable byte source over a network stream, backed by a cache file on disk.
//!
//! One background thread downloads into the file; the decoder reads from the file and waits for bytes that are not
//! there yet. A seek far ahead of the download restarts it at the new place (HTTP range request), so seeking in a
//! long track does not wait for everything before it. Whole tracks never sit in memory (Android keeps VK tracks in
//! RAM; on the PC that would break Mini's budget).
//!
//! The network side is abstracted as [`RangeOpener`], implemented by the app with the core HTTP client; it also
//! handles expired URLs (re-resolve and retry), which Android does 15 minutes before expiry.

use crate::decode::ByteSource;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Opens the stream at a byte offset. Returns the total length when known and a reader from that offset.
pub trait RangeOpener: Send + Sync + 'static {
    fn open(&self, offset: u64) -> std::io::Result<(Option<u64>, Box<dyn Read + Send>)>;
}

/// Restart the download when a read lands this far beyond what is downloaded.
const RESTART_DISTANCE: u64 = 256 * 1024;
const CHUNK: usize = 128 * 1024;

#[derive(Default)]
struct State {
    /// Downloaded byte ranges, sorted, non-overlapping, merged.
    ranges: Vec<(u64, u64)>,
    total: Option<u64>,
    /// Where the downloader currently writes.
    head: u64,
    restart_at: Option<u64>,
    error: Option<String>,
    stop: bool,
    discard_after_close: Option<PathBuf>,
}

impl State {
    fn add(&mut self, start: u64, end: u64) {
        if end <= start {
            return;
        }
        // Sequential streaming needs no sort or allocation after the first chunk.
        if let Some(last) = self.ranges.last_mut()
            && last.1 == start
        {
            last.1 = end;
            return;
        }
        let a = self.ranges.partition_point(|&(_, end0)| end0 < start);
        let b = self.ranges.partition_point(|&(start0, _)| start0 <= end);
        if a == b {
            self.ranges.insert(a, (start, end));
        } else {
            self.ranges[a] = (self.ranges[a].0.min(start), self.ranges[b - 1].1.max(end));
            self.ranges.drain(a + 1..b);
        }
    }
    /// Bytes available at `pos` (0 if `pos` is not downloaded yet).
    fn available(&self, pos: u64) -> u64 {
        self.ranges
            .iter()
            .find(|&&(s, e)| s <= pos && pos < e)
            .map(|&(_, e)| e - pos)
            .unwrap_or(0)
    }
    fn complete(&self) -> bool {
        self.total == Some(0)
            || matches!((self.total, self.ranges.first()), (Some(t), Some(&(0, e))) if e >= t)
    }
    /// First byte at or after `from` that is not downloaded.
    fn next_gap(&self, from: u64) -> u64 {
        let mut p = from;
        for &(s, e) in &self.ranges {
            if s <= p && p < e {
                p = e;
            }
        }
        p
    }
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
}

// Both the file reader and the writer own a reference. Windows may keep a
// deleted path busy until the last handle closes. Never join network I/O on skip.
impl Drop for Shared {
    fn drop(&mut self) {
        if let Some(path) = self
            .state
            .get_mut()
            .unwrap_or_else(|p| p.into_inner())
            .discard_after_close
            .take()
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The decoder-side handle.
pub struct CachedSource {
    file: File,
    pos: u64,
    shared: Arc<Shared>,
    path: PathBuf,
    discard: bool,
}

impl CachedSource {
    /// Starts downloading into `cache_file` and returns a reader. The first open happens before returning, so the
    /// total length (needed by some demuxers) is known.
    pub fn start(opener: Arc<dyn RangeOpener>, cache_file: &Path) -> std::io::Result<Self> {
        if let Some(dir) = cache_file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let (total, first) = opener.open(0)?;
        let writer = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(cache_file)?;
        let reader = File::open(cache_file)?;
        if let Some(t) = total {
            writer.set_len(t)?;
        }
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                total,
                ..Default::default()
            }),
            cv: Condvar::new(),
        });
        let s2 = shared.clone();
        std::thread::Builder::new()
            .name("audio-download".into())
            .spawn(move || download(opener, writer, first, &s2))?;
        Ok(Self {
            file: reader,
            pos: 0,
            shared,
            path: cache_file.to_path_buf(),
            discard: false,
        })
    }

    /// True when the whole stream is in the cache file.
    pub fn is_complete(&self) -> bool {
        self.shared.state.lock().expect("source lock").complete()
    }

    /// The download's failure, if it stopped on one.
    pub fn error(&self) -> Option<String> {
        self.shared.state.lock().expect("source lock").error.clone()
    }

    /// Bytes downloaded from the start, and the total when known.
    pub fn progress(&self) -> (u64, Option<u64>) {
        let st = self.shared.state.lock().expect("source lock");
        (
            st.ranges.first().filter(|r| r.0 == 0).map_or(0, |r| r.1),
            st.total,
        )
    }

    /// Playback uses private scratch files for seeking. Downloads retain their files.
    pub fn discard_on_drop(&mut self) {
        self.discard = true;
    }

    pub fn cache_path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CachedSource {
    fn drop(&mut self) {
        let mut st = self.shared.state.lock().expect("source lock");
        st.stop = true;
        if self.discard {
            st.discard_after_close = Some(std::mem::take(&mut self.path));
        }
        self.shared.cv.notify_all();
    }
}

fn download(
    opener: Arc<dyn RangeOpener>,
    mut file: File,
    first: Box<dyn Read + Send>,
    shared: &Shared,
) {
    let mut reader = first;
    let mut offset = 0u64;
    let mut buf = vec![0u8; CHUNK];
    loop {
        // Fill from `offset` until the stream ends, a restart is requested, or we stop.
        let mut restart = None;
        let requested_at = offset;
        loop {
            {
                let mut st = shared.state.lock().expect("source lock");
                if st.stop || st.complete() {
                    return;
                }
                if let Some(r) = st.restart_at.take() {
                    restart = Some(r);
                    break;
                }
                st.head = offset;
            }
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    let mut st = shared.state.lock().expect("source lock");
                    st.error = Some(e.to_string());
                    shared.cv.notify_all();
                    return;
                }
            };
            if shared.state.lock().expect("source lock").stop {
                return;
            }
            if file.write_all(&buf[..n]).is_err() {
                let mut st = shared.state.lock().expect("source lock");
                st.error = Some("cache write failed".into());
                shared.cv.notify_all();
                return;
            }
            let mut st = shared.state.lock().expect("source lock");
            let Some(end) = offset.checked_add(n as u64) else {
                st.error = Some("invalid stream length".into());
                shared.cv.notify_all();
                return;
            };
            st.add(offset, end);
            offset = end;
            shared.cv.notify_all();
        }
        // Decide where to continue: the requested place, or the first gap after the start.
        let next = {
            let mut st = shared.state.lock().expect("source lock");
            if st.stop {
                return;
            }
            if restart.is_none()
                && offset == requested_at
                && !st.complete()
                && st.total.is_none_or(|t| offset < t)
            {
                st.error = Some("audio stream returned no bytes".into());
                shared.cv.notify_all();
                return;
            }
            if st.total.is_none() && restart.is_none() {
                // Unknown length and the stream ended: that was everything.
                st.total = Some(offset);
            }
            if st.complete() {
                shared.cv.notify_all();
                return;
            }
            let from = restart.unwrap_or(0);
            let gap = st.next_gap(from);
            st.head = match st.total {
                Some(t) if gap >= t => st.next_gap(0),
                _ => gap,
            };
            st.head
        };
        match file
            .seek(SeekFrom::Start(next))
            .and_then(|_| opener.open(next))
        {
            Ok((size, r)) => {
                let mut st = shared.state.lock().expect("source lock");
                if st.stop {
                    return;
                }
                if let Some(t) = size {
                    if st.total.is_some_and(|len| len != t) || next > t {
                        st.error = Some("stream length changed during seek".into());
                        shared.cv.notify_all();
                        return;
                    }
                    st.total = Some(t);
                }
                reader = r;
                offset = next;
            }
            Err(e) => {
                let mut st = shared.state.lock().expect("source lock");
                st.error = Some(e.to_string());
                shared.cv.notify_all();
                return;
            }
        }
    }
}

impl Read for CachedSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let avail = {
            let mut st = self.shared.state.lock().expect("source lock");
            loop {
                if let Some(t) = st.total
                    && self.pos >= t
                {
                    return Ok(0);
                }
                let a = st.available(self.pos);
                if a > 0 {
                    break a;
                }
                if let Some(e) = &st.error {
                    return Err(std::io::Error::other(e.clone()));
                }
                let far = self.pos > st.head.saturating_add(RESTART_DISTANCE)
                    || self.pos < st.head.saturating_sub(CHUNK as u64) && !st.complete();
                if far && st.restart_at.is_none() {
                    st.restart_at = Some(self.pos - self.pos % CHUNK as u64);
                }
                let (g, _) = self
                    .shared
                    .cv
                    .wait_timeout(st, Duration::from_millis(500))
                    .expect("source lock");
                st = g;
            }
        };
        let n = (buf.len() as u64).min(avail) as usize;
        self.file.seek(SeekFrom::Start(self.pos))?;
        let got = self.file.read(&mut buf[..n])?;
        self.pos += got as u64;
        Ok(got)
    }
}

impl Seek for CachedSource {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let total = self.shared.state.lock().expect("source lock").total;
        let new = match pos {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => total
                .ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::Unsupported, "length unknown")
                })?
                .checked_add_signed(d),
        };
        self.pos = new.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid seek position")
        })?;
        Ok(self.pos)
    }
}

impl ByteSource for CachedSource {
    fn byte_len(&self) -> Option<u64> {
        self.shared.state.lock().expect("source lock").total
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    const WAIT_TIMEOUT: Duration = Duration::from_secs(2);

    /// Serves bytes from memory in small slow chunks; counts opens.
    struct Slow {
        data: Arc<Vec<u8>>,
        opens: Arc<AtomicUsize>,
    }
    struct SlowReader {
        data: Arc<Vec<u8>>,
        pos: usize,
    }
    impl Read for SlowReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_millis(2));
            let n = buf.len().min(16 * 1024).min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }
    impl RangeOpener for Slow {
        fn open(&self, offset: u64) -> std::io::Result<(Option<u64>, Box<dyn Read + Send>)> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            Ok((
                Some(self.data.len() as u64),
                Box::new(SlowReader {
                    data: self.data.clone(),
                    pos: offset as usize,
                }),
            ))
        }
    }

    fn data(n: usize) -> Arc<Vec<u8>> {
        Arc::new((0..n).map(|i| (i * 31 % 251) as u8).collect())
    }

    #[test]
    fn reads_everything_in_order() {
        let d = data(1_000_000);
        let dir = tempfile::tempdir().unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let mut s = CachedSource::start(
            Arc::new(Slow {
                data: d.clone(),
                opens: opens.clone(),
            }),
            &dir.path().join("a"),
        )
        .unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        assert_eq!(out, *d);
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn far_seek_restarts_download_there() {
        let d = data(20_000_000);
        let dir = tempfile::tempdir().unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let mut s = CachedSource::start(
            Arc::new(Slow {
                data: d.clone(),
                opens: opens.clone(),
            }),
            &dir.path().join("b"),
        )
        .unwrap();
        s.seek(SeekFrom::Start(15_000_000)).unwrap();
        let mut buf = vec![0u8; 100_000];
        let t = std::time::Instant::now();
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &d[15_000_000..15_100_000]);
        assert!(
            t.elapsed() < Duration::from_secs(3),
            "did not wait for the whole prefix: {:?}",
            t.elapsed()
        );
        assert!(opens.load(Ordering::SeqCst) >= 2);
        // Going back to the start still works (the gap gets filled).
        s.seek(SeekFrom::Start(0)).unwrap();
        let mut head = vec![0u8; 50_000];
        s.read_exact(&mut head).unwrap();
        assert_eq!(&head[..], &d[..50_000]);
    }

    struct Gate {
        state: Mutex<(bool, bool)>,
        cv: Condvar,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new((false, false)),
                cv: Condvar::new(),
            })
        }

        fn enter_and_wait(&self) {
            let mut g = self.state.lock().expect("gate lock");
            if g.1 {
                return;
            }
            g.0 = true;
            self.cv.notify_all();
            let deadline = Instant::now() + WAIT_TIMEOUT;
            while !g.1 {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    break;
                }
                let (ng, _) = self.cv.wait_timeout(g, rem).expect("gate lock");
                g = ng;
            }
        }

        fn wait_entered(&self) {
            let mut g = self.state.lock().expect("gate lock");
            let deadline = Instant::now() + WAIT_TIMEOUT;
            while !g.0 {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(!rem.is_zero(), "timed out waiting for gate entry");
                let (ng, _) = self.cv.wait_timeout(g, rem).expect("gate lock");
                g = ng;
            }
        }

        fn release(&self) {
            let mut g = self.state.lock().expect("gate lock");
            g.1 = true;
            self.cv.notify_all();
        }
    }

    struct Tracker {
        active: Mutex<usize>,
        cv: Condvar,
    }

    impl Tracker {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                active: Mutex::new(0),
                cv: Condvar::new(),
            })
        }

        fn enter(&self) {
            *self.active.lock().expect("tracker lock") += 1;
        }

        fn leave(&self) {
            let mut n = self.active.lock().expect("tracker lock");
            *n -= 1;
            if *n == 0 {
                self.cv.notify_all();
            }
        }

        fn wait_idle(&self) {
            let mut n = self.active.lock().expect("tracker lock");
            let deadline = Instant::now() + WAIT_TIMEOUT;
            while *n > 0 {
                let rem = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !rem.is_zero(),
                    "timed out waiting for download readers to drop"
                );
                let (nn, _) = self.cv.wait_timeout(n, rem).expect("tracker lock");
                n = nn;
            }
        }
    }

    type Opened = std::io::Result<(Option<u64>, Box<dyn Read + Send>)>;
    struct FnOpener<F>(F);

    impl<F> RangeOpener for FnOpener<F>
    where
        F: Fn(u64) -> std::io::Result<(Option<u64>, Box<dyn Read + Send>)> + Send + Sync + 'static,
    {
        fn open(&self, offset: u64) -> std::io::Result<(Option<u64>, Box<dyn Read + Send>)> {
            (self.0)(offset)
        }
    }

    struct TestReader {
        data: Arc<Vec<u8>>,
        pos: usize,
        limit: usize,
        chunk: usize,
        fail_at_eof: Option<std::io::ErrorKind>,
        reads: Option<Arc<AtomicUsize>>,
        read_index: usize,
        gate: Option<(usize, Arc<Gate>)>,
        tracker: Arc<Tracker>,
    }

    impl TestReader {
        fn new(
            data: Arc<Vec<u8>>,
            offset: u64,
            limit: usize,
            chunk: usize,
            tracker: Arc<Tracker>,
        ) -> Self {
            tracker.enter();
            Self {
                data,
                pos: offset as usize,
                limit,
                chunk,
                fail_at_eof: None,
                reads: None,
                read_index: 0,
                gate: None,
                tracker,
            }
        }

        fn fail_at_eof(mut self, kind: std::io::ErrorKind) -> Self {
            self.fail_at_eof = Some(kind);
            self
        }

        fn count_reads(mut self, reads: Arc<AtomicUsize>) -> Self {
            self.reads = Some(reads);
            self
        }

        fn gate_on_read(mut self, read_index: usize, gate: Arc<Gate>) -> Self {
            self.gate = Some((read_index, gate));
            self
        }
    }

    impl Read for TestReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.read_index += 1;
            if let Some(reads) = &self.reads {
                reads.fetch_add(1, Ordering::SeqCst);
            }
            if let Some((trigger, gate)) = &self.gate
                && self.read_index == *trigger
            {
                gate.enter_and_wait();
            }
            if self.pos >= self.limit {
                return match self.fail_at_eof {
                    Some(kind) => Err(std::io::Error::from(kind)),
                    None => Ok(0),
                };
            }
            let n = buf.len().min(self.chunk).min(self.limit - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    impl Drop for TestReader {
        fn drop(&mut self) {
            self.tracker.leave();
        }
    }

    fn wait_for(desc: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while !cond() {
            assert!(Instant::now() < deadline, "timed out waiting for {desc}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_file_gone(path: &Path) {
        wait_for("cache file removal", || {
            matches!(
                std::fs::metadata(path),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            )
        });
        assert!(!path.exists());
    }

    fn run_with_timeout<T: Send + 'static>(
        desc: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(WAIT_TIMEOUT)
            .unwrap_or_else(|_| panic!("timed out: {desc}"))
    }

    #[test]
    fn discard_on_drop_controls_completed_file_retention() {
        let d = data(64 * 1024);
        let dir = tempfile::tempdir().unwrap();

        let keep_path = dir.path().join("keep");
        let keep_tracker = Tracker::new();
        let d_keep = d.clone();
        let t_keep = keep_tracker.clone();
        let mut keep = CachedSource::start(
            Arc::new(FnOpener(move |offset| -> Opened {
                Ok((
                    Some(d_keep.len() as u64),
                    Box::new(TestReader::new(
                        d_keep.clone(),
                        offset,
                        d_keep.len(),
                        16 * 1024,
                        t_keep.clone(),
                    )),
                ))
            })),
            &keep_path,
        )
        .unwrap();
        assert_eq!(keep.cache_path(), keep_path.as_path());
        let mut out = Vec::new();
        keep.read_to_end(&mut out).unwrap();
        assert_eq!(out, *d);
        drop(keep);
        keep_tracker.wait_idle();
        assert!(keep_path.exists());
        assert_eq!(std::fs::read(&keep_path).unwrap(), *d);

        let drop_path = dir.path().join("discard");
        let drop_tracker = Tracker::new();
        let d_drop = d.clone();
        let t_drop = drop_tracker.clone();
        let mut discard = CachedSource::start(
            Arc::new(FnOpener(move |offset| -> Opened {
                Ok((
                    Some(d_drop.len() as u64),
                    Box::new(TestReader::new(
                        d_drop.clone(),
                        offset,
                        d_drop.len(),
                        16 * 1024,
                        t_drop.clone(),
                    )),
                ))
            })),
            &drop_path,
        )
        .unwrap();
        out.clear();
        discard.read_to_end(&mut out).unwrap();
        assert_eq!(out, *d);
        discard.discard_on_drop();
        drop(discard);
        drop_tracker.wait_idle();
        wait_file_gone(&drop_path);
    }

    #[test]
    fn discard_on_drop_during_slow_write_removes_file() {
        let d = data(48 * 1024);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("discard_slow");
        let opens = Arc::new(AtomicUsize::new(0));
        let reads = Arc::new(AtomicUsize::new(0));
        let gate = Gate::new();
        let tracker = Tracker::new();

        let d_op = d.clone();
        let o_op = opens.clone();
        let r_op = reads.clone();
        let g_op = gate.clone();
        let t_op = tracker.clone();
        let mut s = CachedSource::start(
            Arc::new(FnOpener(move |offset| -> Opened {
                o_op.fetch_add(1, Ordering::SeqCst);
                Ok((
                    Some(d_op.len() as u64),
                    Box::new(
                        TestReader::new(d_op.clone(), offset, d_op.len(), 16 * 1024, t_op.clone())
                            .count_reads(r_op.clone())
                            .gate_on_read(2, g_op.clone()),
                    ),
                ))
            })),
            &path,
        )
        .unwrap();

        let mut first = vec![0u8; 16 * 1024];
        s.read_exact(&mut first).unwrap();
        assert_eq!(&first[..], &d[..16 * 1024]);

        gate.wait_entered();
        assert!(path.exists());
        s.discard_on_drop();
        drop(s);
        // Let the in-flight second read return and attempt its write after drop.
        gate.release();

        tracker.wait_idle();
        wait_file_gone(&path);
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn empty_stream_unknown_length_errors_without_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let tracker = Tracker::new();
        let empty = Arc::new(Vec::new());

        let o_op = opens.clone();
        let t_op = tracker.clone();
        let mut s = CachedSource::start(
            Arc::new(FnOpener(move |offset| -> Opened {
                o_op.fetch_add(1, Ordering::SeqCst);
                Ok((
                    None,
                    Box::new(TestReader::new(
                        empty.clone(),
                        offset,
                        0,
                        16 * 1024,
                        t_op.clone(),
                    )),
                ))
            })),
            &dir.path().join("empty_unknown"),
        )
        .unwrap();

        let (s, res) = run_with_timeout("read empty unknown-length stream", move || {
            let mut buf = [0u8; 16];
            let r = s.read(&mut buf);
            (s, r)
        });
        assert!(res.is_err());
        tracker.wait_idle();
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert!(!s.is_complete());
        assert!(s.error().is_some());
        assert_eq!(s.progress(), (0, None));
    }

    #[test]
    fn empty_stream_zero_length_returns_eof_without_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let tracker = Tracker::new();
        let empty = Arc::new(Vec::new());

        let o_op = opens.clone();
        let t_op = tracker.clone();
        let mut s = CachedSource::start(
            Arc::new(FnOpener(move |offset| -> Opened {
                o_op.fetch_add(1, Ordering::SeqCst);
                Ok((
                    Some(0),
                    Box::new(TestReader::new(
                        empty.clone(),
                        offset,
                        0,
                        16 * 1024,
                        t_op.clone(),
                    )),
                ))
            })),
            &dir.path().join("empty_zero"),
        )
        .unwrap();

        let (s, res) = run_with_timeout("read zero-length stream", move || {
            let mut buf = [0u8; 16];
            let r = s.read(&mut buf);
            (s, r)
        });
        assert_eq!(res.unwrap(), 0);
        assert_eq!(s.byte_len(), Some(0));
        tracker.wait_idle();
        assert!(s.is_complete());
        assert!(s.error().is_none());
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn truncated_stream_stops_after_reopen_without_hanging() {
        let d = data(1_000);
        let dir = tempfile::tempdir().unwrap();
        let offsets = Arc::new(Mutex::new(Vec::new()));
        let tracker = Tracker::new();

        let d_op = d.clone();
        let off_op = offsets.clone();
        let t_op = tracker.clone();
        let mut s = CachedSource::start(
            Arc::new(FnOpener(move |offset| -> Opened {
                off_op.lock().expect("offsets lock").push(offset);
                Ok((
                    Some(d_op.len() as u64),
                    Box::new(TestReader::new(
                        d_op.clone(),
                        offset,
                        200,
                        200,
                        t_op.clone(),
                    )),
                ))
            })),
            &dir.path().join("truncated"),
        )
        .unwrap();

        let (mut s, first) = run_with_timeout("read partial prefix", move || {
            let mut buf = vec![0u8; 200];
            let r = s.read_exact(&mut buf).map(|()| buf);
            (s, r)
        });
        assert_eq!(first.unwrap(), d[..200]);

        let (s, rest) = run_with_timeout("read past truncated EOF", move || {
            let mut buf = [0u8; 16];
            let r = s.read(&mut buf);
            (s, r)
        });
        assert!(rest.is_err());
        tracker.wait_idle();
        assert_eq!(*offsets.lock().expect("offsets lock"), vec![0, 200]);
        assert!(!s.is_complete());
        assert!(s.error().is_some());
        assert_eq!(s.progress(), (200, Some(1_000)));
    }

    #[test]
    fn stream_read_error_stops_without_retry() {
        let d = data(1_000);
        let dir = tempfile::tempdir().unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let tracker = Tracker::new();

        let d_op = d.clone();
        let o_op = opens.clone();
        let t_op = tracker.clone();
        let mut s = CachedSource::start(
            Arc::new(FnOpener(move |offset| -> Opened {
                o_op.fetch_add(1, Ordering::SeqCst);
                Ok((
                    Some(d_op.len() as u64),
                    Box::new(
                        TestReader::new(d_op.clone(), offset, 200, 200, t_op.clone())
                            .fail_at_eof(std::io::ErrorKind::ConnectionReset),
                    ),
                ))
            })),
            &dir.path().join("read_error"),
        )
        .unwrap();

        let (mut s, first) = run_with_timeout("read prefix before error", move || {
            let mut buf = vec![0u8; 200];
            let r = s.read_exact(&mut buf).map(|()| buf);
            (s, r)
        });
        assert_eq!(first.unwrap(), d[..200]);

        let (s, rest) = run_with_timeout("read stream error", move || {
            let mut buf = [0u8; 16];
            let r = s.read(&mut buf);
            (s, r)
        });
        assert!(rest.is_err());
        tracker.wait_idle();
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert!(!s.is_complete());
        assert!(s.error().is_some());
        assert_eq!(s.progress(), (200, Some(1_000)));
    }

    #[test]
    fn unknown_length_stream_completes_at_eof() {
        let d = data(200);
        let dir = tempfile::tempdir().unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let tracker = Tracker::new();

        let d_op = d.clone();
        let o_op = opens.clone();
        let t_op = tracker.clone();
        let mut s = CachedSource::start(
            Arc::new(FnOpener(move |offset| -> Opened {
                o_op.fetch_add(1, Ordering::SeqCst);
                Ok((
                    None,
                    Box::new(TestReader::new(
                        d_op.clone(),
                        offset,
                        d_op.len(),
                        64,
                        t_op.clone(),
                    )),
                ))
            })),
            &dir.path().join("unknown_len"),
        )
        .unwrap();

        assert_eq!(s.byte_len(), None);
        assert_eq!(
            s.seek(SeekFrom::End(-10)).unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );

        let (mut s, out) = run_with_timeout("read unknown-length stream", move || {
            let mut out = Vec::new();
            let r = s.read_to_end(&mut out).map(|_| out);
            (s, r)
        });
        assert_eq!(out.unwrap(), *d);
        tracker.wait_idle();
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert_eq!(s.byte_len(), Some(200));
        assert!(s.is_complete());
        assert!(s.error().is_none());
        assert_eq!(s.progress(), (200, Some(200)));

        assert_eq!(s.seek(SeekFrom::End(-10)).unwrap(), 190);
        let mut tail = [0u8; 10];
        s.read_exact(&mut tail).unwrap();
        assert_eq!(&tail[..], &d[190..200]);
    }

    #[test]
    fn seek_relative_end_and_bounds() {
        let d = data(1_000);
        let dir = tempfile::tempdir().unwrap();
        let tracker = Tracker::new();

        let d_op = d.clone();
        let t_op = tracker.clone();
        let mut s = CachedSource::start(
            Arc::new(FnOpener(move |offset| -> Opened {
                Ok((
                    Some(d_op.len() as u64),
                    Box::new(TestReader::new(
                        d_op.clone(),
                        offset,
                        d_op.len(),
                        256,
                        t_op.clone(),
                    )),
                ))
            })),
            &dir.path().join("seek_bounds"),
        )
        .unwrap();

        assert_eq!(s.seek(SeekFrom::Start(100)).unwrap(), 100);
        assert_eq!(s.seek(SeekFrom::Current(50)).unwrap(), 150);
        assert_eq!(s.seek(SeekFrom::Current(-30)).unwrap(), 120);
        assert_eq!(s.read(&mut []).unwrap(), 0);
        assert_eq!(s.stream_position().unwrap(), 120);

        let mut buf = [0u8; 10];
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &d[120..130]);
        assert_eq!(s.stream_position().unwrap(), 130);

        assert_eq!(
            s.seek(SeekFrom::Current(-131)).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(s.stream_position().unwrap(), 130);
        assert_eq!(
            s.seek(SeekFrom::End(-1_001)).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(s.stream_position().unwrap(), 130);

        assert_eq!(s.seek(SeekFrom::End(-10)).unwrap(), 990);
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &d[990..1_000]);

        assert_eq!(s.seek(SeekFrom::End(50)).unwrap(), 1_050);
        assert_eq!(s.read(&mut buf).unwrap(), 0);

        assert_eq!(s.seek(SeekFrom::Start(0)).unwrap(), 0);
        s.read_exact(&mut buf).unwrap();
        assert_eq!(&buf[..], &d[..10]);

        s.discard_on_drop();
        drop(s);
        tracker.wait_idle();
    }

    #[test]
    fn seek_forward_and_backward_restarts_chunk_aligned() {
        let d = data(600_000);
        let forward_pos = 400_000u64;
        let forward_aligned = forward_pos - forward_pos % CHUNK as u64;
        let backward_pos = 150_000u64;
        let backward_aligned = backward_pos - backward_pos % CHUNK as u64;
        assert!(forward_pos > RESTART_DISTANCE);
        assert_eq!(forward_aligned, 393_216);
        assert_eq!(backward_aligned, 131_072);

        let dir = tempfile::tempdir().unwrap();
        let offsets = Arc::new(Mutex::new(Vec::new()));
        let g0 = Gate::new();
        let g1 = Gate::new();
        let tracker = Tracker::new();

        let d_op = d.clone();
        let off_op = offsets.clone();
        let g0_op = g0.clone();
        let g1_op = g1.clone();
        let t_op = tracker.clone();
        let mut s = CachedSource::start(
            Arc::new(FnOpener(move |offset| -> Opened {
                off_op.lock().expect("offsets lock").push(offset);
                let mut reader =
                    TestReader::new(d_op.clone(), offset, d_op.len(), 16 * 1024, t_op.clone());
                if offset == 0 {
                    reader = reader.gate_on_read(1, g0_op.clone());
                } else if offset == forward_aligned {
                    reader = reader.gate_on_read(2, g1_op.clone());
                }
                Ok((Some(d_op.len() as u64), Box::new(reader)))
            })),
            &dir.path().join("seek_aligned"),
        )
        .unwrap();

        let shared = s.shared.clone();
        g0.wait_entered();
        assert_eq!(s.seek(SeekFrom::Start(forward_pos)).unwrap(), forward_pos);
        let (tx1, rx1) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 1_024];
            let r = s.read_exact(&mut buf).map(|()| buf);
            let _ = tx1.send((s, r));
        });
        wait_for("forward restart_at", || {
            shared.state.lock().expect("source lock").restart_at == Some(forward_aligned)
        });
        g0.release();
        let (mut s, res1) = rx1
            .recv_timeout(WAIT_TIMEOUT)
            .expect("forward seek read timed out");
        assert_eq!(
            res1.unwrap(),
            d[forward_pos as usize..forward_pos as usize + 1_024]
        );

        g1.wait_entered();
        assert_eq!(s.seek(SeekFrom::Start(backward_pos)).unwrap(), backward_pos);
        let (tx2, rx2) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 1_024];
            let r = s.read_exact(&mut buf).map(|()| buf);
            let _ = tx2.send((s, r));
        });
        wait_for("backward restart_at", || {
            shared.state.lock().expect("source lock").restart_at == Some(backward_aligned)
        });
        g1.release();
        let (mut s, res2) = rx2
            .recv_timeout(WAIT_TIMEOUT)
            .expect("backward seek read timed out");
        assert_eq!(
            res2.unwrap(),
            d[backward_pos as usize..backward_pos as usize + 1_024]
        );

        s.discard_on_drop();
        drop(s);
        tracker.wait_idle();
        let got = offsets.lock().expect("offsets lock").clone();
        assert!(
            got.starts_with(&[0, forward_aligned, backward_aligned]),
            "unexpected open offsets: {got:?}"
        );
    }

    #[test]
    fn state_add_keeps_allocation_for_sequential_and_merges_out_of_order() {
        let mut st = State::default();
        st.add(0, 10);
        let ptr = st.ranges.as_ptr();
        let cap = st.ranges.capacity();
        for i in 1..200u64 {
            st.add(i * 10, (i + 1) * 10);
            assert_eq!(st.ranges.as_ptr(), ptr);
            assert_eq!(st.ranges.capacity(), cap);
            assert_eq!(st.ranges.len(), 1);
        }
        assert_eq!(st.ranges, vec![(0, 2_000)]);
        assert_eq!(st.available(500), 1_500);
        assert_eq!(st.next_gap(0), 2_000);

        // Sequential extension of the last range after a gap also skips sorting/allocation.
        st.add(5_000, 5_010);
        assert_eq!(st.ranges, vec![(0, 2_000), (5_000, 5_010)]);
        let tail_ptr = st.ranges.as_ptr();
        let tail_cap = st.ranges.capacity();
        st.add(5_010, 5_020);
        st.add(5_020, 5_030);
        assert_eq!(st.ranges.as_ptr(), tail_ptr);
        assert_eq!(st.ranges.capacity(), tail_cap);
        assert_eq!(st.ranges, vec![(0, 2_000), (5_000, 5_030)]);

        // Gap-bridging and subsumed out-of-order ranges merge cleanly.
        st.total = Some(5_030);
        assert!(!st.complete());
        st.add(2_000, 3_500);
        assert_eq!(st.ranges, vec![(0, 3_500), (5_000, 5_030)]);
        st.add(1_000, 1_500);
        assert_eq!(st.ranges, vec![(0, 3_500), (5_000, 5_030)]);
        st.add(3_000, 5_010);
        assert_eq!(st.ranges, vec![(0, 5_030)]);
        assert!(st.complete());

        // Prepending before the first range closes the prefix gap.
        let mut st2 = State::default();
        st2.total = Some(20);
        st2.add(10, 20);
        assert!(!st2.complete());
        assert_eq!(st2.available(0), 0);
        assert_eq!(st2.next_gap(0), 0);
        st2.add(0, 10);
        assert_eq!(st2.ranges, vec![(0, 20)]);
        assert!(st2.complete());
    }
}
