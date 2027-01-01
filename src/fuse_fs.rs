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
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
const MAX_TRACK_CACHE_BYTES: usize = 128 * 1024 * 1024;
const MAX_CACHED_TEMP_FILES: usize = 64;
const ALBUM_CACHE_CAPACITY: usize = 256;
const INVAL_QUEUE_CAPACITY: usize = 256;
const REGULAR_TTL: Duration = Duration::from_secs(1);
const INDEX_BUSY_TIMEOUT: Duration = Duration::from_millis(250);
const FALLBACK_ENCODE_TIMEOUT: Duration = Duration::from_secs(120);
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(25);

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

/// Compact bounded LRU cache keyed by `K`, with optional strict byte budget.
struct LruCache<K, V> {
    capacity: usize,
    max_bytes: Option<usize>,
    current_bytes: usize,
    tick: u64,
    entries: HashMap<K, (u64, usize, V)>,
}

impl<K: Eq + std::hash::Hash, V> LruCache<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            max_bytes: None,
            current_bytes: 0,
            tick: 0,
            entries: HashMap::new(),
        }
    }

    fn with_byte_budget(capacity: usize, max_bytes: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            max_bytes: Some(max_bytes),
            current_bytes: 0,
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
        if let Some((last_used, _, value)) = self.entries.get_mut(key) {
            *last_used = tick;
            Some(value)
        } else {
            None
        }
    }

    fn insert(&mut self, key: K, value: V) {
        self.insert_weighted(key, value, 0);
    }

    fn insert_weighted(&mut self, key: K, value: V, weight_bytes: usize) {
        let tick = self.next_tick();
        if let Some((_, old_weight, _)) = self.entries.remove(&key) {
            self.current_bytes = self.current_bytes.saturating_sub(old_weight);
        }
        if let Some(limit) = self.max_bytes {
            if weight_bytes > limit {
                return;
            }
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.capacity
                || self
                    .max_bytes
                    .is_some_and(|limit| self.current_bytes.saturating_add(weight_bytes) > limit))
        {
            if !self.evict_oldest_matching(|_| true) {
                break;
            }
        }
        self.current_bytes = self.current_bytes.saturating_add(weight_bytes);
        self.entries.insert(key, (tick, weight_bytes, value));
    }

    fn count_matching(&self, predicate: impl Fn(&V) -> bool) -> usize {
        self.entries
            .values()
            .filter(|(_, _, v)| predicate(v))
            .count()
    }

    fn evict_oldest_matching(&mut self, mut predicate: impl FnMut(&V) -> bool) -> bool {
        let oldest_tick = self
            .entries
            .values()
            .filter(|(_, _, v)| predicate(v))
            .map(|(used, _, _)| *used)
            .min();
        let Some(target_tick) = oldest_tick else {
            return false;
        };
        let mut removed_weight = None;
        self.entries.retain(|_, (used, weight, v)| {
            if removed_weight.is_none() && *used == target_tick && predicate(v) {
                removed_weight = Some(*weight);
                false
            } else {
                true
            }
        });
        if let Some(weight) = removed_weight {
            self.current_bytes = self.current_bytes.saturating_sub(weight);
            true
        } else {
            false
        }
    }

    fn retain(&mut self, mut predicate: impl FnMut(&K, &mut V) -> bool) {
        let mut total_bytes = 0usize;
        self.entries.retain(|k, (_, weight, v)| {
            if predicate(k, v) {
                total_bytes = total_bytes.saturating_add(*weight);
                true
            } else {
                false
            }
        });
        self.current_bytes = total_bytes;
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.current_bytes = 0;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn current_bytes(&self) -> usize {
        self.current_bytes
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SourceIdentity {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
}

impl SourceIdentity {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime_ns: metadata_mtime_ns(meta),
        }
    }

    fn from_file_stat(stat: &cue::FileStatSignature) -> Self {
        Self {
            dev: stat.dev,
            ino: stat.ino,
            size: stat.size,
            mtime_ns: stat.mtime_ns,
        }
    }

    fn matches_in_place(&self, meta: &fs::Metadata) -> bool {
        self.size == meta.size() && self.mtime_ns == metadata_mtime_ns(meta)
    }
}

fn virtual_plan_memory_bytes(plan: &VirtualFlacPlan) -> usize {
    plan.prefix_len()
        .saturating_add(plan.tail.len())
        .saturating_add(plan.interior.len().saturating_mul(64))
}

#[derive(Clone)]
enum TrackBacking {
    VirtualPlan {
        plan: Arc<VirtualFlacPlan>,
        source_path: PathBuf,
        source_id: SourceIdentity,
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

    fn memory_bytes(&self) -> usize {
        match self {
            Self::VirtualPlan { plan, .. } => virtual_plan_memory_bytes(plan),
            Self::TempFile(temp) => std::mem::size_of::<TempTrackFile>()
                .saturating_add(temp.path.as_os_str().len()),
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
        source_id: SourceIdentity,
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
            track_cache: LruCache::with_byte_budget(TRACK_CACHE_CAPACITY, MAX_TRACK_CACHE_BYTES),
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
    ) -> io::Result<Option<Arc<ParsedAlbum>>> {
        let cache_key = (source_abs.to_path_buf(), freshness_digest.to_string());
        if let Some(cached) = self.album_cache.get(&cache_key) {
            return Ok(cached.clone());
        }
        // Only cache Ok(Some(_)) or genuine Ok(None); never negative-cache transient I/O errors.
        let parsed = parse_album_file(source_abs, self.debug)?.map(Arc::new);
        self.album_cache.insert(cache_key, parsed.clone());
        Ok(parsed)
    }

    fn load_album(&mut self, source_abs: &Path) -> io::Result<(String, Option<Arc<ParsedAlbum>>)> {
        let digest = cue::freshness_signature(source_abs)?.digest_hex();
        let album = self.load_album_with_digest(source_abs, &digest)?;
        Ok((digest, album))
    }

    fn evict_temp_budget_if_needed(&mut self) {
        while self.track_cache.count_matching(|b| b.is_temp()) >= MAX_CACHED_TEMP_FILES {
            if !self.track_cache.evict_oldest_matching(|b| b.is_temp()) {
                break;
            }
        }
    }

    fn resolve_track_size(
        &mut self,
        ino: u64,
        source_rel: &Path,
        track_num: u32,
        vname: &OsStr,
    ) -> Result<(u64, cue::FreshnessSignature), libc::c_int> {
        let source_abs = self.source_path_for_rel(source_rel);
        let freshness_sig =
            cue::freshness_signature(&source_abs).map_err(|e| errno_from_io(&e))?;
        let freshness_digest = freshness_sig.digest_hex();
        let vpath_key = self.vpath_cache_key(source_rel, vname);

        self.check_and_invalidate_inode(ino, &vpath_key, &freshness_digest);

        let cache_key = (vpath_key.clone(), freshness_digest.clone());
        if let Some(backing) = self.track_cache.get(&cache_key) {
            return Ok((backing.len(), freshness_sig));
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
                        return Ok((size, recheck));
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
            &freshness_sig,
            &freshness_digest,
        )?;
        Ok((backing.len(), freshness_sig))
    }

    fn get_or_build_track(
        &mut self,
        ino: u64,
        source_rel: &Path,
        track_num: u32,
        vname: &OsStr,
    ) -> Result<TrackBacking, libc::c_int> {
        let source_abs = self.source_path_for_rel(source_rel);
        let freshness_sig =
            cue::freshness_signature(&source_abs).map_err(|e| errno_from_io(&e))?;
        let freshness_digest = freshness_sig.digest_hex();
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
            &freshness_sig,
            &freshness_digest,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_track(
        &mut self,
        source_rel: &Path,
        source_abs: &Path,
        track_num: u32,
        vname: &OsStr,
        vpath_key: &str,
        freshness_sig: &cue::FreshnessSignature,
        freshness_digest: &str,
    ) -> Result<TrackBacking, libc::c_int> {
        let album = match self.load_album_with_digest(source_abs, freshness_digest) {
            Ok(Some(album)) => album,
            Ok(None) => return Err(libc::ENOENT),
            Err(err) => {
                if self.verbose || self.debug {
                    eprintln!(
                        "trackfs-plan: I/O error loading album '{}': {err}",
                        source_abs.display()
                    );
                }
                return Err(libc::EIO);
            }
        };
        let (start_sample, end_sample) = album.track_slice(track_num).ok_or(libc::ENOENT)?;
        let source_id = source_identity_from_sig(freshness_sig, source_abs)?;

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
                        source_id,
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
        let weight_bytes = backing.memory_bytes();
        if backing.is_temp() {
            self.evict_temp_budget_if_needed();
        }
        self.track_cache.insert_weighted(
            (vpath_key.to_string(), freshness_digest.to_string()),
            backing.clone(),
            weight_bytes,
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

    fn open_virtual_track(
        &mut self,
        ino: u64,
        source_rel: &Path,
        track_num: u32,
        vname: &OsStr,
    ) -> Result<OpenHandle, libc::c_int> {
        let vpath_key = self.vpath_cache_key(source_rel, vname);
        for attempt in 0..2 {
            match self.get_or_build_track(ino, source_rel, track_num, vname)? {
                TrackBacking::VirtualPlan {
                    plan,
                    source_path,
                    source_id,
                } => {
                    let source_file = File::open(&source_path).map_err(|e| errno_from_io(&e))?;
                    let fstat = source_file.metadata().map_err(|e| errno_from_io(&e))?;
                    if SourceIdentity::from_metadata(&fstat) == source_id {
                        return Ok(OpenHandle::VirtualPlan {
                            plan,
                            source_file,
                            source_id,
                        });
                    }
                    // Source mutated between plan construction/cache lookup and open();
                    // evict stale cache entries and allow one rebuild before failing with EAGAIN.
                    self.track_cache.retain(|(vp, _), _| vp != &vpath_key);
                    self.album_cache.retain(|(p, _), _| p != &source_path);
                    if attempt == 1 {
                        return Err(libc::EAGAIN);
                    }
                }
                TrackBacking::TempFile(temp) => {
                    let file = File::open(&temp.path).map_err(|e| errno_from_io(&e))?;
                    return Ok(OpenHandle::FallbackFile { file, _temp: temp });
                }
            }
        }
        Err(libc::EAGAIN)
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
        let (size, freshness_sig) = self.resolve_track_size(ino, source_rel, track_num, vname)?;
        let (mtime, ctime) = virtual_track_timestamps(&source_abs, &meta, &freshness_sig);
        let mut attr = file_attr_from_metadata(ino, &meta);
        attr.kind = FileType::RegularFile;
        attr.size = size;
        attr.blocks = (size.saturating_add(511)) / 512;
        attr.mtime = mtime;
        attr.ctime = ctime;
        attr.crtime = mtime;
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
                    match fs::symlink_metadata(&source_abs) {
                        Ok(meta) => {
                            if meta.file_type().is_file()
                                && self.naming.is_album_extension(&vp.extension)
                            {
                                match self.load_album(&source_abs) {
                                    Ok((_digest, Some(album))) => {
                                        if let Some(track) = album.cue.track(track_num) {
                                            let expected_vname = self.naming.track_filename(
                                                &vp.source_root,
                                                &vp.extension,
                                                track_num,
                                                track.title.as_deref(),
                                            );
                                            if name_str == expected_vname {
                                                let vname = OsString::from(expected_vname);
                                                let ino = self.get_or_alloc_ino(
                                                    NodeKey::VirtualTrack {
                                                        source_rel: source_rel.clone(),
                                                        track_num,
                                                        vname: vname.clone(),
                                                    },
                                                );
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
                                    Ok((_digest, None)) => {}
                                    Err(err) => {
                                        if self.verbose || self.debug {
                                            eprintln!(
                                                "trackfs-plan: I/O error loading album '{}' during lookup: {err}",
                                                source_abs.display()
                                            );
                                        }
                                        reply.error(libc::EIO);
                                        return;
                                    }
                                }
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => {
                            reply.error(errno_from_io(&err));
                            return;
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
                    match self.load_album(&child_abs) {
                        Ok((_digest, Some(_album))) => {
                            reply.error(libc::ENOENT);
                            return;
                        }
                        Ok((_digest, None)) => {}
                        Err(err) => {
                            if self.verbose || self.debug {
                                eprintln!(
                                    "trackfs-plan: I/O error loading album '{}' during lookup: {err}",
                                    child_abs.display()
                                );
                            }
                            reply.error(libc::EIO);
                            return;
                        }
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
                        match self.load_album(&child_abs) {
                            Ok((digest, Some(album))) => {
                                if self.keep_album {
                                    let album_ino =
                                        self.get_or_alloc_ino(NodeKey::Source(child_rel.clone()));
                                    entries.push((
                                        album_ino,
                                        FileType::RegularFile,
                                        file_name.clone(),
                                    ));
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
                            Ok((_digest, None)) => {}
                            Err(err) => {
                                if self.verbose || self.debug {
                                    eprintln!(
                                        "trackfs-plan: I/O error loading album '{}' during readdir: {err}",
                                        child_abs.display()
                                    );
                                }
                                reply.error(libc::EIO);
                                return;
                            }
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
            } => match self.open_virtual_track(ino, &source_rel, track_num, &vname) {
                Ok(handle) => handle,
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
            OpenHandle::VirtualPlan {
                plan,
                source_file,
                source_id,
            } => read_virtual_plan(plan, source_file, *source_id, offset_u64, &mut buf),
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

fn source_identity_from_sig(
    sig: &cue::FreshnessSignature,
    source_abs: &Path,
) -> Result<SourceIdentity, libc::c_int> {
    if let Some((_, Some(stat))) = sig.entries.first() {
        return Ok(SourceIdentity::from_file_stat(stat));
    }
    let meta = fs::metadata(source_abs).map_err(|e| errno_from_io(&e))?;
    Ok(SourceIdentity::from_metadata(&meta))
}

fn read_touches_interior(plan: &VirtualFlacPlan, offset: u64, len: usize) -> bool {
    if len == 0 || plan.is_empty() || offset >= plan.len() || plan.interior.is_empty() {
        return false;
    }
    let end = offset.saturating_add(len as u64).min(plan.len());
    let prefix_end = plan.prefix_len() as u64;
    offset < plan.tail_offset && end > prefix_end
}

fn verify_source_in_place(source_file: &File, expected: SourceIdentity) -> io::Result<()> {
    let meta = source_file.metadata()?;
    if expected.matches_in_place(&meta) {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(libc::EIO))
    }
}

fn read_virtual_plan(
    plan: &VirtualFlacPlan,
    source_file: &File,
    source_id: SourceIdentity,
    offset: u64,
    buf: &mut [u8],
) -> io::Result<usize> {
    let touches_interior = read_touches_interior(plan, offset, buf.len());
    if touches_interior {
        verify_source_in_place(source_file, source_id)?;
    }
    let n = plan.read_at(source_file, offset, buf)?;
    if touches_interior {
        verify_source_in_place(source_file, source_id)?;
    }
    Ok(n)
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

struct IoCapturingReader<R> {
    inner: R,
    last_io_error: Option<io::Error>,
}

impl<R> IoCapturingReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            last_io_error: None,
        }
    }

    fn record_error(&mut self, err: &io::Error) {
        if err.kind() != io::ErrorKind::Interrupted && self.last_io_error.is_none() {
            self.last_io_error = Some(clone_io_error(err));
        }
    }

    fn take_io_error(&mut self) -> Option<io::Error> {
        self.last_io_error.take()
    }
}

fn clone_io_error(err: &io::Error) -> io::Error {
    if let Some(code) = err.raw_os_error() {
        io::Error::from_raw_os_error(code)
    } else {
        io::Error::new(err.kind(), err.to_string())
    }
}

impl<R: Read> Read for IoCapturingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => Ok(n),
            Err(err) => {
                self.record_error(&err);
                Err(err)
            }
        }
    }
}

impl<R: Seek> Seek for IoCapturingReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match self.inner.seek(pos) {
            Ok(offset) => Ok(offset),
            Err(err) => {
                self.record_error(&err);
                Err(err)
            }
        }
    }
}

fn find_accompanying_cue_checked(source_abs: &Path) -> io::Result<Option<PathBuf>> {
    let stem = match (source_abs.parent(), source_abs.file_stem()) {
        (Some(parent), Some(s)) => parent.join(s),
        (None, Some(s)) => PathBuf::from(s),
        _ => source_abs.to_path_buf(),
    };
    for base in [source_abs, stem.as_path()] {
        for ext in cue::CUE_FILE_EXTS {
            let mut os = base.as_os_str().to_os_string();
            os.push(ext);
            let candidate = PathBuf::from(os);
            match fs::metadata(&candidate) {
                Ok(_) => return Ok(Some(candidate)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            }
        }
    }
    Ok(None)
}

fn load_external_cue_checked(
    source_abs: &Path,
) -> io::Result<Option<Result<CueSheet, cue::CueError>>> {
    let Some(cue_path) = find_accompanying_cue_checked(source_abs)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    File::open(&cue_path)?.read_to_end(&mut bytes)?;
    let text = cue::decode_cue_bytes(&bytes);
    Ok(Some(CueSheet::parse(&text)))
}

fn parse_album_file(source_abs: &Path, debug: bool) -> io::Result<Option<ParsedAlbum>> {
    let mut file = File::open(source_abs)?;
    let file_len = file.metadata()?.len();
    if file_len < 4 {
        return Ok(None);
    }

    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)?;

    // 1. Try native FLAC metadata first.
    if &magic == b"fLaC" {
        file.seek(SeekFrom::Start(0))?;
        let mut reader = IoCapturingReader::new(BufReader::new(file));
        let flac_meta = match FlacSourceMeta::read_from(&mut reader, file_len) {
            Ok(meta) => meta,
            Err(err) => {
                if let Some(io_err) = reader.take_io_error() {
                    return Err(io_err);
                }
                if debug {
                    eprintln!(
                        "trackfs-plan: ignoring invalid FLAC metadata in '{}': {err}",
                        source_abs.display()
                    );
                }
                return Ok(None);
            }
        };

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
                    return Ok(None);
                }
            },
            None => match load_external_cue_checked(source_abs)? {
                Some(Ok(sheet)) => sheet,
                None => return Ok(None),
                Some(Err(err)) => {
                    if debug {
                        eprintln!(
                            "trackfs-plan: ignoring invalid external CUE for '{}': {err}",
                            source_abs.display()
                        );
                    }
                    return Ok(None);
                }
            },
        };
        if cue.tracks.is_empty() {
            return Ok(None);
        }
        let boundaries =
            match cue.sample_boundaries(u64::from(flac_meta.rate), flac_meta.total_samples) {
                Ok(b) => b,
                Err(err) => {
                    if debug {
                        eprintln!(
                            "trackfs-plan: invalid CUE boundaries for '{}': {err}",
                            source_abs.display()
                        );
                    }
                    return Ok(None);
                }
            };
        return Ok(Some(ParsedAlbum {
            audio: AlbumAudioMeta::Flac(flac_meta),
            cue,
            boundaries,
        }));
    }

    // 2. Try RIFF/WAVE metadata + external CUE.
    if &magic == b"RIFF" {
        file.seek(SeekFrom::Start(0))?;
        let Some(wave_meta) = parse_wave_meta_from_file(&mut file, file_len)? else {
            return Ok(None);
        };
        let cue = match load_external_cue_checked(source_abs)? {
            Some(Ok(sheet)) => sheet,
            None => return Ok(None),
            Some(Err(err)) => {
                if debug {
                    eprintln!(
                        "trackfs-plan: ignoring invalid external CUE for WAVE '{}': {err}",
                        source_abs.display()
                    );
                }
                return Ok(None);
            }
        };
        if cue.tracks.is_empty() {
            return Ok(None);
        }
        let boundaries =
            match cue.sample_boundaries(u64::from(wave_meta.rate), wave_meta.total_samples) {
                Ok(b) => b,
                Err(err) => {
                    if debug {
                        eprintln!(
                            "trackfs-plan: invalid CUE boundaries for WAVE '{}': {err}",
                            source_abs.display()
                        );
                    }
                    return Ok(None);
                }
            };
        return Ok(Some(ParsedAlbum {
            audio: AlbumAudioMeta::Wave(wave_meta),
            cue,
            boundaries,
        }));
    }

    Ok(None)
}

#[cfg(test)]
fn parse_wave_meta(path: &Path) -> Result<WaveMeta, String> {
    let mut file = File::open(path).map_err(|e| format!("open WAVE: {e}"))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("stat WAVE: {e}"))?
        .len();
    parse_wave_meta_from_file(&mut file, file_len)
        .map_err(|e| format!("read WAVE: {e}"))?
        .ok_or_else(|| "invalid or unsupported WAVE file".to_string())
}

fn parse_wave_meta_from_file(file: &mut File, file_len: u64) -> io::Result<Option<WaveMeta>> {
    if file_len < 44 {
        return Ok(None);
    }
    let mut riff = [0u8; 12];
    if let Err(err) = file.read_exact(&mut riff) {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            return Ok(None);
        }
        return Err(err);
    }
    if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
        return Ok(None);
    }

    let mut fmt_info: Option<(u32, u8, u8, u16)> = None;
    let mut data_bytes: Option<u64> = None;
    let mut pos = 12u64;

    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))?;
        let mut hdr = [0u8; 8];
        if let Err(err) = file.read_exact(&mut hdr) {
            if err.kind() == io::ErrorKind::UnexpectedEof {
                break;
            }
            return Err(err);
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
            if let Err(err) = file.read_exact(&mut buf) {
                if err.kind() == io::ErrorKind::UnexpectedEof {
                    return Ok(None);
                }
                return Err(err);
            }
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
                return Ok(None);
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

    let Some((rate, channels, depth, block_align)) = fmt_info else {
        return Ok(None);
    };
    let Some(bytes) = data_bytes else {
        return Ok(None);
    };
    let total_samples = bytes / u64::from(block_align);
    if total_samples == 0 {
        return Ok(None);
    }
    Ok(Some(WaveMeta {
        rate,
        channels,
        depth,
        total_samples,
    }))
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

fn kill_and_reap(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_children_with_timeout(
    children: &mut [(&str, Child)],
    timeout: Duration,
) -> Result<Vec<ExitStatus>, String> {
    let deadline = Instant::now() + timeout;
    let mut statuses: Vec<Option<ExitStatus>> = vec![None; children.len()];
    let mut poll_delay = Duration::from_millis(2);

    loop {
        let mut all_done = true;
        for (idx, (label, child)) in children.iter_mut().enumerate() {
            if statuses[idx].is_some() {
                continue;
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    statuses[idx] = Some(status);
                }
                Ok(None) => {
                    all_done = false;
                }
                Err(err) => {
                    let msg = format!("wait flac {label}: {err}");
                    for (j, (_, other)) in children.iter_mut().enumerate() {
                        if statuses[j].is_none() {
                            kill_and_reap(other);
                        }
                    }
                    return Err(msg);
                }
            }
        }

        if all_done {
            return Ok(statuses
                .into_iter()
                .map(|s| s.expect("all child statuses populated"))
                .collect());
        }

        let now = Instant::now();
        if now >= deadline {
            for (j, (_, child)) in children.iter_mut().enumerate() {
                if statuses[j].is_none() {
                    kill_and_reap(child);
                }
            }
            return Err(format!(
                "flac fallback subprocess timed out after {}s",
                timeout.as_secs()
            ));
        }

        let remaining = deadline.saturating_duration_since(now);
        thread::sleep(poll_delay.min(remaining));
        poll_delay = (poll_delay * 2).min(CHILD_POLL_INTERVAL);
    }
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

        let Some(decoder_stdout) = decoder.stdout.take() else {
            kill_and_reap(&mut decoder);
            return Err("missing flac decoder stdout pipe".to_string());
        };

        let mut enc_cmd = Command::new("flac");
        enc_cmd.args(["-sf0", "--no-padding"]);
        if let Some(art) = fallback_art_path {
            let mut arg = OsString::from("--picture=");
            arg.push(art.as_os_str());
            enc_cmd.arg(arg);
        }
        let encoder = match enc_cmd
            .arg("-o")
            .arg(&raw_path)
            .arg("-")
            .stdin(Stdio::from(decoder_stdout))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                kill_and_reap(&mut decoder);
                return Err(format!("spawn flac encoder: {e}"));
            }
        };

        let mut children = [("decoder", decoder), ("encoder", encoder)];
        let statuses = wait_children_with_timeout(&mut children, FALLBACK_ENCODE_TIMEOUT)?;
        if !statuses[0].success() || !statuses[1].success() {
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
        let encoder = enc_cmd
            .arg("-o")
            .arg(&raw_path)
            .arg(source_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn flac encoder on WAVE: {e}"))?;

        let mut children = [("encoder", encoder)];
        let statuses = wait_children_with_timeout(&mut children, FALLBACK_ENCODE_TIMEOUT)?;
        if !statuses[0].success() {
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

fn metadata_mtime_ns(meta: &fs::Metadata) -> i128 {
    i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec())
}

fn metadata_ctime_ns(meta: &fs::Metadata) -> i128 {
    i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec())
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

fn unix_system_time_from_ns(ns: i128) -> SystemTime {
    let secs = ns.div_euclid(1_000_000_000);
    let nsecs = ns.rem_euclid(1_000_000_000);
    let secs_i64 = i64::try_from(secs).unwrap_or(if secs < 0 { i64::MIN } else { i64::MAX });
    unix_system_time(secs_i64, nsecs as i64)
}

fn virtual_track_timestamps(
    source_abs: &Path,
    source_meta: &fs::Metadata,
    freshness_sig: &cue::FreshnessSignature,
) -> (SystemTime, SystemTime) {
    let mut max_mtime_ns = metadata_mtime_ns(source_meta);
    let mut max_ctime_ns = metadata_ctime_ns(source_meta);

    for (_, stat) in &freshness_sig.entries {
        if let Some(s) = stat {
            if s.mtime_ns > max_mtime_ns {
                max_mtime_ns = s.mtime_ns;
            }
            if s.ctime_ns > max_ctime_ns {
                max_ctime_ns = s.ctime_ns;
            }
        }
    }

    if let Some(parent) = source_abs.parent() {
        if let Ok(parent_meta) = fs::metadata(parent) {
            let parent_mtime_ns = metadata_mtime_ns(&parent_meta);
            let parent_ctime_ns = metadata_ctime_ns(&parent_meta);
            if parent_mtime_ns > max_mtime_ns {
                max_mtime_ns = parent_mtime_ns;
            }
            if parent_ctime_ns > max_ctime_ns {
                max_ctime_ns = parent_ctime_ns;
            }
        }
    }

    (
        unix_system_time_from_ns(max_mtime_ns),
        unix_system_time_from_ns(max_ctime_ns),
    )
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

    fn write_test_wav(path: &Path) {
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
        fs::write(path, &bytes).unwrap();
    }

    fn make_test_fs(root: &Path) -> TrackFs {
        let naming = NamingConfig::new(
            naming::DEFAULT_TRACK_SEPARATOR,
            naming::DEFAULT_MAX_TITLE_LEN,
            naming::DEFAULT_ALBUM_EXTENSION,
            false,
            naming::DEFAULT_TRACK_EXTENSION,
        )
        .unwrap();
        let ignore_tags = cue::compile_ignore_tags_regex(cue::DEFAULT_IGNORE_TAGS).unwrap();
        let (tx, _rx) = mpsc::sync_channel(4);
        TrackFs::new(
            root.to_path_buf(),
            root.to_path_buf(),
            naming,
            ignore_tags,
            cue::DEFAULT_IGNORE_TAGS.to_string(),
            false,
            None,
            None,
            false,
            false,
            tx,
        )
    }

    #[test]
    fn byte_weighted_lru_enforces_byte_budget_and_entry_cap() {
        let mut cache = LruCache::with_byte_budget(256, 100);
        cache.insert_weighted("a", 1, 40);
        cache.insert_weighted("b", 2, 40);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.current_bytes(), 80);

        // Touch "a" so "b" becomes LRU.
        assert_eq!(cache.get(&"a"), Some(&1));

        // Adding 40 bytes exceeds 100 -> must evict "b", keeping "a" and "c".
        cache.insert_weighted("c", 3, 40);
        assert_eq!(cache.get(&"b"), None);
        assert_eq!(cache.get(&"a"), Some(&1));
        assert_eq!(cache.get(&"c"), Some(&3));
        assert_eq!(cache.current_bytes(), 80);

        // Adding 70 bytes requires evicting both "a" and "c" to fit within 100 bytes.
        cache.insert_weighted("d", 4, 70);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(&"a"), None);
        assert_eq!(cache.get(&"c"), None);
        assert_eq!(cache.get(&"d"), Some(&4));
        assert_eq!(cache.current_bytes(), 70);

        // Single oversized entry (> budget) must not be cached or evict existing entries.
        cache.insert_weighted("oversized", 99, 101);
        assert_eq!(cache.get(&"oversized"), None);
        assert_eq!(cache.get(&"d"), Some(&4));
        assert_eq!(cache.current_bytes(), 70);

        // Replacing an existing key updates byte total accurately.
        cache.insert_weighted("d", 40, 30);
        assert_eq!(cache.get(&"d"), Some(&40));
        assert_eq!(cache.current_bytes(), 30);

        // retain() recomputes byte total accurately.
        cache.insert_weighted("e", 5, 25);
        assert_eq!(cache.current_bytes(), 55);
        cache.retain(|k, _| *k == "e");
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.current_bytes(), 25);

        // Entry cap is still enforced even when byte weights fit comfortably.
        let mut entry_capped = LruCache::with_byte_budget(2, 1024);
        entry_capped.insert_weighted("x", 1, 10);
        entry_capped.insert_weighted("y", 2, 10);
        entry_capped.insert_weighted("z", 3, 10);
        assert_eq!(entry_capped.len(), 2);
        assert_eq!(entry_capped.get(&"x"), None);
        assert_eq!(entry_capped.current_bytes(), 20);

        // Verify VirtualFlacPlan memory accounting formula.
        let plan = VirtualFlacPlan {
            prefix: vec![0u8; 512],
            interior: vec![
                virtual_flac::InteriorFrame {
                    virtual_offset: 512,
                    header: vec![0u8; 8],
                    source_payload_offset: 100,
                    payload_len: 1000,
                    crc16: [0, 0],
                };
                10
            ],
            tail: vec![0u8; 128],
            tail_offset: 512 + 10100,
            total_len: 512 + 10100 + 128,
        };
        assert_eq!(virtual_plan_memory_bytes(&plan), 512 + 128 + 10 * 64);
    }

    #[test]
    fn transient_io_error_is_not_negative_cached_and_self_heals() {
        let dir = std::env::temp_dir().join(format!(
            "trackfs-transient-io-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());

        let mut track_fs = make_test_fs(&dir);

        // 1. Genuinely no CUE -> Ok(None) IS negative-cached.
        let no_cue_wav = dir.join("single.wav");
        write_test_wav(&no_cue_wav);
        let (no_cue_digest, res_none) = track_fs.load_album(&no_cue_wav).unwrap();
        assert!(res_none.is_none());
        assert!(track_fs
            .album_cache
            .entries
            .contains_key(&(no_cue_wav.clone(), no_cue_digest)));

        // 2. Transient I/O error reading CUE (directory at CUE path yields EISDIR even as root)
        //    -> returns Err, does NOT negative-cache, and self-heals once replaced by valid CUE.
        let album_wav = dir.join("album.wav");
        write_test_wav(&album_wav);
        let cue_path = dir.join("album.cue");
        fs::create_dir(&cue_path).unwrap();

        let err_digest = cue::freshness_signature(&album_wav).unwrap().digest_hex();
        let err = track_fs
            .load_album_with_digest(&album_wav, &err_digest)
            .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EISDIR));
        assert!(!track_fs
            .album_cache
            .entries
            .contains_key(&(album_wav.clone(), err_digest)));

        // Replace directory with valid CUE sheet -> self-heals immediately on next access.
        fs::remove_dir(&cue_path).unwrap();
        fs::write(
            &cue_path,
            "TITLE \"Test Album\"\nFILE \"album.wav\" WAVE\nTRACK 01 AUDIO\nTITLE \"One\"\nINDEX 01 00:00:00\n",
        )
        .unwrap();
        let (_ok_digest, loaded) = track_fs.load_album(&album_wav).unwrap();
        let album = loaded.expect("album should self-heal after transient I/O error clears");
        assert_eq!(album.cue.tracks.len(), 1);
    }

    #[test]
    fn virtual_plan_read_returns_eio_on_in_place_mutation() {
        let dir = std::env::temp_dir().join(format!(
            "trackfs-gen-read-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());

        let src = dir.join("source.bin");
        fs::write(&src, b"HEADER____PAYLOAD_BYTES____END").unwrap();
        let file = File::open(&src).unwrap();
        let id = SourceIdentity::from_metadata(&file.metadata().unwrap());

        let plan = VirtualFlacPlan {
            prefix: b"fLaC".to_vec(),
            interior: vec![virtual_flac::InteriorFrame {
                virtual_offset: 4,
                header: b"HDR".to_vec(),
                source_payload_offset: 10,
                payload_len: 13,
                crc16: [0xaa, 0xbb],
            }],
            tail: b"TAIL".to_vec(),
            tail_offset: 4 + 3 + 13 + 2,
            total_len: 4 + 3 + 13 + 2 + 4,
        };

        let mut buf = vec![0u8; plan.len() as usize];
        let n = read_virtual_plan(&plan, &file, id, 0, &mut buf).unwrap();
        assert_eq!(n, buf.len());
        assert_eq!(&buf[7..20], b"PAYLOAD_BYTES");

        // Mutate the source file in place (changing size and mtime).
        let mut writer = OpenOptions::new().write(true).append(true).open(&src).unwrap();
        writer.write_all(b"MUTATED").unwrap();
        writer.flush().unwrap();

        let mut buf2 = vec![0u8; 16];
        let err = read_virtual_plan(&plan, &file, id, 4, &mut buf2).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
    }

    #[test]
    fn wait_children_with_timeout_kills_stalled_subprocess() {
        let child = Command::new("sh")
            .args(["-c", "sleep 30"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let mut children = [("stalled", child)];
        let err = wait_children_with_timeout(&mut children, Duration::from_millis(100))
            .unwrap_err();
        assert!(err.contains("timed out"), "unexpected error: {err}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn virtual_track_timestamps_reflect_sidecar_edit_and_removal() {
        let dir = std::env::temp_dir().join(format!(
            "trackfs-sidecar-ts-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());

        let wav = dir.join("album.wav");
        let cue = dir.join("album.cue");
        let art = dir.join("folder.jpg");
        write_test_wav(&wav);
        fs::write(&cue, "TITLE \"A\"\n").unwrap();
        fs::write(&art, b"jpg-v1").unwrap();

        let meta0 = fs::symlink_metadata(&wav).unwrap();
        let sig0 = cue::freshness_signature(&wav).unwrap();
        let (mtime0, ctime0) = virtual_track_timestamps(&wav, &meta0, &sig0);

        // Wait briefly and apply a same-length in-place CUE edit.
        thread::sleep(Duration::from_millis(30));
        fs::write(&cue, "TITLE \"B\"\n").unwrap();
        let sig1 = cue::freshness_signature(&wav).unwrap();
        let (mtime1, ctime1) = virtual_track_timestamps(&wav, &meta0, &sig1);
        assert!(mtime1 > mtime0, "expected mtime1 ({mtime1:?}) > mtime0 ({mtime0:?})");
        assert!(ctime1 >= ctime0);

        // Wait briefly and remove folder.jpg -> parent dir mtime advances virtual track mtime.
        thread::sleep(Duration::from_millis(30));
        fs::remove_file(&art).unwrap();
        let sig2 = cue::freshness_signature(&wav).unwrap();
        let (mtime2, ctime2) = virtual_track_timestamps(&wav, &meta0, &sig2);
        assert!(mtime2 > mtime1, "expected mtime2 ({mtime2:?}) > mtime1 ({mtime1:?})");
        assert!(ctime2 >= ctime1);
    }
}
