//! Local SSD cache for files on slow (network) storage.
//!
//! Each cached file is stored as one file under the cache folder:
//! `<dir>/<aa>/<path hash>-<version hash>.lcf`, where the path hash identifies the source path
//! and the version hash its size and modification time. A changed source file therefore never
//! matches an old copy. The file holds the source bytes followed by a trailer with the full key
//! (path, size, mtime), which is checked on every read, so a hash collision can never return
//! the wrong file.
//!
//! - Reads ([`DiskCache::get`]) happen on the caller's thread (a loader thread).
//! - Writes ([`DiskCache::put`]) go to one background thread. They share the caller's buffer
//!   (no copy) and are dropped, not queued without limit, when the writer falls behind.
//! - Files are written under a temporary name and renamed when complete, so a crash never
//!   leaves a half-written entry.
//! - The size cap is kept by deleting the least recently used entries. There is no index
//!   file: on start a background thread lists the folder (local listing is fast; 18 000 files
//!   in ~7 ms). Use times persist as file modification times.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{SystemTime, UNIX_EPOCH};

use lantern_io::FileBytes;
pub use lantern_io::is_network_path;
use parking_lot::Mutex;

const EXT: &str = "lcf";
const MAGIC: &[u8; 4] = b"LNC1";
/// Writes waiting for the writer thread may hold at most this much memory.
const MAX_QUEUED_BYTES: u64 = 2 << 30;
/// Read and copy granularity (cancellation is checked between chunks).
const CHUNK: u64 = 4 << 20;

/// Identifies one version of a source file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    pub path: PathBuf,
    pub size: u64,
    /// Modification time, nanoseconds since the Unix epoch.
    pub mtime: u64,
}

impl Key {
    /// Query size and modification time of `path` (one metadata request; ~0.07 ms on the
    /// network share).
    pub fn of(path: &Path) -> io::Result<Key> {
        let m = fs::metadata(path)?;
        Ok(Key { path: path.to_path_buf(), size: m.len(), mtime: nanos(m.modified()?) })
    }

    fn path_text(&self) -> String {
        normalized(&self.path)
    }

    fn path_hash(&self) -> u64 {
        fnv1a(self.path_text().as_bytes())
    }

    fn version(&self) -> u32 {
        let h = fnv1a(&[self.size.to_le_bytes(), self.mtime.to_le_bytes()].concat());
        (h ^ (h >> 32)) as u32
    }
}

/// Windows paths are case-insensitive: one spelling per file.
fn normalized(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn nanos(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

fn now() -> u64 {
    nanos(SystemTime::now())
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DiskCacheStats {
    /// The folder listing at start-up has finished (until then sizes are incomplete).
    pub ready: bool,
    pub entries: usize,
    pub bytes: u64,
    pub max_bytes: u64,
    pub hits: u64,
    pub misses: u64,
    pub writes: u64,
    /// Writes skipped because the writer was behind.
    pub dropped: u64,
    pub errors: u64,
    pub queued_bytes: u64,
}

/// Progress of a [`DiskCache::prefetch`].
#[derive(Debug, Default)]
pub struct Progress {
    pub total: usize,
    pub done: AtomicUsize,
    pub failed: AtomicUsize,
    pub copied_bytes: AtomicU64,
    pub finished: AtomicBool,
}

struct Entry {
    version: u32,
    bytes: u64,
    used: u64,
}

#[derive(Default)]
struct Index {
    map: HashMap<u64, Entry>,
    total: u64,
    ready: bool,
}

struct Shared {
    dir: PathBuf,
    max_bytes: u64,
    index: Mutex<Index>,
    queued: AtomicU64,
    hits: AtomicU64,
    misses: AtomicU64,
    writes: AtomicU64,
    dropped: AtomicU64,
    errors: AtomicU64,
    tmp_counter: AtomicU64,
}

/// Bytes to store, shared with the caller (e.g. a decoded frame that still holds the file bytes).
pub type Data = Arc<dyn AsRef<[u8]> + Send + Sync>;

enum Job {
    Write { key: Key, data: Data, len: usize, on_done: Option<Box<dyn FnOnce(bool) + Send>> },
    /// Record a use in the file's modification time, so recency survives a restart.
    Touch(PathBuf),
}

pub struct DiskCache {
    shared: Arc<Shared>,
    tx: Sender<Job>,
}

impl DiskCache {
    /// Open (creating it if needed) a cache in `dir` holding at most `max_bytes`. Returns at
    /// once; the existing entries are listed on a background thread.
    pub fn open(dir: impl Into<PathBuf>, max_bytes: u64) -> io::Result<DiskCache> {
        let dir = dir.into();
        fs::create_dir_all(dir.join("tmp"))?;
        let shared = Arc::new(Shared {
            dir,
            max_bytes,
            index: Mutex::new(Index::default()),
            queued: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            tmp_counter: AtomicU64::new(0),
        });
        let (tx, rx) = channel();
        let s = shared.clone();
        std::thread::Builder::new().name("lantern-diskcache-writer".into()).spawn(move || writer(s, rx))?;
        let s = shared.clone();
        std::thread::Builder::new().name("lantern-diskcache-scan".into()).spawn(move || scan(&s))?;
        Ok(DiskCache { shared, tx })
    }

    /// The cached bytes of `key`, or `None`. The buffer has spare capacity for GPU padding.
    pub fn get(&self, key: &Key) -> Option<FileBytes> {
        let file = self.shared.file_for(key);
        let found = read_entry(&file, key);
        match &found {
            Some(_) => {
                self.shared.hits.fetch_add(1, Ordering::Relaxed);
                if let Some(e) = self.shared.index.lock().map.get_mut(&key.path_hash()) {
                    e.used = now();
                }
                let _ = self.tx.send(Job::Touch(file));
            }
            None => {
                self.shared.misses.fetch_add(1, Ordering::Relaxed);
            }
        }
        found
    }

    /// Is this version of the file cached?
    pub fn contains(&self, key: &Key) -> bool {
        let idx = self.shared.index.lock();
        match idx.map.get(&key.path_hash()) {
            Some(e) => e.version == key.version(),
            None if idx.ready => false,
            None => self.shared.file_for(key).exists(),
        }
    }

    /// Is any version of `path` cached? Cheap (memory only); for display. `None` while the
    /// start-up listing is still running.
    pub fn has_path(&self, path: &Path) -> Option<bool> {
        let idx = self.shared.index.lock();
        idx.ready.then(|| idx.map.contains_key(&fnv1a(normalized(path).as_bytes())))
    }

    /// Store `data[..len]` as `key` on the writer thread. Returns false (and does nothing) if
    /// the writer is too far behind. `on_done(stored)` runs on the writer thread afterwards.
    pub fn put(&self, key: Key, data: Data, len: usize, on_done: Option<Box<dyn FnOnce(bool) + Send>>) -> bool {
        let len64 = len as u64;
        if len64 > self.shared.max_bytes / 2 || data.as_ref().as_ref().len() < len {
            return false;
        }
        if self.shared.queued.fetch_add(len64, Ordering::SeqCst) + len64 > MAX_QUEUED_BYTES {
            self.shared.queued.fetch_sub(len64, Ordering::SeqCst);
            self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        if self.tx.send(Job::Write { key, data, len, on_done }).is_err() {
            self.shared.queued.fetch_sub(len64, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// Copy `paths` into the cache on `threads` background threads, skipping what is already
    /// there. `on_cached(i)` runs (on a worker thread) when `paths[i]` is in the cache.
    pub fn prefetch(
        &self,
        paths: Vec<PathBuf>,
        threads: usize,
        cancel: Arc<AtomicBool>,
        on_cached: Arc<dyn Fn(usize) + Send + Sync>,
    ) -> Arc<Progress> {
        let progress = Arc::new(Progress { total: paths.len(), ..Default::default() });
        let paths = Arc::new(paths);
        let next = Arc::new(AtomicUsize::new(0));
        let threads = threads.max(1);
        let live = Arc::new(AtomicUsize::new(threads));
        for i in 0..threads {
            let (shared, paths, next, cancel, on_cached, t_progress, t_live) =
                (self.shared.clone(), paths.clone(), next.clone(), cancel.clone(), on_cached.clone(), progress.clone(), live.clone());
            let spawned = std::thread::Builder::new().name(format!("lantern-prefetch-{i}")).spawn(move || {
                loop {
                    let n = next.fetch_add(1, Ordering::SeqCst);
                    if n >= paths.len() || cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    match shared.prefetch_one(&paths[n], &cancel) {
                        Ok(copied) => {
                            t_progress.copied_bytes.fetch_add(copied, Ordering::Relaxed);
                            on_cached(n);
                        }
                        Err(_) => {
                            t_progress.failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    t_progress.done.fetch_add(1, Ordering::Relaxed);
                }
                if t_live.fetch_sub(1, Ordering::SeqCst) == 1 {
                    t_progress.finished.store(true, Ordering::SeqCst);
                }
            });
            if spawned.is_err() && live.fetch_sub(1, Ordering::SeqCst) == 1 {
                progress.finished.store(true, Ordering::SeqCst);
            }
        }
        progress
    }

    pub fn stats(&self) -> DiskCacheStats {
        let s = &self.shared;
        let idx = s.index.lock();
        DiskCacheStats {
            ready: idx.ready,
            entries: idx.map.len(),
            bytes: idx.total,
            max_bytes: s.max_bytes,
            hits: s.hits.load(Ordering::Relaxed),
            misses: s.misses.load(Ordering::Relaxed),
            writes: s.writes.load(Ordering::Relaxed),
            dropped: s.dropped.load(Ordering::Relaxed),
            errors: s.errors.load(Ordering::Relaxed),
            queued_bytes: s.queued.load(Ordering::Relaxed),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.shared.dir
    }
}

impl Shared {
    fn file_name(path_hash: u64, version: u32) -> String {
        format!("{path_hash:016x}-{version:08x}.{EXT}")
    }

    fn file_at(&self, path_hash: u64, version: u32) -> PathBuf {
        self.dir.join(format!("{:02x}", path_hash >> 56)).join(Self::file_name(path_hash, version))
    }

    fn file_for(&self, key: &Key) -> PathBuf {
        self.file_at(key.path_hash(), key.version())
    }

    /// Write one entry (bytes + trailer) and add it to the index.
    fn store(&self, key: &Key, data: &[u8]) -> io::Result<()> {
        let final_path = self.file_for(key);
        fs::create_dir_all(final_path.parent().expect("has parent"))?;
        let tmp = self.dir.join("tmp").join(format!("{}{}.tmp", tmp_prefix(), self.tmp_counter.fetch_add(1, Ordering::Relaxed)));
        let written = (|| {
            let mut f = io::BufWriter::with_capacity(4 << 20, fs::File::create(&tmp)?);
            f.write_all(data)?;
            f.write_all(&trailer(key))?;
            f.into_inner().map_err(|e| e.into_error())?.sync_data()?;
            fs::rename(&tmp, &final_path)
        })();
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            self.errors.fetch_add(1, Ordering::Relaxed);
            return Err(e);
        }
        let bytes = fs::metadata(&final_path).map_or(data.len() as u64, |m| m.len());
        let replaced = {
            let mut idx = self.index.lock();
            let old = idx.map.insert(key.path_hash(), Entry { version: key.version(), bytes, used: now() });
            idx.total += bytes;
            old.map(|o| {
                idx.total -= o.bytes;
                o.version
            })
        };
        if let Some(v) = replaced.filter(|&v| v != key.version()) {
            let _ = fs::remove_file(self.file_at(key.path_hash(), v)); // an outdated version
        }
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.evict();
        Ok(())
    }

    /// Copy one source file into the cache unless it is there. Returns the bytes copied.
    fn prefetch_one(&self, path: &Path, cancel: &AtomicBool) -> io::Result<u64> {
        let key = Key::of(path)?;
        {
            let idx = self.index.lock();
            if idx.map.get(&key.path_hash()).is_some_and(|e| e.version == key.version()) {
                return Ok(0);
            }
        }
        if !self.index.lock().ready && self.file_for(&key).exists() {
            return Ok(0);
        }
        let mut f = fs::File::open(path)?;
        let mut data = Vec::with_capacity(key.size as usize);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
            }
            if (&mut f).take(CHUNK).read_to_end(&mut data)? == 0 {
                break;
            }
        }
        if data.len() as u64 != key.size {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "file changed while copying"));
        }
        self.store(&key, &data)?;
        Ok(key.size)
    }

    /// Delete least recently used entries until the total is below 95% of the cap.
    fn evict(&self) {
        let doomed: Vec<PathBuf> = {
            let mut idx = self.index.lock();
            if idx.total <= self.max_bytes {
                return;
            }
            let mut by_age: Vec<(u64, u64)> = idx.map.iter().map(|(&h, e)| (e.used, h)).collect();
            by_age.sort_unstable();
            let target = self.max_bytes / 100 * 95;
            let mut out = Vec::new();
            for (_, h) in by_age {
                if idx.total <= target {
                    break;
                }
                if let Some(e) = idx.map.remove(&h) {
                    idx.total -= e.bytes;
                    out.push(self.file_at(h, e.version));
                }
            }
            out
        };
        for f in doomed {
            let _ = fs::remove_file(f);
        }
    }
}

/// `MAGIC, size, mtime, path (UTF-8)`, then the length of all that as u32: the reader finds it
/// from the end of the file.
fn trailer(key: &Key) -> Vec<u8> {
    let mut t = MAGIC.to_vec();
    t.extend_from_slice(&key.size.to_le_bytes());
    t.extend_from_slice(&key.mtime.to_le_bytes());
    t.extend_from_slice(key.path_text().as_bytes());
    let len = t.len() as u32;
    t.extend_from_slice(&len.to_le_bytes());
    t
}

/// Read a cache file (unbuffered: local SSD) and check its trailer against `key`; on success
/// return just the source bytes. A file that does not match is removed.
fn read_entry(file: &Path, key: &Key) -> Option<FileBytes> {
    let mut f = lantern_io::read_file_cancellable(file, &|| false).ok()?;
    let ok = (|| {
        let bytes = f.bytes();
        let tl = u32::from_le_bytes(bytes.get(bytes.len().checked_sub(4)?..)?.try_into().ok()?) as usize;
        let start = bytes.len().checked_sub(4 + tl)?;
        let t = &bytes[start..bytes.len() - 4];
        let want = trailer(key);
        (t == &want[..want.len() - 4] && start as u64 == key.size).then_some(start)
    })();
    match ok {
        Some(data_len) => {
            f.truncate(data_len);
            Some(f)
        }
        None => {
            let _ = fs::remove_file(file);
            None
        }
    }
}

fn writer(shared: Arc<Shared>, rx: Receiver<Job>) {
    while let Ok(job) = rx.recv() {
        match job {
            Job::Write { key, data, len, on_done } => {
                let ok = shared.store(&key, &data.as_ref().as_ref()[..len]).is_ok();
                drop(data);
                shared.queued.fetch_sub(len as u64, Ordering::SeqCst);
                if let Some(f) = on_done {
                    f(ok);
                }
            }
            Job::Touch(file) => {
                if let Ok(f) = fs::OpenOptions::new().write(true).open(&file) {
                    let _ = f.set_modified(SystemTime::now());
                }
            }
        }
    }
}

/// How the names of this run's temporary files begin.
fn tmp_prefix() -> String {
    format!("{}-", std::process::id())
}

/// List existing entries (in the background at start-up) and remove leftover temporary files.
fn scan(shared: &Shared) {
    if let Ok(tmp) = fs::read_dir(shared.dir.join("tmp")) {
        // Not the files of this run: the writer may already be storing a frame.
        for e in tmp.flatten().filter(|e| !e.file_name().to_string_lossy().starts_with(&tmp_prefix())) {
            let _ = fs::remove_file(e.path());
        }
    }
    let mut found: Vec<(u64, u32, u64, u64)> = Vec::new();
    for sub in fs::read_dir(&shared.dir).into_iter().flatten().flatten() {
        if !sub.file_type().is_ok_and(|t| t.is_dir()) || sub.file_name() == "tmp" {
            continue;
        }
        for e in fs::read_dir(sub.path()).into_iter().flatten().flatten() {
            let name = e.file_name();
            let Some(stem) = name.to_str().and_then(|n| n.strip_suffix(&format!(".{EXT}"))) else { continue };
            let Some((h, v)) = stem.split_once('-') else { continue };
            let (Ok(h), Ok(v)) = (u64::from_str_radix(h, 16), u32::from_str_radix(v, 16)) else { continue };
            if let Ok(m) = e.metadata() {
                found.push((h, v, m.len(), m.modified().map_or(0, nanos)));
            }
        }
    }
    let mut stale = Vec::new();
    {
        let mut idx = shared.index.lock();
        for (h, v, bytes, used) in found {
            match idx.map.get(&h) {
                // Written since start-up (newer), or a second version of the same file: keep the
                // more recently used one.
                Some(e) if e.version == v => {}
                Some(e) if e.used >= used => stale.push(shared.file_at(h, v)),
                _ => {
                    if let Some(old) = idx.map.insert(h, Entry { version: v, bytes, used }) {
                        idx.total -= old.bytes;
                        stale.push(shared.file_at(h, old.version));
                    }
                    idx.total += bytes;
                }
            }
        }
        idx.ready = true;
    }
    for f in stale {
        let _ = fs::remove_file(f);
    }
    shared.evict();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lantern-diskcache-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn key(path: &str, size: u64, mtime: u64) -> Key {
        Key { path: PathBuf::from(path), size, mtime }
    }

    /// Put and wait until the writer has stored it.
    fn put_sync(c: &DiskCache, k: Key, data: Vec<u8>) -> bool {
        let (tx, rx) = channel();
        let len = data.len();
        assert!(c.put(k, Arc::new(data), len, Some(Box::new(move |ok| tx.send(ok).unwrap()))));
        rx.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    fn wait_ready(c: &DiskCache) {
        let t = Instant::now();
        while !c.stats().ready {
            assert!(t.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn put_get_and_versions() {
        let dir = temp_dir("roundtrip");
        let c = DiskCache::open(dir.join("cache"), 1 << 30).unwrap();
        wait_ready(&c);
        let k = key(r"\\server\share\Reel\frame.0001.dpx", 5, 42);
        assert!(c.get(&k).is_none());
        assert!(put_sync(&c, k.clone(), b"hello".to_vec()));
        let got = c.get(&k).unwrap();
        assert_eq!(got.bytes(), b"hello");
        assert!(got.buf.capacity() >= got.buf.len() + 8);
        assert!(c.contains(&k));
        assert_eq!(c.has_path(Path::new(r"\\SERVER\share\reel\FRAME.0001.dpx")), Some(true));

        // Another version (file changed on the share): not a hit, and it replaces the old one.
        let k2 = key(r"\\server\share\Reel\frame.0001.dpx", 5, 43);
        assert!(c.get(&k2).is_none());
        assert!(put_sync(&c, k2.clone(), b"world".to_vec()));
        assert_eq!(c.get(&k2).unwrap().bytes(), b"world");
        assert!(c.get(&k).is_none());
        let s = c.stats();
        assert_eq!((s.entries, s.writes), (1, 2));
        drop(c);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_or_truncated_entries_are_misses() {
        let dir = temp_dir("corrupt");
        let c = DiskCache::open(dir.join("cache"), 1 << 30).unwrap();
        let k = key("U:\\a.dpx", 1000, 1);
        assert!(put_sync(&c, k.clone(), vec![7; 1000]));
        let file = c.shared.file_for(&k);
        let mut bytes = fs::read(&file).unwrap();
        bytes.drain(10..20); // lose some data
        fs::write(&file, bytes).unwrap();
        assert!(c.get(&k).is_none());
        assert!(!file.exists(), "a bad entry is removed");
        drop(c);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn evicts_least_recently_used() {
        let dir = temp_dir("evict");
        // Room for three entries of ~1 KB (data plus trailer).
        let c = DiskCache::open(dir.join("cache"), 3300).unwrap();
        wait_ready(&c);
        let keys: Vec<Key> = (0..4).map(|i| key(&format!("U:\\f{i}.dpx"), 1000, 1)).collect();
        for k in &keys[..3] {
            assert!(put_sync(&c, k.clone(), vec![1; 1000]));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(c.get(&keys[0]).is_some()); // f0 is now the most recently used
        std::thread::sleep(Duration::from_millis(2));
        assert!(put_sync(&c, keys[3].clone(), vec![1; 1000]));
        let s = c.stats();
        assert!(s.bytes <= 3300, "{s:?}");
        assert!(c.contains(&keys[0]) && c.contains(&keys[3]));
        assert!(!c.contains(&keys[1]), "f1 was the least recently used");
        drop(c);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reopening_finds_existing_entries() {
        let dir = temp_dir("reopen");
        let k = key("U:\\keep.dpx", 3, 9);
        {
            let c = DiskCache::open(dir.join("cache"), 1 << 30).unwrap();
            assert!(put_sync(&c, k.clone(), b"abc".to_vec()));
            fs::write(dir.join("cache").join("tmp").join("7.tmp"), b"leftover").unwrap();
        }
        let c = DiskCache::open(dir.join("cache"), 1 << 30).unwrap();
        wait_ready(&c);
        let s = c.stats();
        assert_eq!(s.entries, 1);
        assert!(s.bytes > 3);
        assert_eq!(c.get(&k).unwrap().bytes(), b"abc");
        assert_eq!(fs::read_dir(dir.join("cache").join("tmp")).unwrap().count(), 0);
        drop(c);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn storing_while_the_cache_is_listed() {
        let dir = temp_dir("startup");
        let c = DiskCache::open(dir.join("cache"), 1 << 30).unwrap();
        let tmp = dir.join("cache").join("tmp");
        fs::write(tmp.join(format!("{}0.tmp", tmp_prefix())), b"being written").unwrap();
        fs::write(tmp.join("7.tmp"), b"leftover").unwrap();
        scan(&c.shared);
        let left: Vec<_> = fs::read_dir(&tmp).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, [format!("{}0.tmp", tmp_prefix()).as_str()]);
        drop(c);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn prefetch_copies_files() {
        let dir = temp_dir("prefetch");
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        let paths: Vec<PathBuf> = (0..6)
            .map(|i| {
                let p = src.join(format!("f{i}.dpx"));
                fs::write(&p, vec![i as u8; 5000 + i]).unwrap();
                p
            })
            .collect();
        let c = DiskCache::open(dir.join("cache"), 1 << 30).unwrap();
        wait_ready(&c);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s2 = seen.clone();
        let mut with_missing = paths.clone();
        with_missing.push(src.join("missing.dpx"));
        let p = c.prefetch(with_missing, 2, Arc::new(AtomicBool::new(false)), Arc::new(move |i| s2.lock().push(i)));
        let t = Instant::now();
        while !p.finished.load(Ordering::SeqCst) {
            assert!(t.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!((p.done.load(Ordering::SeqCst), p.failed.load(Ordering::SeqCst)), (7, 1));
        let mut seen = seen.lock().clone();
        seen.sort_unstable();
        assert_eq!(seen, vec![0, 1, 2, 3, 4, 5]);
        for path in &paths {
            let k = Key::of(path).unwrap();
            assert_eq!(c.get(&k).unwrap().bytes(), fs::read(path).unwrap());
        }
        drop(c);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn local_drives_are_not_network() {
        assert!(!is_network_path(Path::new(r"C:\Windows")));
        #[cfg(windows)]
        assert!(is_network_path(Path::new(r"\\server\share\x.dpx")));
    }
}
