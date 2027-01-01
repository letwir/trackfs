//! Native Unix FUSE filesystem engine for `trackfs-plan mount`.
//!
//! Serves virtual per-track FLAC files directly from fixed-block FLAC albums via
//! zero-copy `VirtualFlacPlan` (creating zero temporary files in `TMPDIR`), while
//! falling back to bounded temp FLAC files via the `flac` CLI for WAVE sources or
//! unsupported FLAC profiles so no track fails playback.

#![cfg(unix)]

use std::collections::{BTreeMap, HashMap};
use std::ffi::{CString, OsStr, OsString};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fuser::{
    FileAttr, FileType, Filesystem, MountOption, ReplyAttr, ReplyData, ReplyDirectory, ReplyEmpty,
    ReplyEntry, ReplyOpen, ReplyStatfs, Request, Session, FUSE_ROOT_ID,
};
use regex::Regex;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use crate::cue::{self, CueSheet};
use crate::index;
use crate::naming::{self, NamingConfig};
use crate::virtual_flac::{
    self, FlacSourceMeta, StreamInfoParams, VirtualFlacPlan,
};
use crate::MountConfig;

const TRACK_CACHE_CAPACITY: usize = 256;
const MAX_CACHED_TEMP_FILES: usize = 64;
const ALBUM_CACHE_CAPACITY: usize = 256;
const INVAL_QUEUE_CAPACITY: usize = 256;
const REGULAR_TTL: Duration = Duration::from_secs(1);
const INDEX_BUSY_TIMEOUT: Duration = Duration::from_millis(250);

static SIGNAL_PIPE_WR: AtomicI32 = AtomicI32::new(-1);
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    let fd = SIGNAL_PIPE_WR.load(Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        unsafe {
            let _ = libc::write(fd, (&byte as *const u8).cast::<libc::c_void>(), 1);
        }
    }
}

struct SignalPipeGuard {
    read_fd: libc::c_int,
    write_fd: libc::c_int,
    old_sigint: Option<libc::sigaction>,
    old_sigterm: Option<libc::sigaction>,
}

impl SignalPipeGuard {
    fn install() -> io::Result<Self> {
        let mut fds = [0 as libc::c_int; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let read_fd = fds[0];
        let write_fd = fds[1];

        let mut guard = Self {
            read_fd,
            write_fd,
            old_sigint: None,
            old_sigterm: None,
        };

        // Mark both descriptors CLOEXEC and make write end non-blocking for signal safety.
        for &fd in &[read_fd, write_fd] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags >= 0 {
                unsafe {
                    libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
        }
        let wr_flags = unsafe { libc::fcntl(write_fd, libc::F_GETFL) };
        if wr_flags >= 0 {
            unsafe {
                libc::fcntl(write_fd, libc::F_SETFL, wr_flags | libc::O_NONBLOCK);
            }
        }

        SIGNAL_PIPE_WR.store(write_fd, Ordering::SeqCst);

        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = handle_termination_signal as *const () as usize;
        action.sa_flags = 0;
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
        }

        let mut old_int: libc::sigaction = unsafe { std::mem::zeroed() };
        if unsafe { libc::sigaction(libc::SIGINT, &action, &mut old_int) } != 0 {
            return Err(io::Error::last_os_error());
        }
        guard.old_sigint = Some(old_int);

        let mut old_term: libc::sigaction = unsafe { std::mem::zeroed() };
        if unsafe { libc::sigaction(libc::SIGTERM, &action, &mut old_term) } != 0 {
            return Err(io::Error::last_os_error());
        }
        guard.old_sigterm = Some(old_term);

        Ok(guard)
    }

    fn wait_for_shutdown(&self) {
        let mut buf = [0u8; 16];
        loop {
            let n = unsafe {
                libc::read(
                    self.read_fd,
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n > 0 || n == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }
}

impl Drop for SignalPipeGuard {
    fn drop(&mut self) {
        if let Some(old) = self.old_sigint.take() {
            unsafe {
                libc::sigaction(libc::SIGINT, &old, std::ptr::null_mut());
            }
        }
        if let Some(old) = self.old_sigterm.take() {
            unsafe {
                libc::sigaction(libc::SIGTERM, &old, std::ptr::null_mut());
            }
        }
        SIGNAL_PIPE_WR.store(-1, Ordering::SeqCst);
        unsafe {
            libc::close(self.write_fd);
            libc::close(self.read_fd);
        }
    }
}

fn notify_shutdown_pipe() {
    let fd = SIGNAL_PIPE_WR.load(Ordering::Acquire);
    if fd >= 0 {
        let byte = 1u8;
        unsafe {
            let _ = libc::write(fd, (&byte as *const u8).cast::<libc::c_void>(), 1);
        }
    }
}

/// Mount the FUSE filesystem and block until unmounted via `fusermount -u`, `SIGINT`, or `SIGTERM`.
pub fn mount(config: MountConfig) -> Result<(), String> {
    if unsafe { libc::geteuid() } == 0 && !config.root_allowed {
        return Err(
            "refusing to run with root permissions without --root-allowed".to_string(),
        );
    }

    let source_abs = make_absolute_lexical(&config.source)
        .map_err(|e| format!("resolve source '{}': {e}", config.source.display()))?;
    let source_meta = fs::metadata(&source_abs)
        .map_err(|e| format!("inspect source '{}': {e}", source_abs.display()))?;
    if !source_meta.is_dir() {
        return Err(format!(
            "source '{}' is not a directory",
            source_abs.display()
        ));
    }
    let canonical_root = fs::canonicalize(&source_abs)
        .map_err(|e| format!("canonicalize source '{}': {e}", source_abs.display()))?;

    let mount_abs = make_absolute_lexical(&config.mountpoint)
        .map_err(|e| format!("resolve mountpoint '{}': {e}", config.mountpoint.display()))?;
    let mount_meta = fs::metadata(&mount_abs)
        .map_err(|e| format!("inspect mountpoint '{}': {e}", mount_abs.display()))?;
    if !mount_meta.is_dir() {
        return Err(format!(
            "mountpoint '{}' is not a directory",
            mount_abs.display()
        ));
    }
    let canonical_mount = fs::canonicalize(&mount_abs)
        .map_err(|e| format!("canonicalize mountpoint '{}': {e}", mount_abs.display()))?;

    let naming = NamingConfig::new(
        &config.separator,
        config.title_length,
        &config.extension,
        config.keep_album,
        naming::DEFAULT_TRACK_EXTENSION,
    )
    .map_err(|e| format!("invalid album extension regex: {e}"))?;

    let ignore_tags = cue::compile_ignore_tags_regex(&config.ignore_tags)
        .map_err(|e| format!("invalid --ignore-tags regex: {e}"))?;

    let index_store = match &config.index_db {
        Some(db_path) => {
            let validated = validate_index_path(
                db_path,
                &[&source_abs, &canonical_root, &mount_abs, &canonical_mount],
            )?;
            Some(LocalIndexStore::open(validated, config.verbose || config.debug)?)
        }
        None => None,
    };

    let flac_version = probe_flac_version();

    let signal_guard = SignalPipeGuard::install()
        .map_err(|e| format!("install signal handler: {e}"))?;

    let (inval_tx, inval_rx) = mpsc::sync_channel::<u64>(INVAL_QUEUE_CAPACITY);

    if config.debug {
        eprintln!(
            "trackfs-plan: mount source='{}' mount='{}' allow_other={} keep_album={} reuse_frames={}",
            source_abs.display(),
            mount_abs.display(),
            config.allow_other,
            config.keep_album,
            config.reuse_frames
        );
    }

    let fs = TrackFs::new(
        source_abs,
        canonical_root,
        naming,
        ignore_tags,
        config.ignore_tags.clone(),
        config.keep_album,
        index_store,
        flac_version,
        config.verbose,
        config.debug,
        inval_tx,
    );

    let mut mount_options = vec![
        MountOption::RO,
        MountOption::FSName("trackfs".to_string()),
    ];
    if config.allow_other {
        mount_options.push(MountOption::AllowOther);
        mount_options.push(MountOption::AutoUnmount);
    }

    let session = Session::new(fs, &mount_abs, &mount_options)
        .map_err(|e| format!("mount FUSE at '{}': {e}", mount_abs.display()))?;
    let notifier = session.notifier();
    let debug_logs = config.debug;
    let notifier_thread = thread::Builder::new()
        .name("trackfs-notifier".to_string())
        .spawn(move || {
            while let Ok(ino) = inval_rx.recv() {
                if let Err(err) = notifier.inval_inode(ino, 0, 0) {
                    if debug_logs {
                        eprintln!("trackfs-plan: inval_inode({ino}) ignored: {err}");
                    }
                }
            }
        })
        .map_err(|e| format!("spawn notifier thread: {e}"))?;

    let bg_session = session
        .spawn()
        .map_err(|e| format!("start FUSE session loop: {e}"))?;

    signal_guard.wait_for_shutdown();

    // Dropping BackgroundSession unmounts (if still mounted) and joins the session loop,
    // invoking TrackFs::destroy() which closes `inval_tx` and cleans up fallback temp files.
    drop(bg_session);
    let _ = notifier_thread.join();
    drop(signal_guard);

    Ok(())
}

/// Compact bounded LRU cache keyed by `K`.
struct LruCache<K, V> {
    capacity: usize,
    tick: u64,
    entries: HashMap<K, (u64, V)>,
}

impl<K: Eq + std::hash::Hash, V> LruCache<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            tick: 0,
            entries: HashMap::new(),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        let tick = self.next_tick();
        if let Some((last_used, value)) = self.entries.get_mut(key) {
            *last_used = tick;
            Some(value)
        } else {
            None
        }
    }

    fn insert(&mut self, key: K, value: V) {
        let tick = self.next_tick();
        if !self.entries.contains_key(&key) && self.entries.len() >= self.capacity {
            if let Some(oldest_tick) = self.entries.values().map(|(used, _)| *used).min() {
                let mut removed = false;
                self.entries.retain(|_, (used, _)| {
                    if !removed && *used == oldest_tick {
                        removed = true;
                        false
                    } else {
                        true
                    }
                });
            }
        }
        self.entries.insert(key, (tick, value));
    }

    fn retain(&mut self, mut predicate: impl FnMut(&K, &mut V) -> bool) {
        self.entries.retain(|k, (_, v)| predicate(k, v));
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Self-cleaning temporary FLAC file for WAVE or unsupported FLAC fallback.
struct TempTrackFile {
    path: PathBuf,
    size: u64,
}

impl Drop for TempTrackFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// RAII cleanup guard for intermediate scratch files during encoding.
struct ScratchFileGuard {
    path: Option<PathBuf>,
}

impl ScratchFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) -> PathBuf {
        self.path.take().expect("scratch guard already disarmed")
    }
}

impl Drop for ScratchFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

#[derive(Clone)]
enum TrackBacking {
    VirtualPlan {
        plan: Arc<VirtualFlacPlan>,
        source_path: PathBuf,
    },
    TempFile(Arc<TempTrackFile>),
}

impl TrackBacking {
    fn len(&self) -> u64 {
        match self {
            Self::VirtualPlan { plan, .. } => plan.len(),
            Self::TempFile(temp) => temp.size,
        }
    }

    fn is_temp(&self) -> bool {
        matches!(self, Self::TempFile(_))
    }
}

#[derive(Debug, Clone)]
enum AlbumAudioMeta {
    Flac(FlacSourceMeta),
    Wave(WaveMeta),
}

#[derive(Debug, Clone, Copy)]
struct WaveMeta {
    rate: u32,
    channels: u8,
    depth: u8,
    total_samples: u64,
}

#[derive(Debug, Clone)]
struct ParsedAlbum {
    audio: AlbumAudioMeta,
    cue: CueSheet,
    /// Exact `[start, end)` sample boundaries aligned with `cue.tracks` by index.
    boundaries: Vec<(u64, u64)>,
}

impl ParsedAlbum {
    fn track_slice(&self, track_num: u32) -> Option<(u64, u64)> {
        self.cue
            .tracks
            .iter()
            .position(|t| t.num == track_num)
            .and_then(|idx| self.boundaries.get(idx).copied())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum NodeKey {
    Source(PathBuf),
    VirtualTrack {
        source_rel: PathBuf,
        track_num: u32,
        vname: OsString,
    },
}

enum OpenHandle {
    RegularFile(File),
    VirtualPlan {
        plan: Arc<VirtualFlacPlan>,
        source_file: File,
    },
    FallbackFile {
        file: File,
        _temp: Arc<TempTrackFile>,
    },
}

struct LocalIndexStore {
    db_path: PathBuf,
    conn: Option<Connection>,
    db_identity: Option<(u64, u64)>,
    verbose: bool,
}

impl LocalIndexStore {
    fn open(db_path: PathBuf, verbose: bool) -> Result<Self, String> {
        index::init(&db_path)?;
        let mut store = Self {
            db_path,
            conn: None,
            db_identity: None,
            verbose,
        };
        let _ = store.ensure_reader();
        Ok(store)
    }

    fn current_identity(&self) -> io::Result<(u64, u64)> {
        let meta = fs::metadata(&self.db_path)?;
        Ok((meta.dev(), meta.ino()))
    }

    fn discard_reader(&mut self) {
        self.conn = None;
        self.db_identity = None;
    }

    fn ensure_reader(&mut self) -> Result<&Connection, String> {
        if self.conn.is_some() {
            let same = self
                .db_identity
                .and_then(|cached| self.current_identity().ok().map(|now| now == cached))
                .unwrap_or(false);
            if !same {
                self.discard_reader();
            }
        }
        if self.conn.is_none() {
            let conn = Connection::open_with_flags(
                &self.db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX
                    | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .map_err(|e| format!("open size index read-only: {e}"))?;
            conn.busy_timeout(INDEX_BUSY_TIMEOUT)
                .map_err(|e| format!("configure size index busy timeout: {e}"))?;
            conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")
                .map_err(|e| format!("configure size index reader: {e}"))?;
            let mode: String = conn
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .map_err(|e| format!("read size index journal mode: {e}"))?;
            if !mode.eq_ignore_ascii_case("wal") {
                return Err("size index is not in WAL mode".to_string());
            }
            self.db_identity = self.current_identity().ok();
            self.conn = Some(conn);
        }
        Ok(self.conn.as_ref().expect("connection initialized"))
    }

    fn get(&mut self, key: &str, generation: &str) -> Option<u64> {
        let result = (|| -> Result<Option<u64>, String> {
            let conn = self.ensure_reader()?;
            let size: Option<i64> = conn
                .query_row(
                    "SELECT size FROM track_sizes WHERE key=?1 AND generation=?2",
                    params![key, generation],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| format!("query size index: {e}"))?;
            match size {
                Some(n) if n > 0 => Ok(Some(n as u64)),
                Some(_) => Err("invalid non-positive size in index".to_string()),
                None => Ok(None),
            }
        })();
        match result {
            Ok(val) => val,
            Err(err) => {
                self.discard_reader();
                if self.verbose {
                    eprintln!("trackfs-plan: index lookup fallback: {err}");
                }
                None
            }
        }
    }

    fn put(&mut self, key: &str, generation: &str, size: u64) {
        if let Err(err) = index::put(&self.db_path, key, generation, size) {
            if self.verbose {
                eprintln!("trackfs-plan: index put ignored: {err}");
            }
        }
    }
}

struct TrackFs {
    source_root: PathBuf,
    canonical_root: PathBuf,
    naming: NamingConfig,
    ignore_tags: Regex,
    ignore_tags_pattern: String,
    keep_album: bool,
    index_store: Option<LocalIndexStore>,
    flac_version: Option<String>,
    verbose: bool,
    debug: bool,
    inval_tx: Option<SyncSender<u64>>,
    next_ino: u64,
    ino_to_key: HashMap<u64, NodeKey>,
    key_to_ino: HashMap<NodeKey, u64>,
    last_digest_by_ino: HashMap<u64, String>,
    album_cache: LruCache<(PathBuf, String), Option<Arc<ParsedAlbum>>>,
    track_cache: LruCache<(String, String), TrackBacking>,
    next_fh: u64,
    open_files: HashMap<u64, OpenHandle>,
}

impl TrackFs {
    #[allow(clippy::too_many_arguments)]
    fn new(
        source_root: PathBuf,
        canonical_root: PathBuf,
        naming: NamingConfig,
        ignore_tags: Regex,
        ignore_tags_pattern: String,
        keep_album: bool,
        index_store: Option<LocalIndexStore>,
        flac_version: Option<String>,
        verbose: bool,
        debug: bool,
        inval_tx: SyncSender<u64>,
    ) -> Self {
        let mut ino_to_key = HashMap::new();
        let mut key_to_ino = HashMap::new();
        let root_key = NodeKey::Source(PathBuf::new());
        ino_to_key.insert(FUSE_ROOT_ID, root_key.clone());
        key_to_ino.insert(root_key, FUSE_ROOT_ID);

        Self {
            source_root,
            canonical_root,
            naming,
            ignore_tags,
            ignore_tags_pattern,
            keep_album,
            index_store,
            flac_version,
            verbose,
            debug,
            inval_tx: Some(inval_tx),
            next_ino: FUSE_ROOT_ID + 1,
            ino_to_key,
            key_to_ino,
            last_digest_by_ino: HashMap::new(),
            album_cache: LruCache::new(ALBUM_CACHE_CAPACITY),
            track_cache: LruCache::new(TRACK_CACHE_CAPACITY),
            next_fh: 1,
            open_files: HashMap::new(),
        }
    }

    fn get_or_alloc_ino(&mut self, key: NodeKey) -> u64 {
        if let Some(&ino) = self.key_to_ino.get(&key) {
            return ino;
        }
        let ino = self.next_ino;
        self.next_ino = self.next_ino.saturating_add(1);
        self.ino_to_key.insert(ino, key.clone());
        self.key_to_ino.insert(key, ino);
        ino
    }

    fn source_path_for_rel(&self, rel: &Path) -> PathBuf {
        if rel.as_os_str().is_empty() {
            self.source_root.clone()
        } else {
            self.source_root.join(rel)
        }
    }

    fn virtual_abs_path(&self, source_rel: &Path, vname: &OsStr) -> PathBuf {
        match source_rel.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                self.source_root.join(parent).join(vname)
            }
            _ => self.source_root.join(vname),
        }
    }

    fn vpath_cache_key(&self, source_rel: &Path, vname: &OsStr) -> String {
        self.virtual_abs_path(source_rel, vname)
            .to_string_lossy()
            .into_owned()
    }

    fn index_key(&self, source_rel: &Path, vname: &OsStr) -> String {
        let abs = self.virtual_abs_path(source_rel, vname);
        sha256_hex(&[abs.as_os_str().as_bytes()])
    }

    fn index_generation(
        &self,
        source_abs: &Path,
        track_num: u32,
        freshness_digest: &str,
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"trackfs-native-v1\0");
        hasher.update(source_abs.as_os_str().as_bytes());
        hasher.update(b"\0");
        hasher.update(&track_num.to_le_bytes());
        hasher.update(b"\0");
        hasher.update(freshness_digest.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.ignore_tags_pattern.as_bytes());
        hasher.update(b"\0");
        hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
        hasher.update(b"\0");
        if let Some(ver) = &self.flac_version {
            hasher.update(ver.as_bytes());
        }
        hasher.finalize_hex()
    }

    fn check_and_invalidate_inode(
        &mut self,
        ino: u64,
        vpath_key: &str,
        freshness_digest: &str,
    ) {
        let changed = match self.last_digest_by_ino.get(&ino) {
            Some(prev) => prev != freshness_digest,
            None => false,
        };
        if changed {
            if self.debug {
                eprintln!(
                    "trackfs-plan: freshness changed for ino={ino} ({vpath_key}); invalidating cache"
                );
            }
            self.track_cache
                .retain(|(vp, digest), _| vp != vpath_key || digest == freshness_digest);
            if let Some(tx) = &self.inval_tx {
                let _ = tx.try_send(ino);
            }
        }
        self.last_digest_by_ino
            .insert(ino, freshness_digest.to_string());
    }

    fn load_album_with_digest(
        &mut self,
        source_abs: &Path,
        freshness_digest: &str,
    ) -> Option<Arc<ParsedAlbum>> {
        let cache_key = (source_abs.to_path_buf(), freshness_digest.to_string());
        if let Some(cached) = self.album_cache.get(&cache_key) {
            return cached.clone();
        }
        let parsed = parse_album_file(source_abs, self.debug).map(Arc::new);
        self.album_cache.insert(cache_key, parsed.clone());
        parsed
    }

    fn load_album(&mut self, source_abs: &Path) -> io::Result<(String, Option<Arc<ParsedAlbum>>)> {
        let digest = cue::freshness_signature(source_abs)?.digest_hex();
        let album = self.load_album_with_digest(source_abs, &digest);
        Ok((digest, album))
    }

    fn evict_temp_budget_if_needed(&mut self) {
        let temp_count = self
            .track_cache
            .entries
            .values()
            .filter(|(_, backing)| backing.is_temp())
            .count();
        if temp_count < MAX_CACHED_TEMP_FILES {
            return;
        }
        let mut oldest_tick = u64::MAX;
        for (used, backing) in self.track_cache.entries.values() {
            if backing.is_temp() && *used < oldest_tick {
                oldest_tick = *used;
            }
        }
        let mut removed = false;
        self.track_cache.entries.retain(|_, (used, backing)| {
            if !removed && backing.is_temp() && *used == oldest_tick {
                removed = true;
                false
            } else {
                true
            }
        });
    }

    fn resolve_track_size(
        &mut self,
        ino: u64,
        source_rel: &Path,
        track_num: u32,
        vname: &OsStr,
    ) -> Result<u64, libc::c_int> {
        let source_abs = self.source_path_for_rel(source_rel);
        let freshness_digest = cue::freshness_signature(&source_abs)
            .map_err(|e| errno_from_io(&e))?
            .digest_hex();
        let vpath_key = self.vpath_cache_key(source_rel, vname);

        self.check_and_invalidate_inode(ino, &vpath_key, &freshness_digest);

        let cache_key = (vpath_key.clone(), freshness_digest.clone());
        if let Some(backing) = self.track_cache.get(&cache_key) {
            return Ok(backing.len());
        }

        // Try persisted exact-size index before building a plan or encoding fallback audio.
        if self.index_store.is_some() {
            let idx_key = self.index_key(source_rel, vname);
            let idx_gen = self.index_generation(&source_abs, track_num, &freshness_digest);
            if let Some(size) = self
                .index_store
                .as_mut()
                .and_then(|store| store.get(&idx_key, &idx_gen))
            {
                // Verify source/sidecars did not mutate while consulting SQLite.
                if let Ok(recheck) = cue::freshness_signature(&source_abs) {
                    if recheck.digest_hex() == freshness_digest {
                        return Ok(size);
                    }
                }
                return Err(libc::EAGAIN);
            }
        }

        let backing = self.materialize_track(
            source_rel,
            &source_abs,
            track_num,
            vname,
            &vpath_key,
            &freshness_digest,
        )?;
        Ok(backing.len())
    }

    fn get_or_build_track(
        &mut self,
        ino: u64,
        source_rel: &Path,
        track_num: u32,
        vname: &OsStr,
    ) -> Result<TrackBacking, libc::c_int> {
        let source_abs = self.source_path_for_rel(source_rel);
        let freshness_digest = cue::freshness_signature(&source_abs)
            .map_err(|e| errno_from_io(&e))?
            .digest_hex();
        let vpath_key = self.vpath_cache_key(source_rel, vname);

        self.check_and_invalidate_inode(ino, &vpath_key, &freshness_digest);

        let cache_key = (vpath_key.clone(), freshness_digest.clone());
        if let Some(backing) = self.track_cache.get(&cache_key) {
            return Ok(backing.clone());
        }

        self.materialize_track(
            source_rel,
            &source_abs,
            track_num,
            vname,
            &vpath_key,
            &freshness_digest,
        )
    }

    fn materialize_track(
        &mut self,
        source_rel: &Path,
        source_abs: &Path,
        track_num: u32,
        vname: &OsStr,
        vpath_key: &str,
        freshness_digest: &str,
    ) -> Result<TrackBacking, libc::c_int> {
        let album = self
            .load_album_with_digest(source_abs, freshness_digest)
            .ok_or(libc::ENOENT)?;
        let (start_sample, end_sample) = album.track_slice(track_num).ok_or(libc::ENOENT)?;

        let album_comments: &[(String, String)] = match &album.audio {
            AlbumAudioMeta::Flac(meta) => &meta.comments,
            AlbumAudioMeta::Wave(_) => &[],
        };
        let merged = cue::merge_track_tags(
            album_comments,
            Some(&album.cue),
            track_num,
            &self.ignore_tags,
        )
        .map_err(|e| {
            if self.verbose || self.debug {
                eprintln!(
                    "trackfs-plan: merge tags failed for '{}' track #{track_num}: {e}",
                    source_abs.display()
                );
            }
            libc::EIO
        })?;
        let flat_tags = flatten_tags(&merged);

        let external_art = find_external_art(source_abs);
        let (picture_blocks, fallback_art_path) = match &album.audio {
            AlbumAudioMeta::Flac(meta) if !meta.pictures.is_empty() => {
                (meta.pictures.clone(), None)
            }
            _ => match &external_art {
                Some(art_path) => match virtual_flac::picture_block_from_path(art_path) {
                    Ok(block) => (vec![block], None),
                    Err(err) => {
                        if self.verbose || self.debug {
                            eprintln!(
                                "trackfs-plan: picture parser fallback for '{}': {err}",
                                art_path.display()
                            );
                        }
                        (Vec::new(), Some(art_path.as_path()))
                    }
                },
                None => (Vec::new(), None),
            },
        };

        let backing = match &album.audio {
            AlbumAudioMeta::Flac(meta) => {
                // Only use pure-Rust VirtualFlacPlan when external art was parsed (or absent).
                let plan_attempt = if fallback_art_path.is_none() {
                    VirtualFlacPlan::build(
                        source_abs,
                        start_sample,
                        end_sample,
                        &flat_tags,
                        &picture_blocks,
                    )
                } else {
                    Ok(None)
                };

                match plan_attempt {
                    Ok(Some(plan)) => TrackBacking::VirtualPlan {
                        plan: Arc::new(plan),
                        source_path: source_abs.to_path_buf(),
                    },
                    Ok(None) => {
                        if self.debug {
                            eprintln!(
                                "trackfs-plan: VirtualFlacPlan unsupported for '{}' track #{track_num}; falling back to flac CLI",
                                source_abs.display()
                            );
                        }
                        let temp = encode_fallback_flac(
                            source_abs,
                            true,
                            start_sample,
                            end_sample,
                            meta.rate,
                            meta.channels,
                            meta.depth,
                            &flat_tags,
                            &picture_blocks,
                            fallback_art_path,
                        )
                        .map_err(|e| {
                            eprintln!(
                                "trackfs-plan: fallback FLAC encode failed for '{}' track #{track_num}: {e}",
                                source_abs.display()
                            );
                            libc::EIO
                        })?;
                        TrackBacking::TempFile(temp)
                    }
                    Err(err) => {
                        eprintln!(
                            "trackfs-plan: VirtualFlacPlan error for '{}' track #{track_num}: {err}",
                            source_abs.display()
                        );
                        return Err(libc::EIO);
                    }
                }
            }
            AlbumAudioMeta::Wave(wave) => {
                let temp = encode_fallback_flac(
                    source_abs,
                    false,
                    start_sample,
                    end_sample,
                    wave.rate,
                    wave.channels,
                    wave.depth,
                    &flat_tags,
                    &picture_blocks,
                    fallback_art_path,
                )
                .map_err(|e| {
                    eprintln!(
                        "trackfs-plan: WAVE encode failed for '{}' track #{track_num}: {e}",
                        source_abs.display()
                    );
                    libc::EIO
                })?;
                TrackBacking::TempFile(temp)
            }
        };

        // Re-check freshness before publishing to cache or persistent size index.
        let recheck_digest = cue::freshness_signature(source_abs)
            .map_err(|e| errno_from_io(&e))?
            .digest_hex();
        if recheck_digest != freshness_digest {
            return Err(libc::EAGAIN);
        }

        let size = backing.len();
        if backing.is_temp() {
            self.evict_temp_budget_if_needed();
        }
        self.track_cache.insert(
            (vpath_key.to_string(), freshness_digest.to_string()),
            backing.clone(),
        );

        if self.index_store.is_some() {
            let idx_key = self.index_key(source_rel, vname);
            let idx_gen = self.index_generation(source_abs, track_num, freshness_digest);
            if let Some(store) = self.index_store.as_mut() {
                store.put(&idx_key, &idx_gen, size);
            }
        }

        Ok(backing)
    }

    fn attr_for_virtual_track(
        &mut self,
        ino: u64,
        source_rel: &Path,
        track_num: u32,
        vname: &OsStr,
    ) -> Result<FileAttr, libc::c_int> {
        let source_abs = self.source_path_for_rel(source_rel);
        let meta = fs::symlink_metadata(&source_abs).map_err(|e| errno_from_io(&e))?;
        let size = self.resolve_track_size(ino, source_rel, track_num, vname)?;
        let mut attr = file_attr_from_metadata(ino, &meta);
        attr.kind = FileType::RegularFile;
        attr.size = size;
        attr.blocks = (size.saturating_add(511)) / 512;
        if attr.nlink == 0 {
            attr.nlink = 1;
        }
        Ok(attr)
    }

    fn cleanup(&mut self) {
        self.open_files.clear();
        self.track_cache.clear();
        self.album_cache.clear();
        self.inval_tx.take();
        notify_shutdown_pipe();
    }
}

impl Drop for TrackFs {
    fn drop(&mut self) {
        self.cleanup();
    }
}

impl Filesystem for TrackFs {
    fn destroy(&mut self) {
        self.cleanup();
    }

    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let parent_rel = match self.ino_to_key.get(&parent) {
            Some(NodeKey::Source(rel)) => rel.clone(),
            _ => {
                reply.error(libc::ENOENT);
                return;
            }
        };

        let name_bytes = name.as_bytes();
        if name_bytes.is_empty()
            || name_bytes == b"."
            || name_bytes == b".."
            || name_bytes.contains(&b'/')
        {
            reply.error(libc::ENOENT);
            return;
        }

        // First check if `name` refers to a virtual track of an album file in `parent`.
        if let Some(name_str) = name.to_str() {
            let vp = self.naming.from_vpath(name_str);
            if vp.is_track {
                if let Some(track_num) = vp.num {
                    let source_name = vp.source();
                    let source_rel = if parent_rel.as_os_str().is_empty() {
                        PathBuf::from(&source_name)
                    } else {
                        parent_rel.join(&source_name)
                    };
                    let source_abs = self.source_path_for_rel(&source_rel);
                    if let Ok(meta) = fs::symlink_metadata(&source_abs) {
                        if meta.file_type().is_file()
                            && self.naming.is_album_extension(&vp.extension)
                        {
                            if let Ok((_digest, Some(album))) = self.load_album(&source_abs) {
                                if let Some(track) = album.cue.track(track_num) {
                                    let expected_vname = self.naming.track_filename(
                                        &vp.source_root,
                                        &vp.extension,
                                        track_num,
                                        track.title.as_deref(),
                                    );
                                    if name_str == expected_vname {
                                        let vname = OsString::from(expected_vname);
                                        let ino = self.get_or_alloc_ino(NodeKey::VirtualTrack {
                                            source_rel: source_rel.clone(),
                                            track_num,
                                            vname: vname.clone(),
                                        });
                                        match self.attr_for_virtual_track(
                                            ino,
                                            &source_rel,
                                            track_num,
                                            &vname,
                                        ) {
                                            Ok(attr) => {
                                                reply.entry(&Duration::ZERO, &attr, 0);
                                                return;
                                            }
                                            Err(errno) => {
                                                reply.error(errno);
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        // Otherwise resolve as an underlying source entry.
        let child_rel = if parent_rel.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            parent_rel.join(name)
        };
        let child_abs = self.source_path_for_rel(&child_rel);
        let meta = match fs::symlink_metadata(&child_abs) {
            Ok(m) => m,
            Err(err) => {
                reply.error(errno_from_io(&err));
                return;
            }
        };

        // Hide original album files with valid CUE sheets unless -k/--keep-album is set.
        if !self.keep_album && meta.file_type().is_file() {
            if let Some(name_str) = name.to_str() {
                let (_stem, ext) = naming::split_ext(name_str);
                if self.naming.is_album_extension(ext) {
                    if let Ok((_digest, Some(_album))) = self.load_album(&child_abs) {
                        reply.error(libc::ENOENT);
                        return;
                    }
                }
            }
        }

        let ino = self.get_or_alloc_ino(NodeKey::Source(child_rel));
        let attr = file_attr_from_metadata(ino, &meta);
        let ttl = if attr.kind == FileType::Directory {
            Duration::ZERO
        } else {
            REGULAR_TTL
        };
        reply.entry(&ttl, &attr, 0);
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, reply: ReplyAttr) {
        let key = match self.ino_to_key.get(&ino) {
            Some(k) => k.clone(),
            None => {
                reply.error(libc::ENOENT);
                return;
            }
        };

        match key {
            NodeKey::Source(rel) => {
                let abs = self.source_path_for_rel(&rel);
                // Mount root is always dereferenced so a symlinked source root is a directory.
                let meta_result = if ino == FUSE_ROOT_ID {
                    fs::metadata(&abs)
                } else {
                    fs::symlink_metadata(&abs)
                };
                match meta_result {
                    Ok(meta) => {
                        let attr = file_attr_from_metadata(ino, &meta);
                        let ttl = if attr.kind == FileType::Directory {
                            Duration::ZERO
                        } else {
                            REGULAR_TTL
                        };
                        reply.attr(&ttl, &attr);
                    }
                    Err(err) => reply.error(errno_from_io(&err)),
                }
            }
            NodeKey::VirtualTrack {
                source_rel,
                track_num,
                vname,
            } => match self.attr_for_virtual_track(ino, &source_rel, track_num, &vname) {
                Ok(attr) => reply.attr(&Duration::ZERO, &attr),
                Err(errno) => reply.error(errno),
            },
        }
    }

    fn readlink(&mut self, _req: &Request<'_>, ino: u64, reply: ReplyData) {
        let rel = match self.ino_to_key.get(&ino) {
            Some(NodeKey::Source(rel)) => rel.clone(),
            Some(NodeKey::VirtualTrack { .. }) => {
                reply.error(libc::EINVAL);
                return;
            }
            None => {
                reply.error(libc::ENOENT);
                return;
            }
        };

        let link_path = self.source_path_for_rel(&rel);
        match fs::read_link(&link_path) {
            Ok(target) => {
                let rewritten = naming::rewrite_symlink_target_with_canonical(
                    &self.source_root,
                    Some(&self.canonical_root),
                    &link_path,
                    &target,
                );
                reply.data(rewritten.as_os_str().as_bytes());
            }
            Err(err) => reply.error(errno_from_io(&err)),
        }
    }

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }
        let dir_rel = match self.ino_to_key.get(&ino) {
            Some(NodeKey::Source(rel)) => rel.clone(),
            Some(NodeKey::VirtualTrack { .. }) => {
                reply.error(libc::ENOTDIR);
                return;
            }
            None => {
                reply.error(libc::ENOENT);
                return;
            }
        };

        let dir_abs = self.source_path_for_rel(&dir_rel);
        let read_dir = match fs::read_dir(&dir_abs) {
            Ok(rd) => rd,
            Err(err) => {
                reply.error(errno_from_io(&err));
                return;
            }
        };

        let mut raw_names = Vec::new();
        for entry in read_dir {
            match entry {
                Ok(e) => raw_names.push(e.file_name()),
                Err(err) => {
                    if self.debug {
                        eprintln!(
                            "trackfs-plan: readdir entry error in '{}': {err}",
                            dir_abs.display()
                        );
                    }
                }
            }
        }
        raw_names.sort();

        let parent_ino = if ino == FUSE_ROOT_ID {
            FUSE_ROOT_ID
        } else {
            let parent_rel = dir_rel.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
            self.get_or_alloc_ino(NodeKey::Source(parent_rel))
        };

        let mut entries: Vec<(u64, FileType, OsString)> = Vec::with_capacity(raw_names.len() + 2);
        entries.push((ino, FileType::Directory, OsString::from(".")));
        entries.push((parent_ino, FileType::Directory, OsString::from("..")));

        for file_name in raw_names {
            let child_rel = if dir_rel.as_os_str().is_empty() {
                PathBuf::from(&file_name)
            } else {
                dir_rel.join(&file_name)
            };
            let child_abs = self.source_path_for_rel(&child_rel);
            let meta = match fs::symlink_metadata(&child_abs) {
                Ok(m) => m,
                Err(_) => continue,
            };

            if meta.file_type().is_file() {
                if let Some(name_str) = file_name.to_str() {
                    let (stem, ext) = naming::split_ext(name_str);
                    if self.naming.is_album_extension(ext) {
                        if let Ok((digest, Some(album))) = self.load_album(&child_abs) {
                            if self.keep_album {
                                let album_ino =
                                    self.get_or_alloc_ino(NodeKey::Source(child_rel.clone()));
                                entries.push((album_ino, FileType::RegularFile, file_name.clone()));
                            }
                            for track in &album.cue.tracks {
                                let vname_str = self.naming.track_filename(
                                    stem,
                                    ext,
                                    track.num,
                                    track.title.as_deref(),
                                );
                                let vname = OsString::from(&vname_str);
                                let track_ino = self.get_or_alloc_ino(NodeKey::VirtualTrack {
                                    source_rel: child_rel.clone(),
                                    track_num: track.num,
                                    vname: vname.clone(),
                                });
                                let vpath_key = self.vpath_cache_key(&child_rel, &vname);
                                self.check_and_invalidate_inode(track_ino, &vpath_key, &digest);
                                entries.push((track_ino, FileType::RegularFile, vname));
                            }
                            continue;
                        }
                    }
                }
            }

            let kind = file_type_from_metadata(&meta);
            let child_ino = self.get_or_alloc_ino(NodeKey::Source(child_rel));
            entries.push((child_ino, kind, file_name));
        }

        let start = offset as usize;
        for (idx, (entry_ino, kind, name)) in entries.into_iter().enumerate().skip(start) {
            let next_offset = (idx + 1) as i64;
            if reply.add(entry_ino, next_offset, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        if (flags & (libc::O_WRONLY | libc::O_RDWR | libc::O_TRUNC | libc::O_APPEND | libc::O_CREAT))
            != 0
        {
            reply.error(libc::EROFS);
            return;
        }

        let key = match self.ino_to_key.get(&ino) {
            Some(k) => k.clone(),
            None => {
                reply.error(libc::ENOENT);
                return;
            }
        };

        let handle = match key {
            NodeKey::Source(rel) => {
                let abs = self.source_path_for_rel(&rel);
                match File::open(&abs) {
                    Ok(file) => OpenHandle::RegularFile(file),
                    Err(err) => {
                        reply.error(errno_from_io(&err));
                        return;
                    }
                }
            }
            NodeKey::VirtualTrack {
                source_rel,
                track_num,
                vname,
            } => match self.get_or_build_track(ino, &source_rel, track_num, &vname) {
                Ok(TrackBacking::VirtualPlan { plan, source_path }) => {
                    match File::open(&source_path) {
                        Ok(source_file) => OpenHandle::VirtualPlan { plan, source_file },
                        Err(err) => {
                            reply.error(errno_from_io(&err));
                            return;
                        }
                    }
                }
                Ok(TrackBacking::TempFile(temp)) => match File::open(&temp.path) {
                    Ok(file) => OpenHandle::FallbackFile { file, _temp: temp },
                    Err(err) => {
                        reply.error(errno_from_io(&err));
                        return;
                    }
                },
                Err(errno) => {
                    reply.error(errno);
                    return;
                }
            },
        };

        let fh = self.next_fh;
        self.next_fh = self.next_fh.saturating_add(1);
        self.open_files.insert(fh, handle);
        // Flags = 0 (without FOPEN_KEEP_CACHE) ensures kernel drops stale page cache on open.
        reply.opened(fh, 0);
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if offset < 0 {
            reply.error(libc::EINVAL);
            return;
        }
        let Some(handle) = self.open_files.get(&fh) else {
            reply.error(libc::EBADF);
            return;
        };

        let mut buf = vec![0u8; size as usize];
        let offset_u64 = offset as u64;

        let read_res = match handle {
            OpenHandle::RegularFile(file) | OpenHandle::FallbackFile { file, .. } => {
                read_up_to_at(file, offset_u64, &mut buf)
            }
            OpenHandle::VirtualPlan { plan, source_file } => {
                plan.read_at(source_file, offset_u64, &mut buf)
            }
        };

        match read_res {
            Ok(n) => reply.data(&buf[..n]),
            Err(err) => {
                if self.verbose || self.debug {
                    eprintln!("trackfs-plan: read failed for fh={fh} at offset={offset}: {err}");
                }
                reply.error(errno_from_io(&err));
            }
        }
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        _ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.open_files.remove(&fh);
        reply.ok();
    }

    fn statfs(&mut self, _req: &Request<'_>, ino: u64, reply: ReplyStatfs) {
        let target = match self.ino_to_key.get(&ino) {
            Some(NodeKey::Source(rel)) => self.source_path_for_rel(rel),
            Some(NodeKey::VirtualTrack { source_rel, .. }) => self.source_path_for_rel(source_rel),
            None => self.source_root.clone(),
        };

        let c_path = match CString::new(target.as_os_str().as_bytes()) {
            Ok(p) => p,
            Err(_) => {
                reply.error(libc::EINVAL);
                return;
            }
        };

        let mut stv: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stv) } != 0 {
            reply.error(errno_from_io(&io::Error::last_os_error()));
            return;
        }

        reply.statfs(
            stv.f_blocks as u64,
            stv.f_bfree as u64,
            stv.f_bavail as u64,
            stv.f_files as u64,
            stv.f_ffree as u64,
            stv.f_bsize as u32,
            stv.f_namemax as u32,
            stv.f_frsize as u32,
        );
    }
}

fn read_up_to_at(file: &File, mut offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0usize;
    while total < buf.len() {
        match file.read_at(&mut buf[total..], offset) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                offset = offset.saturating_add(n as u64);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

fn parse_album_file(source_abs: &Path, debug: bool) -> Option<ParsedAlbum> {
    // 1. Try native FLAC metadata first.
    if let Ok(flac_meta) = FlacSourceMeta::read_path(source_abs) {
        let cue = match flac_meta.cuesheet() {
            Some(embedded) => match CueSheet::parse(embedded) {
                Ok(sheet) => sheet,
                Err(err) => {
                    if debug {
                        eprintln!(
                            "trackfs-plan: ignoring invalid embedded CUESHEET in '{}': {err}",
                            source_abs.display()
                        );
                    }
                    return None;
                }
            },
            None => match cue::load_external_cue(source_abs) {
                Ok(Some(sheet)) => sheet,
                Ok(None) => return None,
                Err(err) => {
                    if debug {
                        eprintln!(
                            "trackfs-plan: ignoring invalid external CUE for '{}': {err}",
                            source_abs.display()
                        );
                    }
                    return None;
                }
            },
        };
        if cue.tracks.is_empty() {
            return None;
        }
        let boundaries = match cue.sample_boundaries(u64::from(flac_meta.rate), flac_meta.total_samples)
        {
            Ok(b) => b,
            Err(err) => {
                if debug {
                    eprintln!(
                        "trackfs-plan: invalid CUE boundaries for '{}': {err}",
                        source_abs.display()
                    );
                }
                return None;
            }
        };
        return Some(ParsedAlbum {
            audio: AlbumAudioMeta::Flac(flac_meta),
            cue,
            boundaries,
        });
    }

    // 2. Try RIFF/WAVE metadata + external CUE.
    if let Ok(wave_meta) = parse_wave_meta(source_abs) {
        let cue = match cue::load_external_cue(source_abs) {
            Ok(Some(sheet)) => sheet,
            Ok(None) => return None,
            Err(err) => {
                if debug {
                    eprintln!(
                        "trackfs-plan: ignoring invalid external CUE for WAVE '{}': {err}",
                        source_abs.display()
                    );
                }
                return None;
            }
        };
        if cue.tracks.is_empty() {
            return None;
        }
        let boundaries = match cue.sample_boundaries(u64::from(wave_meta.rate), wave_meta.total_samples)
        {
            Ok(b) => b,
            Err(err) => {
                if debug {
                    eprintln!(
                        "trackfs-plan: invalid CUE boundaries for WAVE '{}': {err}",
                        source_abs.display()
                    );
                }
                return None;
            }
        };
        return Some(ParsedAlbum {
            audio: AlbumAudioMeta::Wave(wave_meta),
            cue,
            boundaries,
        });
    }

    None
}

fn parse_wave_meta(path: &Path) -> Result<WaveMeta, String> {
    let mut file = File::open(path).map_err(|e| format!("open WAVE: {e}"))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("stat WAVE: {e}"))?
        .len();
    if file_len < 44 {
        return Err("file too short to be WAVE".to_string());
    }
    let mut riff = [0u8; 12];
    file.read_exact(&mut riff)
        .map_err(|e| format!("read WAVE header: {e}"))?;
    if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".to_string());
    }

    let mut fmt_info: Option<(u32, u8, u8, u16)> = None;
    let mut data_bytes: Option<u64> = None;
    let mut pos = 12u64;

    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))
            .map_err(|e| format!("seek WAVE chunk: {e}"))?;
        let mut hdr = [0u8; 8];
        if file.read_exact(&mut hdr).is_err() {
            break;
        }
        let chunk_id = &hdr[0..4];
        let chunk_size = u64::from(u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]));
        let payload_start = pos + 8;
        let payload_end = payload_start.saturating_add(chunk_size);
        if payload_end > file_len {
            break;
        }

        if chunk_id == b"fmt " && chunk_size >= 16 {
            let read_len = (chunk_size as usize).min(40);
            let mut buf = vec![0u8; read_len];
            file.read_exact(&mut buf)
                .map_err(|e| format!("read WAVE fmt chunk: {e}"))?;
            let audio_format = u16::from_le_bytes([buf[0], buf[1]]);
            let channels = u16::from_le_bytes([buf[2], buf[3]]);
            let sample_rate = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
            let block_align = u16::from_le_bytes([buf[12], buf[13]]);
            let mut bits = u16::from_le_bytes([buf[14], buf[15]]);
            if audio_format == 0xFFFE && read_len >= 20 {
                let valid_bits = u16::from_le_bytes([buf[18], buf[19]]);
                if valid_bits > 0 {
                    bits = valid_bits;
                }
            }
            if !matches!(audio_format, 1 | 3 | 0xFFFE)
                || channels == 0
                || channels > 8
                || sample_rate == 0
                || block_align == 0
                || bits < 4
                || bits > 32
            {
                return Err("unsupported WAVE format parameters".to_string());
            }
            fmt_info = Some((sample_rate, channels as u8, bits as u8, block_align));
        } else if chunk_id == b"data" {
            data_bytes = Some(chunk_size);
        }

        if fmt_info.is_some() && data_bytes.is_some() {
            break;
        }
        let padded = chunk_size.saturating_add(chunk_size & 1);
        pos = payload_start.saturating_add(padded);
    }

    let (rate, channels, depth, block_align) =
        fmt_info.ok_or_else(|| "WAVE missing fmt chunk".to_string())?;
    let bytes = data_bytes.ok_or_else(|| "WAVE missing data chunk".to_string())?;
    let total_samples = bytes / u64::from(block_align);
    if total_samples == 0 {
        return Err("WAVE contains zero audio samples".to_string());
    }
    Ok(WaveMeta {
        rate,
        channels,
        depth,
        total_samples,
    })
}

fn find_external_art(source_abs: &Path) -> Option<PathBuf> {
    let stem = match (source_abs.parent(), source_abs.file_stem()) {
        (Some(parent), Some(s)) => parent.join(s),
        (None, Some(s)) => PathBuf::from(s),
        _ => source_abs.to_path_buf(),
    };
    let mut stem_jpg = stem.into_os_string();
    stem_jpg.push(".jpg");
    let stem_jpg = PathBuf::from(stem_jpg);
    if stem_jpg.is_file() {
        return Some(stem_jpg);
    }
    if let Some(parent) = source_abs.parent() {
        let folder_jpg = parent.join("folder.jpg");
        if folder_jpg.is_file() {
            return Some(folder_jpg);
        }
    }
    None
}

fn flatten_tags(tags: &BTreeMap<String, Vec<String>>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (key, values) in tags {
        for value in values {
            out.push((key.clone(), value.clone()));
        }
    }
    out
}

fn create_unique_temp_file(prefix: &str) -> io::Result<PathBuf> {
    let temp_dir = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = temp_dir.join(format!("{prefix}-{pid}-{seq}.flac"));
        let res = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate);
        match res {
            Ok(_file) => return Ok(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "unable to allocate unique temp file",
    ))
}

#[allow(clippy::too_many_arguments)]
fn encode_fallback_flac(
    source_path: &Path,
    is_flac_source: bool,
    start_sample: u64,
    end_sample: u64,
    expected_rate: u32,
    expected_channels: u8,
    expected_depth: u8,
    tags: &[(String, String)],
    picture_blocks: &[Vec<u8>],
    fallback_art_path: Option<&Path>,
) -> Result<Arc<TempTrackFile>, String> {
    let raw_path =
        create_unique_temp_file("trackfs-scratch").map_err(|e| format!("create scratch: {e}"))?;
    let _raw_guard = ScratchFileGuard::new(raw_path.clone());

    if is_flac_source {
        let mut decoder = Command::new("flac")
            .args([
                "-dsc",
                &format!("--skip={start_sample}"),
                &format!("--until={end_sample}"),
            ])
            .arg(source_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn flac decoder: {e}"))?;

        let decoder_stdout = decoder
            .stdout
            .take()
            .ok_or_else(|| "missing flac decoder stdout pipe".to_string())?;

        let mut enc_cmd = Command::new("flac");
        enc_cmd.args(["-sf0", "--no-padding"]);
        if let Some(art) = fallback_art_path {
            let mut arg = OsString::from("--picture=");
            arg.push(art.as_os_str());
            enc_cmd.arg(arg);
        }
        let enc_status = enc_cmd
            .arg("-o")
            .arg(&raw_path)
            .arg("-")
            .stdin(Stdio::from(decoder_stdout))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let dec_status = decoder.wait();

        let enc_ok = enc_status
            .map_err(|e| format!("run flac encoder: {e}"))?
            .success();
        let dec_ok = dec_status
            .map_err(|e| format!("wait flac decoder: {e}"))?
            .success();
        if !enc_ok || !dec_ok {
            return Err("flac decode/encode pipeline failed".to_string());
        }
    } else {
        let mut enc_cmd = Command::new("flac");
        enc_cmd.args([
            "-sf0",
            "--no-padding",
            &format!("--skip={start_sample}"),
            &format!("--until={end_sample}"),
        ]);
        if let Some(art) = fallback_art_path {
            let mut arg = OsString::from("--picture=");
            arg.push(art.as_os_str());
            enc_cmd.arg(arg);
        }
        let status = enc_cmd
            .arg("-o")
            .arg(&raw_path)
            .arg(source_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("run flac encoder on WAVE: {e}"))?;
        if !status.success() {
            return Err("flac WAVE encode failed".to_string());
        }
    }

    let raw_meta = FlacSourceMeta::read_path(&raw_path)?;
    let expected_samples = end_sample.saturating_sub(start_sample);
    if raw_meta.total_samples != expected_samples
        || raw_meta.rate != expected_rate
        || raw_meta.channels != expected_channels
        || raw_meta.depth != expected_depth
    {
        return Err(format!(
            "encoded fallback track format mismatch: got {} samples ({}Hz/{}ch/{}b), expected {} ({}Hz/{}ch/{}b)",
            raw_meta.total_samples,
            raw_meta.rate,
            raw_meta.channels,
            raw_meta.depth,
            expected_samples,
            expected_rate,
            expected_channels,
            expected_depth
        ));
    }

    let final_pictures: &[Vec<u8>] = if !picture_blocks.is_empty() {
        picture_blocks
    } else {
        &raw_meta.pictures
    };

    let mut prefix = virtual_flac::build_metadata_prefix(
        StreamInfoParams {
            rate: raw_meta.rate,
            channels: raw_meta.channels,
            depth: raw_meta.depth,
            total_samples: raw_meta.total_samples,
            min_block: raw_meta.min_block,
            max_block: raw_meta.max_block,
        },
        tags,
        final_pictures,
    )?;

    // Preserve min/max frame sizes and audio MD5 from the encoder's STREAMINFO block.
    let mut raw_file = File::open(&raw_path).map_err(|e| format!("open encoded scratch: {e}"))?;
    let mut raw_header = [0u8; 42];
    raw_file
        .read_exact(&mut raw_header)
        .map_err(|e| format!("read encoded STREAMINFO: {e}"))?;
    if prefix.len() >= 42 && &raw_header[..4] == b"fLaC" {
        prefix[12..18].copy_from_slice(&raw_header[12..18]);
        prefix[26..42].copy_from_slice(&raw_header[26..42]);
    }

    raw_file
        .seek(SeekFrom::Start(raw_meta.audio_offset))
        .map_err(|e| format!("seek encoded audio frames: {e}"))?;

    // Prefix `tmp` aligns with TMPDIR inspection conventions while staying unique & private.
    let final_path =
        create_unique_temp_file("tmp-trackfs").map_err(|e| format!("create temp track: {e}"))?;
    let mut final_guard = ScratchFileGuard::new(final_path.clone());
    let mut out_file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&final_path)
        .map_err(|e| format!("open temp track: {e}"))?;
    out_file
        .write_all(&prefix)
        .map_err(|e| format!("write temp track metadata: {e}"))?;
    io::copy(&mut raw_file, &mut out_file)
        .map_err(|e| format!("copy temp track audio: {e}"))?;
    out_file
        .flush()
        .map_err(|e| format!("flush temp track: {e}"))?;
    let size = out_file
        .metadata()
        .map_err(|e| format!("stat temp track: {e}"))?
        .len();

    let kept_path = final_guard.disarm();
    Ok(Arc::new(TempTrackFile {
        path: kept_path,
        size,
    }))
}

fn probe_flac_version() -> Option<String> {
    let output = Command::new("flac")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn validate_index_path(database: &Path, excluded_roots: &[&Path]) -> Result<PathBuf, String> {
    let raw_bytes = database.as_os_str().as_bytes();
    if raw_bytes.starts_with(b"//") || raw_bytes.starts_with(b"\\\\") {
        return Err("index DB must be on a trusted local filesystem".to_string());
    }

    let abs = make_absolute_lexical(database)
        .map_err(|e| format!("resolve index DB '{}': {e}", database.display()))?;
    let parent = abs
        .parent()
        .ok_or_else(|| "index DB requires an existing private parent directory".to_string())?;
    if !parent.is_dir() {
        return Err("index DB requires an existing private parent directory".to_string());
    }

    let canonical_parent = fs::canonicalize(parent)
        .map_err(|e| format!("canonicalize index DB directory '{}': {e}", parent.display()))?;
    let file_name = abs
        .file_name()
        .ok_or_else(|| "index DB path must name a file".to_string())?;
    let resolved = canonical_parent.join(file_name);

    for root in excluded_roots {
        let norm_root = normalize_lexical(root);
        if resolved == norm_root || resolved.starts_with(&norm_root) {
            return Err("index DB must be outside the source and mount trees".to_string());
        }
    }

    let euid = unsafe { libc::geteuid() };
    let parent_meta = fs::metadata(&canonical_parent)
        .map_err(|e| format!("inspect index DB parent '{}': {e}", canonical_parent.display()))?;
    if parent_meta.uid() != euid || (parent_meta.mode() & 0o077) != 0 {
        return Err("index DB and its parent must be private and owned by this user".to_string());
    }

    match fs::symlink_metadata(&resolved) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err("index DB must be a regular file".to_string());
            }
            if meta.uid() != euid || (meta.mode() & 0o077) != 0 {
                return Err(
                    "index DB and its parent must be private and owned by this user".to_string(),
                );
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!("inspect index DB '{}': {err}", resolved.display()));
        }
    }

    Ok(resolved)
}

fn make_absolute_lexical(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(normalize_lexical(&abs))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                has_root = true;
                out.push(Component::RootDir.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else if !has_root {
                    out.push(Component::ParentDir.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn file_type_from_metadata(meta: &fs::Metadata) -> FileType {
    let ft = meta.file_type();
    if ft.is_dir() {
        FileType::Directory
    } else if ft.is_symlink() {
        FileType::Symlink
    } else if ft.is_fifo() {
        FileType::NamedPipe
    } else if ft.is_char_device() {
        FileType::CharDevice
    } else if ft.is_block_device() {
        FileType::BlockDevice
    } else if ft.is_socket() {
        FileType::Socket
    } else {
        FileType::RegularFile
    }
}

fn unix_system_time(secs: i64, nsecs: i64) -> SystemTime {
    let nsecs = nsecs.clamp(0, 999_999_999) as u32;
    if secs >= 0 {
        UNIX_EPOCH
            .checked_add(Duration::new(secs as u64, nsecs))
            .unwrap_or(UNIX_EPOCH)
    } else {
        let abs_secs = secs.unsigned_abs();
        if nsecs == 0 {
            UNIX_EPOCH
                .checked_sub(Duration::from_secs(abs_secs))
                .unwrap_or(UNIX_EPOCH)
        } else {
            UNIX_EPOCH
                .checked_sub(Duration::new(
                    abs_secs.saturating_sub(1),
                    1_000_000_000 - nsecs,
                ))
                .unwrap_or(UNIX_EPOCH)
        }
    }
}

fn file_attr_from_metadata(ino: u64, meta: &fs::Metadata) -> FileAttr {
    let nlink = meta.nlink() as u32;
    let blksize = meta.blksize() as u32;
    let mtime = unix_system_time(meta.mtime(), meta.mtime_nsec());
    FileAttr {
        ino,
        size: meta.size(),
        blocks: meta.blocks(),
        atime: unix_system_time(meta.atime(), meta.atime_nsec()),
        mtime,
        ctime: unix_system_time(meta.ctime(), meta.ctime_nsec()),
        crtime: mtime,
        kind: file_type_from_metadata(meta),
        perm: (meta.mode() & 0o7777) as u16,
        nlink: if nlink == 0 { 1 } else { nlink },
        uid: meta.uid(),
        gid: meta.gid(),
        rdev: meta.rdev() as u32,
        blksize: if blksize == 0 { 4096 } else { blksize },
        flags: 0,
    }
}

fn errno_from_io(err: &io::Error) -> libc::c_int {
    if let Some(raw) = err.raw_os_error() {
        return raw;
    }
    match err.kind() {
        io::ErrorKind::NotFound => libc::ENOENT,
        io::ErrorKind::PermissionDenied => libc::EACCES,
        io::ErrorKind::AlreadyExists => libc::EEXIST,
        io::ErrorKind::InvalidInput => libc::EINVAL,
        io::ErrorKind::WouldBlock => libc::EAGAIN,
        io::ErrorKind::Interrupted => libc::EINTR,
        _ => libc::EIO,
    }
}

fn sha256_hex(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize_hex()
}

struct Sha256 {
    state: [u32; 8],
    len_bits: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            len_bits: 0,
            buf: [0; 64],
            buf_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.len_bits = self
            .len_bits
            .wrapping_add((data.len() as u64).wrapping_mul(8));
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let len_bits = self.len_bits;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&len_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = String::with_capacity(64);
        for word in self.state {
            for byte in word.to_be_bytes() {
                let _ = write!(out, "{byte:02x}");
            }
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        let delta = [a, b, c, d, e, f, g, h];
        for (s, x) in self.state.iter_mut().zip(delta) {
            *s = s.wrapping_add(x);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_cache_evicts_least_recently_used_entry() {
        let mut cache = LruCache::new(2);
        cache.insert("a", 1);
        cache.insert("b", 2);
        assert_eq!(cache.get(&"a"), Some(&1));
        cache.insert("c", 3);
        assert_eq!(cache.get(&"b"), None);
        assert_eq!(cache.get(&"a"), Some(&1));
        assert_eq!(cache.get(&"c"), Some(&3));
    }

    #[test]
    fn wave_header_parser_reads_standard_pcm_header() {
        let dir = std::env::temp_dir().join(format!(
            "trackfs-wave-parse-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("test.wav");

        let mut bytes = Vec::new();
        let data_len: u32 = 44100 * 4; // 1 sec stereo 16-bit
        let riff_size: u32 = 36 + data_len;
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&riff_size.to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
        bytes.extend_from_slice(&2u16.to_le_bytes()); // stereo
        bytes.extend_from_slice(&44100u32.to_le_bytes());
        bytes.extend_from_slice(&(44100u32 * 4).to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes()); // block align
        bytes.extend_from_slice(&16u16.to_le_bytes()); // bps
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        bytes.resize(bytes.len() + data_len as usize, 0);
        fs::write(&wav, &bytes).unwrap();

        let meta = parse_wave_meta(&wav).unwrap();
        assert_eq!(meta.rate, 44100);
        assert_eq!(meta.channels, 2);
        assert_eq!(meta.depth, 16);
        assert_eq!(meta.total_samples, 44100);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_matches_standard_test_vector() {
        assert_eq!(
            sha256_hex(&[b"abc"]),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
