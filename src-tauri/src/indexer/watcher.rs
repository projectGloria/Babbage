use crate::config::BabbageConfig;
use crate::embed::UnitStore;
use crate::embed::visual::VisualStore;
use crate::indexer::content::{
    ContentIndex, is_indexable_extension, is_indexable_file_name, read_text_content,
};
use crate::indexer::extract::image as image_util;
use crate::indexer::metadata::MetadataStore;
use crate::indexer::walker::{
    FileEntry, file_identity, is_cloud_placeholder, is_cloud_placeholder_path, prunes_for_roots,
    starts_with_any, walk_directories,
};
use notify::event::{ModifyKind, RenameMode};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// Handle to a running filesystem watcher thread.
///
/// Dropping the handle signals the thread to stop and waits for it to exit.
/// This keeps repeated `start_indexing` calls from leaving duplicate watchers
/// alive.
pub struct WatcherHandle {
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    helpers: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
}

impl WatcherHandle {
    /// Signal the watcher and any background helper threads to stop, then wait
    /// for all of them to finish.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let helpers = {
            let mut guard = self.helpers.lock();
            std::mem::take(&mut *guard)
        };
        for handle in helpers {
            let _ = handle.join();
        }
    }
}

fn track_helper(
    helpers: &Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
    handle: thread::JoinHandle<()>,
) {
    let mut guard = helpers.lock();
    guard.retain(|h| !h.is_finished());
    guard.push(handle);
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How long a path must be quiet before the watcher reads it.
const SETTLE: Duration = Duration::from_millis(400);
/// Overflow events can arrive in storms: on Linux an inotify queue overflow
/// over a large or network-backed tree reports `need_rescan`, and the signal
/// repeats while the tree keeps changing. A rescan walks every root, so
/// coalesce them instead of starting one per event.
const RESCAN_COOLDOWN: Duration = Duration::from_secs(60);
/// Extra observation for files whose mtime is still inside the retry window.
const FRESH_RETRY: Duration = Duration::from_millis(500);
/// A file written this recently is re-checked before its content is trusted.
const FRESH_WINDOW: Duration = Duration::from_secs(10);

struct PendingUpsert {
    deadline: Instant,
    first_seen: Instant,
    /// `(size, mtime_secs)` from the previous settle attempt. A changing
    /// fingerprint means the writer is still active, so keep waiting.
    fingerprint: Option<(u64, u64)>,
}

/// Coalesces create/modify events per path and delays them until they settle.
#[derive(Default)]
struct PendingUpserts {
    paths: HashMap<PathBuf, PendingUpsert>,
}

impl PendingUpserts {
    fn note(&mut self, path: PathBuf, now: Instant) {
        self.paths
            .entry(path)
            .and_modify(|pending| pending.deadline = now + SETTLE)
            .or_insert(PendingUpsert {
                deadline: now + SETTLE,
                first_seen: now,
                fingerprint: None,
            });
    }

    fn due(&mut self, now: Instant) -> Vec<(PathBuf, PendingUpsert)> {
        let mut ready: Vec<PathBuf> = self
            .paths
            .iter()
            .filter(|(_, pending)| pending.deadline <= now)
            .map(|(path, _)| path.clone())
            .collect();
        // Process shallow parent directories before nested files so newly
        // created children resolve their parent index properly.
        ready.sort_by_key(|p| p.components().count());
        ready
            .into_iter()
            .filter_map(|path| self.paths.remove(&path).map(|pending| (path, pending)))
            .collect()
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.paths.values().map(|pending| pending.deadline).min()
    }

    fn len(&self) -> usize {
        self.paths.len()
    }
}

fn modified_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Applies a settled path, re-queueing fresh files until their size and mtime
/// stop moving (browser saves often create then keep writing).
#[allow(clippy::too_many_arguments)]
fn apply_settled(
    path: PathBuf,
    pending: PendingUpsert,
    now: Instant,
    cfg: &BabbageConfig,
    metadata: &Arc<RwLock<MetadataStore>>,
    content_index: &Arc<RwLock<Option<ContentIndex>>>,
    unit_store: &Arc<RwLock<UnitStore>>,
    visual_store: &Arc<RwLock<VisualStore>>,
    queue: &mut PendingUpserts,
) {
    let Ok(meta) = std::fs::metadata(&path) else {
        handle_path_remove(&path, metadata, content_index, unit_store, visual_store);
        return;
    };

    let fingerprint = (meta.len(), modified_secs(&meta));
    let fresh = now
        .checked_duration_since(pending.first_seen)
        .is_some_and(|elapsed| elapsed < FRESH_WINDOW)
        && SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .map(|now| now.as_secs().saturating_sub(fingerprint.1) < FRESH_WINDOW.as_secs())
            .unwrap_or(false);

    if fresh && meta.is_file() && pending.fingerprint != Some(fingerprint) {
        queue.paths.insert(
            path,
            PendingUpsert {
                deadline: now + FRESH_RETRY,
                first_seen: pending.first_seen,
                fingerprint: Some(fingerprint),
            },
        );
        return;
    }

    if is_path_excluded(&path, cfg) || !path.exists() {
        if !path.exists() {
            handle_path_remove(&path, metadata, content_index, unit_store, visual_store);
        }
        return;
    }

    handle_file_upsert(&path, metadata, content_index);
}

pub fn start_file_watcher(
    watched_dirs: Vec<PathBuf>,
    metadata: Arc<RwLock<MetadataStore>>,
    content_index: Arc<RwLock<Option<ContentIndex>>>,
    unit_store: Arc<RwLock<UnitStore>>,
    visual_store: Arc<RwLock<VisualStore>>,
    config: Arc<RwLock<BabbageConfig>>,
    watcher_ok: Arc<AtomicBool>,
) -> WatcherHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let helpers = Arc::new(Mutex::new(Vec::new()));
    let helpers_thread = Arc::clone(&helpers);
    watcher_ok.store(false, Ordering::SeqCst);

    let thread = thread::spawn(move || {
        run_watcher(
            watched_dirs,
            metadata,
            content_index,
            unit_store,
            visual_store,
            config,
            stop_thread,
            helpers_thread,
            watcher_ok,
        );
    });

    WatcherHandle {
        stop,
        thread: Some(thread),
        helpers,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_watcher(
    watched_dirs: Vec<PathBuf>,
    metadata: Arc<RwLock<MetadataStore>>,
    content_index: Arc<RwLock<Option<ContentIndex>>>,
    unit_store: Arc<RwLock<UnitStore>>,
    visual_store: Arc<RwLock<VisualStore>>,
    config: Arc<RwLock<BabbageConfig>>,
    stop: Arc<AtomicBool>,
    helpers: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
    watcher_ok: Arc<AtomicBool>,
) {
    let (tx, rx) = channel::<notify::Result<Event>>();

    let mut watcher = match RecommendedWatcher::new(tx, Config::default()) {
        Ok(w) => w,
        Err(e) => {
            crate::say_err!("[Babbage Watcher] Failed to initialize watcher: {}", e);
            watcher_ok.store(false, Ordering::SeqCst);
            return;
        }
    };

    // Report live indexing only once a watch is actually registered. The flag
    // used to be set before the loop, so an exhausted inotify limit, a
    // network mount or a denied FSEvents subscription still looked healthy
    // while nothing was being watched.
    let mut registered = 0usize;
    for root in &watched_dirs {
        if !root.exists() {
            continue;
        }
        match watcher.watch(root, RecursiveMode::Recursive) {
            Ok(()) => {
                registered += 1;
                crate::say!("[Babbage Watcher] Watching {}", root.display());
            }
            Err(error) => {
                crate::say_err!(
                    "[Babbage Watcher] Failed to watch {}: {}",
                    root.display(),
                    error
                );
            }
        }
    }
    watcher_ok.store(registered > 0, Ordering::SeqCst);

    let mut pending = PendingUpserts::default();
    let mut pending_commits = 0;
    let mut last_commit = SystemTime::now();
    let mut last_rescan: Option<Instant> = None;
    let rescan_running = Arc::new(AtomicBool::new(false));

    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }

        let cfg = config.read().clone();
        let now = Instant::now();

        // Apply paths that have been quiet for the settle window. Pausing only
        // gates reads/indexing; removes and renames are still applied below.
        if !cfg.pause_indexing {
            for (path, entry) in pending.due(now) {
                apply_settled(
                    path,
                    entry,
                    now,
                    &cfg,
                    &metadata,
                    &content_index,
                    &unit_store,
                    &visual_store,
                    &mut pending,
                );
                pending_commits += 1;
            }
        }

        // Drain all available events in a batch (coalescing) instead of
        // one-at-a-time. Read config once per batch, not per event.
        let mut batch_count = 0;
        loop {
            match rx.try_recv() {
                Ok(Ok(event)) => {
                    pending_commits += handle_event(
                        &event,
                        &cfg,
                        &metadata,
                        &content_index,
                        &unit_store,
                        &visual_store,
                        &stop,
                        &helpers,
                        &mut pending,
                        Instant::now(),
                    );
                    maybe_spawn_rescan(
                        event.need_rescan(),
                        &mut last_rescan,
                        &watched_dirs,
                        &cfg,
                        &metadata,
                        &content_index,
                        &unit_store,
                        &visual_store,
                        &rescan_running,
                        &stop,
                        &helpers,
                    );
                    batch_count += 1;
                    if batch_count >= 100 {
                        break; // Process max 100 per batch to avoid blocking
                    }
                }
                Ok(Err(e)) => {
                    crate::say_err!("[Babbage Watcher] Error event: {:?}", e);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    // No more events; fall through to commit check
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    return; // Channel closed
                }
            }
        }

        // If no events were drained, wait until the next settle deadline (or a
        // short timeout so pause/unpause and shutdown stay responsive).
        if batch_count == 0 {
            let wait = if cfg.pause_indexing {
                Duration::from_millis(500)
            } else {
                pending
                    .next_deadline()
                    .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or(Duration::from_millis(500))
                    .clamp(Duration::from_millis(50), Duration::from_millis(500))
            };
            match rx.recv_timeout(wait) {
                Ok(Ok(event)) => {
                    pending_commits += handle_event(
                        &event,
                        &cfg,
                        &metadata,
                        &content_index,
                        &unit_store,
                        &visual_store,
                        &stop,
                        &helpers,
                        &mut pending,
                        Instant::now(),
                    );
                    maybe_spawn_rescan(
                        event.need_rescan(),
                        &mut last_rescan,
                        &watched_dirs,
                        &cfg,
                        &metadata,
                        &content_index,
                        &unit_store,
                        &visual_store,
                        &rescan_running,
                        &stop,
                        &helpers,
                    );
                }
                Ok(Err(e)) => {
                    crate::say_err!("[Babbage Watcher] Error event: {:?}", e);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break;
                }
            }
        }

        // Periodic Tantivy commit if needed
        if pending_commits > 0
            && let Ok(elapsed) = last_commit.elapsed()
            && (elapsed >= Duration::from_secs(3)
                || pending_commits > 50
                || (pending.len() == 0 && pending_commits > 0))
        {
            if let Some(c_index) = content_index.read().as_ref() {
                let _ = c_index.commit();
            }
            pending_commits = 0;
            last_commit = SystemTime::now();
        }
    }

    // Flush anything still pending before the thread exits.
    if pending_commits > 0
        && let Some(c_index) = content_index.read().as_ref()
    {
        let _ = c_index.commit();
    }
}

/// True when another overflow rescan is allowed at `now`.
fn rescan_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|last| now.saturating_duration_since(last) >= RESCAN_COOLDOWN)
}

/// Starts an overflow rescan when the cooldown allows it and nothing is
/// already running. Returns whether a rescan was actually started.
#[allow(clippy::too_many_arguments)]
fn maybe_spawn_rescan(
    need_rescan: bool,
    last_rescan: &mut Option<Instant>,
    watched_dirs: &[PathBuf],
    cfg: &BabbageConfig,
    metadata: &Arc<RwLock<MetadataStore>>,
    content_index: &Arc<RwLock<Option<ContentIndex>>>,
    unit_store: &Arc<RwLock<UnitStore>>,
    visual_store: &Arc<RwLock<VisualStore>>,
    running: &Arc<AtomicBool>,
    stop: &Arc<AtomicBool>,
    helpers: &Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
) {
    let now = Instant::now();
    if !need_rescan || !rescan_due(*last_rescan, now) || stop.load(Ordering::SeqCst) {
        return;
    }
    if spawn_rescan(
        watched_dirs,
        cfg,
        metadata,
        content_index,
        unit_store,
        visual_store,
        running,
        stop,
        helpers,
    ) {
        *last_rescan = Some(now);
    }
}

/// Reconciles the whole watched tree after a platform overflow/rescan signal.
///
/// Returns `false` when a rescan is already in flight; the running pass is
/// walking the same tree, so overlapping is never useful.
#[allow(clippy::too_many_arguments)]
fn spawn_rescan(
    watched_dirs: &[PathBuf],
    cfg: &BabbageConfig,
    metadata: &Arc<RwLock<MetadataStore>>,
    content_index: &Arc<RwLock<Option<ContentIndex>>>,
    unit_store: &Arc<RwLock<UnitStore>>,
    visual_store: &Arc<RwLock<VisualStore>>,
    running: &Arc<AtomicBool>,
    stop: &Arc<AtomicBool>,
    helpers: &Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
) -> bool {
    if running.swap(true, Ordering::SeqCst) {
        return false;
    }
    let dirs = watched_dirs.to_vec();
    let cfg = cfg.clone();
    let metadata = Arc::clone(metadata);
    let content_index = Arc::clone(content_index);
    let unit_store = Arc::clone(unit_store);
    let visual_store = Arc::clone(visual_store);
    let running = Arc::clone(running);
    let stop = Arc::clone(stop);
    let handle = thread::spawn(move || {
        struct ResetRunning(Arc<AtomicBool>);
        impl Drop for ResetRunning {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _reset = ResetRunning(running);
        let changed = rescan_watched_dirs(
            &dirs,
            &cfg,
            &metadata,
            &content_index,
            &unit_store,
            &visual_store,
            &stop,
        );
        if changed > 0 {
            crate::say_err!("[Babbage Watcher] Rescan reconciled {} paths", changed);
        }
    });
    track_helper(helpers, handle);
    true
}

fn rescan_watched_dirs(
    watched_dirs: &[PathBuf],
    cfg: &BabbageConfig,
    metadata: &Arc<RwLock<MetadataStore>>,
    content_index: &Arc<RwLock<Option<ContentIndex>>>,
    unit_store: &Arc<RwLock<UnitStore>>,
    visual_store: &Arc<RwLock<VisualStore>>,
    stop: &Arc<AtomicBool>,
) -> usize {
    if stop.load(Ordering::SeqCst) {
        return 0;
    }
    let entries = walk_directories(watched_dirs, &cfg.excluded_dirs, cfg.include_ignored);
    if stop.load(Ordering::SeqCst) {
        return 0;
    }
    let seen: HashSet<PathBuf> = entries.iter().map(|entry| entry.path.clone()).collect();

    let mut changed = 0;
    for entry in &entries {
        if stop.load(Ordering::SeqCst) {
            return changed;
        }
        if is_path_excluded(&entry.path, cfg) {
            continue;
        }
        // A rescan exists to reconcile paths the watcher may have missed, not
        // to re-read the tree. Skipping unchanged entries is what keeps an
        // overflow storm from turning into a full-corpus re-index (large
        // corpora on mounted drives overflow inotify regularly). Pending
        // entries are still retried, and a changed file always differs in at
        // least one of mtime/size.
        let unchanged = metadata
            .read()
            .get(&entry.path)
            .is_some_and(|existing| super::is_unchanged(&existing, entry));
        if unchanged {
            continue;
        }
        handle_file_upsert(&entry.path, metadata, content_index);
        changed += 1;
    }

    if stop.load(Ordering::SeqCst) {
        return changed;
    }

    // Only roots that can be read can prove a path is gone; unmounted drives
    // keep their metadata.
    let available: Vec<&PathBuf> = watched_dirs
        .iter()
        .filter(|root| std::fs::read_dir(root).is_ok())
        .collect();
    let stale: Vec<PathBuf> = {
        let store = metadata.read();
        (0..store.len())
            .filter_map(|index| {
                let path = store.path(index as u32);
                if available.iter().any(|root| path.starts_with(root)) && !seen.contains(&path) {
                    Some(path)
                } else {
                    None
                }
            })
            .collect()
    };
    for path in &stale {
        if stop.load(Ordering::SeqCst) {
            return changed;
        }
        handle_path_remove(path, metadata, content_index, unit_store, visual_store);
        changed += 1;
    }

    if !stop.load(Ordering::SeqCst)
        && let Some(c_index) = content_index.read().as_ref()
    {
        let _ = c_index.commit();
    }
    changed
}

fn is_path_excluded(path: &Path, cfg: &BabbageConfig) -> bool {
    // Babbage's own runtime data (index, SQLite WAL, thumbnails, OCR packs)
    // lives under `config_dir()` and is written while the watcher runs. On
    // macOS that path is not hidden, so every write would otherwise be
    // re-indexed through these very events. Pruned by path, matching the
    // crawler's `runtime_dir_prunes`.
    if starts_with_any(path, &prunes_for_roots(&cfg.watched_dirs)) {
        return true;
    }
    // Honour the ignore files the crawler used, so the watcher and the crawl
    // agree about what belongs in the index.
    if crate::indexer::ignore::is_active_ignored(path, path.is_dir()) {
        return true;
    }
    if !path.is_dir() && cfg.is_extension_excluded(path) {
        return true;
    }
    path.components().any(|component| {
        component
            .as_os_str()
            .to_str()
            .map(|name| {
                let is_sensitive = crate::indexer::walker::SENSITIVE_NAMES
                    .iter()
                    .any(|s| name.eq_ignore_ascii_case(s))
                    || name.to_ascii_lowercase().ends_with(".env");
                // Hidden/dot entries and sensitive directories are excluded.
                is_sensitive
                    || (cfg.skip_hidden && name.starts_with('.'))
                    || cfg.is_dir_excluded(name)
            })
            .unwrap_or(false)
    })
}

/// Applies a single watcher event, returning how many index mutations occurred.
#[allow(clippy::too_many_arguments)]
fn handle_event(
    event: &Event,
    cfg: &BabbageConfig,
    metadata: &Arc<RwLock<MetadataStore>>,
    content_index: &Arc<RwLock<Option<ContentIndex>>>,
    unit_store: &Arc<RwLock<UnitStore>>,
    visual_store: &Arc<RwLock<VisualStore>>,
    stop: &Arc<AtomicBool>,
    helpers: &Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
    pending: &mut PendingUpserts,
    now: Instant,
) -> usize {
    let mut changes = 0;

    match &event.kind {
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) => {
            // `paths` is ordered (from, to) for this event kind.
            if event.paths.len() >= 2 {
                let old_path = &event.paths[0];
                let new_path = &event.paths[1];

                let old_excluded = is_path_excluded(old_path, cfg);
                let new_excluded = is_path_excluded(new_path, cfg);

                if new_path.is_dir() {
                    // Moving a directory does not produce per-child events, so
                    // the whole subtree has to be translated to the new prefix
                    // (and its content re-indexed) instead of being dropped.
                    if !new_excluded {
                        handle_directory_rename(
                            old_path,
                            new_path,
                            cfg,
                            metadata,
                            content_index,
                            stop,
                            helpers,
                        );
                        changes += 1;
                    } else if !old_excluded {
                        // Moved into an excluded location: drop the subtree.
                        handle_path_remove(old_path, metadata, content_index, unit_store, visual_store);
                        changes += 1;
                    }
                } else {
                    if !old_excluded {
                        handle_path_remove(old_path, metadata, content_index, unit_store, visual_store);
                        changes += 1;
                    }
                    if !new_excluded {
                        pending.note(new_path.clone(), now);
                        changes += 1;
                    }
                }
            }
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => {
            // Removes are safe during a pause: they only drop stale rows.
            for path in &event.paths {
                if !is_path_excluded(path, cfg) {
                    handle_path_remove(path, metadata, content_index, unit_store, visual_store);
                    changes += 1;
                }
            }
        }
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => {
            for path in &event.paths {
                if !is_path_excluded(path, cfg) {
                    pending.note(path.clone(), now);
                    changes += 1;
                }
            }
        }
        EventKind::Modify(ModifyKind::Name(_)) => {
            // Rename direction unknown: reconcile using the current filesystem state.
            for path in &event.paths {
                if is_path_excluded(path, cfg) {
                    continue;
                }
                if path.exists() {
                    pending.note(path.clone(), now);
                } else {
                    handle_path_remove(path, metadata, content_index, unit_store, visual_store);
                }
                changes += 1;
            }
        }
        EventKind::Remove(_) => {
            for path in &event.paths {
                if !is_path_excluded(path, cfg) {
                    handle_path_remove(path, metadata, content_index, unit_store, visual_store);
                    changes += 1;
                }
            }
        }
        EventKind::Create(_) | EventKind::Modify(_) => {
            for path in &event.paths {
                if !is_path_excluded(path, cfg) {
                    pending.note(path.clone(), now);
                    changes += 1;
                }
            }
        }
        _ => {}
    }

    changes
}

/// Recomputes screenshot-burst membership for one image after its perceptual
/// hash and extracted text are known. Grouping is best-effort and never blocks
/// indexing.
fn assign_image_burst(path: &Path, content: Option<&str>, metadata: &Arc<RwLock<MetadataStore>>) {
    let Some(db) = metadata.read().db() else {
        return;
    };
    let signature = content
        .map(crate::indexer::burst::line_signature)
        .unwrap_or_default();
    let Ok(updates) = db.set_image_text_sig(path, &signature) else {
        metadata.write().clear_burst_for_path(path);
        return;
    };
    if !updates.is_empty() {
        metadata.write().apply_bursts(&updates);
    }
    match db.assign_burst_for_path(path) {
        Ok(updates) if !updates.is_empty() => metadata.write().apply_bursts(&updates),
        _ => metadata.write().clear_burst_for_path(path),
    }
}

/// Applies a directory rename that the watcher reported as a single event.
///
/// Rewrites the stored subtree under the metadata write lock (one database
/// transaction), drops the content documents that belonged to the old paths,
/// and then walks the new directory in a short-lived thread to restore content
/// without waiting for a restart.
fn handle_directory_rename(
    old_path: &Path,
    new_path: &Path,
    cfg: &BabbageConfig,
    metadata: &Arc<RwLock<MetadataStore>>,
    content_index: &Arc<RwLock<Option<ContentIndex>>>,
    stop: &Arc<AtomicBool>,
    helpers: &Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
) {
    let old_paths = metadata.write().rename_prefix(old_path, new_path);

    let old_root = old_path.to_path_buf();
    let new_dir = new_path.to_path_buf();
    let excluded_dirs = cfg.excluded_dirs.clone();
    let include_ignored = cfg.include_ignored;
    let cfg_clone = cfg.clone();
    let metadata = Arc::clone(metadata);
    let content_index = Arc::clone(content_index);
    let stop = Arc::clone(stop);

    // A large directory move can take a while; re-index it off the watcher
    // thread so event draining is not blocked.
    let handle = thread::spawn(move || {
        // Move each document to its new path using the text already stored
        // in the index. File identity is not the path, so a rename must not
        // re-run extraction (OCR, PDF parsing) for content we already have.
        let mut moved: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
        if let Some(c_index) = content_index.read().as_ref() {
            for old in &old_paths {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(rel) = old.strip_prefix(&old_root) else {
                    let _ = c_index.remove(old);
                    continue;
                };
                let new = new_dir.join(rel);
                if let Some(text) = c_index.get_stored_text(old) {
                    let entry = metadata.read().get(&new);
                    if let Some(entry) = entry {
                        let _ = c_index.add_or_update(
                            &new,
                            &entry.name,
                            &text,
                            entry.modified,
                            entry.size,
                            entry.extension,
                        );
                        moved.insert(new);
                    }
                }
                let _ = c_index.remove(old);
            }
            let _ = c_index.commit();
        }

        if stop.load(Ordering::SeqCst) {
            return;
        }

        // Repair walk: picks up entries the index did not know about (new
        // files moved in, or documents stored without their text).
        let entries = walk_directories(
            std::slice::from_ref(&new_dir),
            &excluded_dirs,
            include_ignored,
        );
        let mut pending_commits = 0usize;

        for entry in entries {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            if moved.contains(&entry.path) {
                continue;
            }
            if !entry.is_dir && cfg_clone.is_extension_excluded(&entry.path) {
                continue;
            }
            let is_indexable = !entry.is_dir
                && (is_indexable_extension(entry.extension)
                    || is_indexable_file_name(&entry.name)
                    || crate::indexer::extract::external::handles(&entry.path));
            let path = entry.path.clone();
            let name = entry.name.clone();
            let modified = entry.modified;
            let size = entry.size;
            let extension = entry.extension;
            let is_image = entry
                .extension
                .is_some_and(image_util::is_supported_image_extension);

            metadata.write().add(entry);

            let image_db = metadata.read().db();
            let mut image_hashed = false;
            if is_image
                && !is_cloud_placeholder_path(&path)
                && let (Some((width, height)), Some(phash)) =
                    (image_util::dimensions(&path), image_util::phash64(&path))
                && let Some(db) = image_db.as_ref()
                && let Ok(updates) = db.set_image_meta(&path, width, height, phash)
            {
                image_hashed = true;
                if !updates.is_empty() {
                    metadata.write().apply_bursts(&updates);
                }
            }
            if is_image && !is_cloud_placeholder_path(&path) && !image_hashed {
                if let Some(db) = image_db.as_ref()
                    && let Ok(updates) = db.clear_image_hash(&path)
                    && !updates.is_empty()
                {
                    metadata.write().apply_bursts(&updates);
                }
                metadata.write().clear_burst_for_path(&path);
            }

            // Cloud placeholders keep metadata only: reading them would
            // download the file.
            if !is_indexable || is_cloud_placeholder_path(&path) {
                continue;
            }

            let content = read_text_content(
                &path,
                crate::indexer::extract::content_max_text_bytes() as u64,
            );
            if let Some(content) = content.as_deref()
                && let Some(c_index) = content_index.read().as_ref()
            {
                let _ = c_index.add_or_update(&path, &name, content, modified, size, extension);
                pending_commits += 1;
                if pending_commits >= 1000 {
                    let _ = c_index.commit();
                    pending_commits = 0;
                }
            }
            if is_image {
                assign_image_burst(&path, content.as_deref(), &metadata);
            }
        }

        if !stop.load(Ordering::SeqCst)
            && let Some(c_index) = content_index.read().as_ref()
        {
            let _ = c_index.commit();
        }
    });
    track_helper(helpers, handle);
}

fn handle_file_upsert(
    path: &Path,
    metadata: &Arc<RwLock<MetadataStore>>,
    content_index: &Arc<RwLock<Option<ContentIndex>>>,
) {
    // Skip entries whose parent directory is already gone: creating them would
    // leave orphan rows behind after a directory removal.
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        return;
    }

    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(_) => return,
    };

    let is_dir = meta.is_dir();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let extension = if is_dir {
        None
    } else {
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|s| s.to_lowercase())
    };

    let size = meta.len();
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (dev, ino) = file_identity(&meta);
    let char_bloom = crate::search::fuzzy::compute_char_mask(&name);

    let entry = FileEntry {
        id: 0,
        path: path.to_path_buf(),
        name: name.clone(),
        extension: crate::indexer::walker::intern_extension(extension.as_deref()),
        size,
        modified,
        is_dir,
        dev,
        ino,
        char_bloom,
        content_pending: false,
    };

    metadata.write().add(entry);

    // Image dimensions and perceptual hash are best-effort so duplicate
    // detection stays fresh for changed files. Thumbnails remain lazy and are
    // only generated by the `get_thumbnail` command.
    let is_image = extension
        .as_deref()
        .is_some_and(image_util::is_supported_image_extension);
    let image_db = metadata.read().db();
    let mut image_hashed = false;
    if !is_dir
        && is_image
        && !is_cloud_placeholder(&meta)
        && let (Some((width, height)), Some(phash)) =
            (image_util::dimensions(path), image_util::phash64(path))
        && let Some(db) = image_db.as_ref()
        && let Ok(updates) = db.set_image_meta(path, width, height, phash)
    {
        image_hashed = true;
        if !updates.is_empty() {
            metadata.write().apply_bursts(&updates);
        }
    }
    if !is_dir && is_image && !is_cloud_placeholder(&meta) && !image_hashed {
        if let Some(db) = image_db.as_ref()
            && let Ok(updates) = db.clear_image_hash(path)
            && !updates.is_empty()
        {
            metadata.write().apply_bursts(&updates);
        }
        metadata.write().clear_burst_for_path(path);
    }

    let content = if !is_dir
        && (is_indexable_extension(extension.as_deref())
            || is_indexable_file_name(&name)
            || crate::indexer::extract::external::handles(path))
        && !is_cloud_placeholder(&meta)
    {
        // Match the crawl's configured cap. A hard-coded 100 KB truncated the
        // first save of any larger file, and the content index kept that
        // truncated document until the next full crawl.
        read_text_content(path, crate::indexer::extract::content_max_text_bytes() as u64)
    } else {
        None
    };
    if let Some(content) = content.as_deref()
        && let Some(c_index) = content_index.read().as_ref()
    {
        let _ = c_index.add_or_update(
            path,
            &name,
            content,
            modified,
            meta.len(),
            extension.as_deref(),
        );
    }

    if !is_dir && is_image && !is_cloud_placeholder(&meta) {
        assign_image_burst(path, content.as_deref(), metadata);
    }
}

/// Removes a path from metadata, content index, and in-memory semantic/visual stores.
///
/// When the path was a directory, every indexed descendant is removed as well,
/// since the filesystem no longer reports individual removals for all children.
fn handle_path_remove(
    path: &Path,
    metadata: &Arc<RwLock<MetadataStore>>,
    content_index: &Arc<RwLock<Option<ContentIndex>>>,
    unit_store: &Arc<RwLock<UnitStore>>,
    visual_store: &Arc<RwLock<VisualStore>>,
) {
    let existing = metadata.read().get(path);
    let was_dir = existing.as_ref().map(|entry| entry.is_dir).unwrap_or(false);

    if !was_dir {
        let node_id = existing.map(|entry| entry.id).unwrap_or(0);
        metadata.write().remove(path);
        if let Some(c_index) = content_index.read().as_ref() {
            let _ = c_index.remove(path);
        }
        if node_id > 0 {
            let mut ids = HashSet::with_capacity(1);
            ids.insert(node_id);
            unit_store.write().remove_units_for_nodes(&ids);
            visual_store.write().remove_node(node_id);
        }
        return;
    }

    // Find descendants before removing the directory itself: the lookup walks
    // parent links from the directory's slot instead of materialising every
    // entry, and the removal is one compaction instead of one per file.
    let mut doomed = metadata.read().descendant_paths(path);
    doomed.push(path.to_path_buf());
    let doomed_ids: HashSet<u64> = {
        let store = metadata.read();
        doomed
            .iter()
            .filter_map(|p| store.get(p).map(|e| e.id))
            .filter(|&id| id > 0)
            .collect()
    };
    metadata.write().remove_many(&doomed);
    if let Some(c_index) = content_index.read().as_ref() {
        let _ = c_index.remove_many(&doomed);
    }
    if !doomed_ids.is_empty() {
        unit_store.write().remove_units_for_nodes(&doomed_ids);
        let mut vs = visual_store.write();
        for id in &doomed_ids {
            vs.remove_node(*id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::metadata_db::MetadataDb;
    use notify::event::{CreateKind, RemoveKind};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "babbage-watcher-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn store(dir: &Path) -> Arc<RwLock<MetadataStore>> {
        let db = MetadataDb::open_in_dir(dir).expect("open metadata db");
        Arc::new(RwLock::new(MetadataStore::with_db(db)))
    }

    fn no_content() -> Arc<RwLock<Option<ContentIndex>>> {
        Arc::new(RwLock::new(None))
    }

    fn no_units() -> Arc<RwLock<UnitStore>> {
        Arc::new(RwLock::new(UnitStore::new(256)))
    }

    fn no_visuals() -> Arc<RwLock<VisualStore>> {
        Arc::new(RwLock::new(VisualStore::default()))
    }

    fn no_stop() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    fn no_helpers() -> Arc<Mutex<Vec<thread::JoinHandle<()>>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    fn event(kind: EventKind, paths: &[&Path]) -> Event {
        let mut event = Event::new(kind);
        for path in paths {
            event = event.add_path(path.to_path_buf());
        }
        event
    }

    fn settle_old(
        path: PathBuf,
        cfg: &BabbageConfig,
        metadata: &Arc<RwLock<MetadataStore>>,
        content_index: &Arc<RwLock<Option<ContentIndex>>>,
    ) {
        let now = Instant::now();
        let pending = PendingUpsert {
            deadline: now,
            first_seen: now - FRESH_WINDOW - Duration::from_secs(1),
            fingerprint: None,
        };
        let mut queue = PendingUpserts::default();
        let units = no_units();
        let visuals = no_visuals();
        apply_settled(
            path,
            pending,
            now,
            cfg,
            metadata,
            content_index,
            &units,
            &visuals,
            &mut queue,
        );
        assert!(queue.len() == 0, "old files settle immediately");
    }

    #[test]
    fn events_are_coalesced_until_the_settle_deadline() {
        let now = Instant::now();
        let mut queue = PendingUpserts::default();
        queue.note(PathBuf::from("/tmp/a"), now);
        queue.note(PathBuf::from("/tmp/a"), now + Duration::from_millis(100));

        assert_eq!(queue.len(), 1);
        assert!(queue.due(now + Duration::from_millis(499)).is_empty());
        assert_eq!(queue.due(now + Duration::from_millis(501)).len(), 1);
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn create_event_waits_for_settle_before_indexing() {
        let dir = temp_dir("settle");
        let file = dir.join("note.txt");
        std::fs::write(&file, "hello").unwrap();
        // Watch the temp root explicitly: on Windows the default watched root
        // (home) prunes `~\AppData`, which contains this test's temp directory
        // and would exclude every event here.
        let cfg = BabbageConfig {
            watched_dirs: vec![dir.clone()],
            ..BabbageConfig::default()
        };
        let metadata = store(&dir);
        let content_index = no_content();
        let units = no_units();
        let visuals = no_visuals();
        let stop = no_stop();
        let helpers = no_helpers();
        let mut queue = PendingUpserts::default();

        let now = Instant::now();
        handle_event(
            &event(EventKind::Create(CreateKind::File), &[&file]),
            &cfg,
            &metadata,
            &content_index,
            &units,
            &visuals,
            &stop,
            &helpers,
            &mut queue,
            now,
        );
        assert_eq!(queue.len(), 1);
        assert_eq!(metadata.read().len(), 0, "must not read before settle");
    }

    #[test]
    fn fresh_file_is_requeued_until_its_fingerprint_is_stable() {
        let dir = temp_dir("fresh");
        let file = dir.join("download.part");
        std::fs::write(&file, "partial").unwrap();
        // See `create_event_waits_for_settle_before_indexing`: watch the temp
        // root so Windows' under-AppData prune does not swallow every event.
        let cfg = BabbageConfig {
            watched_dirs: vec![dir.clone()],
            ..BabbageConfig::default()
        };
        let metadata = store(&dir);
        let content_index = no_content();
        let units = no_units();
        let visuals = no_visuals();
        let now = Instant::now();
        let mut queue = PendingUpserts::default();

        apply_settled(
            file.clone(),
            PendingUpsert {
                deadline: now,
                first_seen: now,
                fingerprint: None,
            },
            now,
            &cfg,
            &metadata,
            &content_index,
            &units,
            &visuals,
            &mut queue,
        );
        assert_eq!(queue.len(), 1, "fresh file must be observed again");
        assert_eq!(metadata.read().len(), 0);

        let queued = queue.due(now + FRESH_RETRY).pop().unwrap().1;
        apply_settled(
            file,
            queued,
            now + FRESH_RETRY,
            &cfg,
            &metadata,
            &content_index,
            &units,
            &visuals,
            &mut queue,
        );
        assert_eq!(queue.len(), 0, "stable file should stop retrying");
        assert_eq!(metadata.read().len(), 1);
    }

    #[test]
    fn rename_event_moves_metadata_and_delete_event_removes_it() {
        let dir = temp_dir("rename");
        let old = dir.join("old.txt");
        let new = dir.join("new.txt");
        std::fs::write(&old, "hello").unwrap();
        // See `create_event_waits_for_settle_before_indexing`.
        let cfg = BabbageConfig {
            watched_dirs: vec![dir.clone()],
            ..BabbageConfig::default()
        };
        let metadata = store(&dir);
        let content_index = no_content();
        let units = no_units();
        let visuals = no_visuals();
        let stop = no_stop();
        let helpers = no_helpers();

        handle_file_upsert(&old, &metadata, &content_index);
        assert!(metadata.read().get(&old).is_some());

        std::fs::rename(&old, &new).unwrap();
        let mut queue = PendingUpserts::default();
        handle_event(
            &event(
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                &[&old, &new],
            ),
            &cfg,
            &metadata,
            &content_index,
            &units,
            &visuals,
            &stop,
            &helpers,
            &mut queue,
            Instant::now(),
        );
        assert!(metadata.read().get(&old).is_none());
        settle_old(new.clone(), &cfg, &metadata, &content_index);
        assert!(metadata.read().get(&new).is_some());

        std::fs::remove_file(&new).unwrap();
        handle_event(
            &event(EventKind::Remove(RemoveKind::File), &[&new]),
            &cfg,
            &metadata,
            &content_index,
            &units,
            &visuals,
            &stop,
            &helpers,
            &mut queue,
            Instant::now(),
        );
        assert!(metadata.read().get(&new).is_none());
    }

    #[test]
    fn pause_still_applies_deletes_and_renames() {
        let dir = temp_dir("pause-delete");
        let file = dir.join("gone.txt");
        std::fs::write(&file, "hello").unwrap();
        let cfg = BabbageConfig {
            pause_indexing: true,
            // See `create_event_waits_for_settle_before_indexing`.
            watched_dirs: vec![dir.clone()],
            ..BabbageConfig::default()
        };
        let metadata = store(&dir);
        let content_index = no_content();
        let units = no_units();
        let visuals = no_visuals();
        let stop = no_stop();
        let helpers = no_helpers();
        handle_file_upsert(&file, &metadata, &content_index);
        std::fs::remove_file(&file).unwrap();

        let mut queue = PendingUpserts::default();
        handle_event(
            &event(EventKind::Remove(RemoveKind::File), &[&file]),
            &cfg,
            &metadata,
            &content_index,
            &units,
            &visuals,
            &stop,
            &helpers,
            &mut queue,
            Instant::now(),
        );
        assert!(metadata.read().get(&file).is_none());
    }

    #[test]
    fn writes_inside_babbages_runtime_dir_are_never_indexed() {
        // On macOS the config dir (index, SQLite WAL, thumbnails, OCR packs)
        // is not a hidden path; the watcher must ignore every event from it
        // just like the crawler does (`runtime_dir_prunes`).
        let runtime_dir = crate::indexer::walker::runtime_dir_prunes()
            .pop()
            .expect("there is always at least one prune root");
        let marker = runtime_dir.join("index-wal.txt");

        // The event target lives in the real runtime dir, but the test's
        // backing stores are scratch directories — the prune decision is made
        // purely from the path before any store is touched.
        let tmp = temp_dir("runtime-prune");
        let cfg = BabbageConfig::default();
        let metadata = store(&tmp);
        let content_index = no_content();
        let units = no_units();
        let visuals = no_visuals();
        let stop = no_stop();
        let helpers = no_helpers();
        let mut queue = PendingUpserts::default();
        let now = Instant::now();

        let changes = handle_event(
            &event(EventKind::Create(CreateKind::File), &[&marker]),
            &cfg,
            &metadata,
            &content_index,
            &units,
            &visuals,
            &stop,
            &helpers,
            &mut queue,
            now,
        );
        assert_eq!(changes, 0, "created, but inside Babbage's own storage");
        assert_eq!(queue.len(), 0, "must not be queued for settle");

        handle_event(
            &event(EventKind::Remove(RemoveKind::Any), &[&marker]),
            &cfg,
            &metadata,
            &content_index,
            &units,
            &visuals,
            &stop,
            &helpers,
            &mut queue,
            now,
        );
        assert_eq!(queue.len(), 0);
        assert_eq!(metadata.read().len(), 0);
    }

    #[test]
    fn overflow_rescan_adds_missing_and_drops_ghosts() {
        let dir = temp_dir("rescan");
        let live = dir.join("live.txt");
        let ghost = dir.join("ghost.txt");
        std::fs::write(&live, "live").unwrap();
        std::fs::write(&ghost, "ghost").unwrap();
        let cfg = BabbageConfig {
            watched_dirs: vec![dir.clone()],
            ..BabbageConfig::default()
        };
        let metadata = store(&dir);
        let content_index = no_content();
        let units = no_units();
        let visuals = no_visuals();
        let stop = no_stop();
        handle_file_upsert(&ghost, &metadata, &content_index);
        std::fs::remove_file(&ghost).unwrap();

        let changed = rescan_watched_dirs(
            std::slice::from_ref(&dir),
            &cfg,
            &metadata,
            &content_index,
            &units,
            &visuals,
            &stop,
        );
        assert!(changed >= 2);
        assert!(metadata.read().get(&live).is_some());
        assert!(
            metadata.read().get(&ghost).is_none(),
            "overflow rescan must remove ghosts"
        );
    }

    #[test]
    fn rescans_are_throttled() {
        let now = Instant::now();
        assert!(rescan_due(None, now), "the first overflow always rescans");
        assert!(rescan_due(Some(now - RESCAN_COOLDOWN), now));
        assert!(
            !rescan_due(Some(now - Duration::from_secs(1)), now),
            "a second overflow inside the cooldown must be ignored"
        );
    }

    #[test]
    fn unchanged_rescan_does_not_reindex_the_tree() {
        let root = temp_dir("rescan-unchanged");
        // Keep the SQLite database outside the watched root: writes to it
        // would otherwise change the root's own mtime and make this flaky.
        let data = temp_dir("rescan-unchanged-store");
        std::fs::write(root.join("stable.txt"), "stable").unwrap();
        let cfg = BabbageConfig {
            watched_dirs: vec![root.clone()],
            ..BabbageConfig::default()
        };
        let metadata = store(&data);
        let content_index = no_content();
        let units = no_units();
        let visuals = no_visuals();
        let stop = no_stop();

        let first = rescan_watched_dirs(
            std::slice::from_ref(&root),
            &cfg,
            &metadata,
            &content_index,
            &units,
            &visuals,
            &stop,
        );
        assert!(first > 0, "the first rescan must pick up the new tree");
        let entries = metadata.read().len();

        let second = rescan_watched_dirs(
            std::slice::from_ref(&root),
            &cfg,
            &metadata,
            &content_index,
            &units,
            &visuals,
            &stop,
        );
        assert_eq!(second, 0, "an unchanged tree must not be re-indexed");
        assert_eq!(metadata.read().len(), entries);
    }
}
