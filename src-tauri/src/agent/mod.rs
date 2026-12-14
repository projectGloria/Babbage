//! Headless access to a local Babbage index.
//!
//! This module powers the `babbage-cli` binary and the MCP server. It only
//! reads the index built by the GUI: there is no in-app AI, no LLM call and no
//! network access anywhere on this path.

pub mod connect;
pub mod http;
pub mod mcp;
pub mod symbols;

use crate::config::BabbageConfig;
use crate::embed::{ModelRegistry, UnitStore};
use crate::indexer::content::ContentIndex;
use crate::indexer::metadata::MetadataStore;
use crate::indexer::metadata_db::MetadataDb;
use crate::search::{SearchDispatcher, SearchResponse};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Error returned whenever the GUI has not built an index yet.
pub const NO_INDEX_MESSAGE: &str =
    "No Babbage index found. Launch Babbage once to build the index.";

/// A process-lifetime snapshot of the Babbage data directory.
///
/// Opening is the expensive part (SQLite load + Tantivy reader + embedding
/// table); [`Self::search`] and [`Self::state`] are cheap afterwards. Long-lived
/// transports (MCP) should open once per session.
pub struct HeadlessIndex {
    pub config: BabbageConfig,
    pub metadata: RwLock<MetadataStore>,
    pub content: RwLock<Option<ContentIndex>>,
    pub units: RwLock<UnitStore>,
    pub visual: RwLock<crate::embed::visual::VisualStore>,
    pub model: std::sync::Arc<ModelRegistry>,
    dir: PathBuf,
    last_freshness_check: Mutex<Instant>,
    last_data_version: AtomicI64,
    last_mtime: Mutex<Option<SystemTime>>,
    last_meta_mtime: Mutex<Option<SystemTime>>,
}

impl HeadlessIndex {
    /// Opens the user's real Babbage data directory.
    pub fn open() -> Result<Self, String> {
        let dir = BabbageConfig::config_dir();
        if !dir.join("config.json").exists() && !dir.join("metadata.db").exists() {
            return Err(NO_INDEX_MESSAGE.to_string());
        }
        Self::open_at(&dir)
    }

    /// Opens an explicit data directory. Used by tests and reusable by callers
    /// that keep the index somewhere other than the default config dir.
    pub fn open_at(dir: &Path) -> Result<Self, String> {
        let config_path = dir.join("config.json");
        let db_path = dir.join("metadata.db");

        if !db_path.exists() {
            return Err(NO_INDEX_MESSAGE.to_string());
        }

        let config = if config_path.exists() {
            let raw = std::fs::read_to_string(&config_path)
                .map_err(|e| format!("Could not read config {}: {}", config_path.display(), e))?;
            BabbageConfig::load_from_str(&raw)
        } else {
            BabbageConfig::default()
        };

        // The headless surface must honor the same OCR setting as the GUI.
        crate::indexer::extract::set_ocr_enabled(config.ocr_enabled);
        crate::indexer::extract::image::set_ocr_max_image_bytes(config.ocr_max_image_bytes);
        crate::indexer::extract::set_content_caps(config.content_max_file_size_mb, config.content_max_text_bytes);
        crate::embed::set_max_semantic_units(config.content_max_semantic_units);
        crate::ocr::set_engine(&config.ocr_engine);
        crate::indexer::extract::set_external_extractors(config.extractors.clone());

        // Read-write is fine: WAL lets the GUI writer and this connection
        // coexist. Nothing on the headless path writes.
        let db = MetadataDb::open_in_dir(dir)?;
        let last_data_version = db.data_version();
        let metadata = MetadataStore::with_db(db);

        let model = ModelRegistry::global();
        let mut units = UnitStore::new(model.dim);
        let mut visual = crate::embed::visual::VisualStore::default();
        if let Some(db) = metadata.db() {
            match db.load_all_units() {
                Ok(loaded) => {
                    for (unit, vector) in loaded {
                        units.add_unit(unit, &vector);
                    }
                }
                Err(e) => eprintln!("[Babbage] Failed to load semantic units: {}", e),
            }
            let _ = db.load_visual_units_into(&mut visual);
        }

        let index_dir = dir.join("index");
        let meta_json_path = index_dir.join("meta.json");
        let content = if meta_json_path.exists() {
            Some(ContentIndex::open_read_only(&index_dir)?)
        } else {
            None
        };

        let last_mtime = std::fs::metadata(&db_path).and_then(|m| m.modified()).ok();
        let last_meta_mtime = std::fs::metadata(&meta_json_path).and_then(|m| m.modified()).ok();

        Ok(Self {
            config,
            metadata: RwLock::new(metadata),
            content: RwLock::new(content),
            units: RwLock::new(units),
            visual: RwLock::new(visual),
            model,
            dir: dir.to_path_buf(),
            last_freshness_check: Mutex::new(Instant::now()),
            last_data_version: AtomicI64::new(last_data_version),
            last_mtime: Mutex::new(last_mtime),
            last_meta_mtime: Mutex::new(last_meta_mtime),
        })
    }

    /// Checks whether the index has changed on disk and reloads if so,
    /// throttled to check at most every few seconds (or ~10ms during tests).
    pub fn refresh_if_needed(&self) {
        let now = Instant::now();
        {
            let mut last = self.last_freshness_check.lock();
            let interval = if cfg!(test) {
                Duration::from_millis(10)
            } else {
                Duration::from_secs(2)
            };
            if now.duration_since(*last) < interval {
                return;
            }
            *last = now;
        }

        self.refresh();
    }

    /// Force-checks and reloads the index if SQLite or Tantivy have changed.
    pub fn refresh(&self) {
        let index_dir = self.dir.join("index");
        let meta_json_path = index_dir.join("meta.json");
        let meta_mtime = std::fs::metadata(&meta_json_path).and_then(|m| m.modified()).ok();
        let meta_mtime_changed = {
            let mut last = self.last_meta_mtime.lock();
            if *last != meta_mtime {
                *last = meta_mtime;
                true
            } else {
                false
            }
        };

        {
            let mut content_guard = self.content.write();
            if let Some(content) = content_guard.as_ref() {
                let _ = content.reload();
            } else if meta_json_path.exists()
                && let Ok(content) = ContentIndex::open_read_only(&index_dir)
            {
                *content_guard = Some(content);
            }
        }

        let db_path = self.dir.join("metadata.db");
        let current_db_mtime = std::fs::metadata(&db_path).and_then(|m| m.modified()).ok();
        let db_mtime_changed = {
            let mut last = self.last_mtime.lock();
            if *last != current_db_mtime {
                *last = current_db_mtime;
                true
            } else {
                false
            }
        };

        let current_data_version = self
            .metadata
            .read()
            .db()
            .map(|db| db.data_version())
            .unwrap_or(0);
        let prev_data_version = self.last_data_version.swap(current_data_version, Ordering::SeqCst);
        let data_version_changed = current_data_version != prev_data_version;

        if data_version_changed || db_mtime_changed || meta_mtime_changed {
            let mut meta = self.metadata.write();
            meta.load_from_db();

            if let Some(db) = meta.db() {
                let model = ModelRegistry::global();
                let mut new_units = UnitStore::new(model.dim);
                let mut new_visual = crate::embed::visual::VisualStore::default();
                if let Ok(loaded) = db.load_all_units() {
                    for (unit, vector) in loaded {
                        new_units.add_unit(unit, &vector);
                    }
                }
                let _ = db.load_visual_units_into(&mut new_visual);
                *self.units.write() = new_units;
                *self.visual.write() = new_visual;
            }
        }
    }

    /// Runs a query against the loaded index.
    pub fn search(&self, query: &str, limit: usize) -> Result<SearchResponse, String> {
        self.search_page(query, limit, 0)
    }

    /// Runs a query with a stable result offset (MCP pagination).
    pub fn search_page(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> Result<SearchResponse, String> {
        if let Ok(value) = crate::daemon::request(
            "search",
            serde_json::json!({
                "query": query,
                "limit": limit,
                "offset": offset,
                "snippets": true
            }),
        ) && let Ok(response) = serde_json::from_value::<SearchResponse>(value)
        {
            return Ok(response);
        }
        self.search_local_page_with_snippets(query, limit, offset, true)
    }

    pub fn search_local(&self, query: &str, limit: usize) -> Result<SearchResponse, String> {
        self.search_local_page_with_snippets(query, limit, 0, true)
    }

    /// No-snippet local path used by MCP, which batches its own extraction.
    pub fn search_local_page(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> Result<SearchResponse, String> {
        self.search_local_page_with_snippets(query, limit, offset, false)
    }

    pub fn search_local_page_with_snippets(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
        with_snippets: bool,
    ) -> Result<SearchResponse, String> {
        self.refresh_if_needed();
        let aliases = self.config.alias_pairs();
        let metadata = self.metadata.read();
        let content = self.content.read();
        let units = self.units.read();
        Ok(SearchDispatcher::search_response_fast_sorted_with_snippets(
            query,
            &metadata,
            &content,
            Some(&units),
            self.config.semantic_enabled,
            limit,
            0,
            crate::search::SortOrder::Best,
            &aliases,
            offset,
            with_snippets,
        ))
    }

    /// Computes snippets for `paths` in parallel on the extraction-free fast
    /// path (plain text is read directly, documents only hit the extraction
    /// cache). The result is aligned with `paths`.
    pub fn snippets(&self, paths: &[String], query: &str) -> Vec<Option<String>> {
        snippets_for_paths(paths, query)
    }

    /// Looks up visually similar images in the local visual store.
    pub fn find_similar_images_local(
        &self,
        path: &str,
        limit: usize,
    ) -> Result<Vec<crate::embed::visual::SimilarImageResult>, String> {
        self.refresh_if_needed();
        let p = Path::new(path);
        let metadata = self.metadata.read();
        let visual = self.visual.read();
        let (source_node_id, query_vec) = if let Some(entry) = metadata.get(p) {
            let vec_opt = visual.get_vector(entry.id).map(|v| v.to_vec());
            (Some(entry.id), vec_opt)
        } else {
            (None, None)
        };

        let query_vec = match query_vec {
            Some(v) => v,
            None => {
                let thumbs_dir = self.dir.join("thumbs");
                let thumb = crate::indexer::extract::image::thumbnail_path(p, &thumbs_dir);
                let encoder = crate::embed::visual::MockVisualEncoder;
                use crate::embed::visual::VisualEncoder;
                if thumb.is_file()
                    && let Some(v) = encoder.embed_image_from_thumbnail(&thumb)
                {
                    v
                } else if p.is_file() {
                    let img = image::open(p)
                        .map_err(|e| format!("Failed to open image {}: {}", p.display(), e))?;
                    encoder.embed_image(&img)
                } else {
                    return Err(format!("Image not found or not readable: {}", p.display()));
                }
            }
        };

        let floor = 0.30f32;
        let hits = visual
            .find_similar(&query_vec, source_node_id, floor, limit);

        let mut results = Vec::new();
        for (node_id, similarity) in hits {
            if let Some(entry) = metadata.get_by_node_id(node_id) {
                let is_image = entry
                    .path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(crate::indexer::extract::image::is_supported_image_extension);
                if is_image {
                    results.push(crate::embed::visual::SimilarImageResult {
                        path: entry.path.to_string_lossy().to_string(),
                        filename: entry.name,
                        similarity,
                        file_size: entry.size,
                        modified: entry.modified,
                    });
                }
            }
        }

        Ok(results)
    }

    /// Health snapshot without a daemon: the local stores were opened at
    /// startup, so this is cheap.
    pub fn health_local(&self) -> Value {
        let state = match self.state_local() {
            Ok(state) => state,
            Err(error) => {
                return json!({
                    "ok": false,
                    "daemon": false,
                    "db": false,
                    "index": false,
                    "model": false,
                    "error": error,
                });
            }
        };
        json!({
            "ok": true,
            "daemon": false,
            "protocol_version": null,
            "watcher_ok": false,
            "db": self.dir.join("metadata.db").exists(),
            "index": self.content.read().is_some(),
            "model": state["active_model_id"].as_u64().is_some(),
            "state": state,
        })
    }

    /// Compact index status shared by `babbage-cli state` and the MCP
    /// `index_state` tool.
    pub fn state(&self) -> Result<Value, String> {
        if let Ok(value) = crate::daemon::request("index_state", json!({})) {
            return Ok(value);
        }
        self.state_local()
    }

    pub fn state_local(&self) -> Result<Value, String> {
        self.refresh_if_needed();
        let metadata = self.metadata.read();
        let content = self.content.read();
        let units = self.units.read();
        let mut files = 0u64;
        let mut dirs = 0u64;
        for i in 0..metadata.len() {
            if metadata.node(i as u32).is_dir() {
                dirs += 1;
            } else {
                files += 1;
            }
        }

        let content_docs = content.as_ref().map(|c| c.num_docs()).unwrap_or(0);
        let index_bytes = dir_size_bytes(&self.dir.join("index"))
            .saturating_add(prefixed_file_bytes(&self.dir, "metadata.db"));
        let last_reconcile = last_modified_secs(&[
            self.dir.join("metadata.db"),
            self.dir.join("index").join("meta.json"),
        ]);
        let roots: Vec<String> = self
            .config
            .watched_dirs
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();

        // The units' model id is what the stored vectors were encoded with;
        // the active id is what a new query is embedded with. They can differ
        // until the GUI re-embeds after a model change.
        let units_model_id = match metadata.db() {
            Some(db) => db.units_model_id()?,
            None => None,
        };

        let model_dir = self.dir.join("models");
        let model_real = model_dir.join("model.safetensors").is_file()
            && model_dir.join("tokenizer.json").is_file();

        Ok(json!({
            "files": files,
            "dirs": dirs,
            "content_docs": content_docs,
            "semantic_units": units.len() as u64,
            "index_bytes": index_bytes,
            "model_id": units_model_id,
            "active_model_id": self.model.model_id,
            "model_name": self.model.name,
            "model_real": model_real,
            "roots": roots,
            "last_reconcile": last_reconcile,
        }))
    }
}

/// Computes extraction-free snippets for a page of results.
pub fn snippets_for_paths(paths: &[String], query: &str) -> Vec<Option<String>> {
    use rayon::prelude::*;
    paths
        .par_iter()
        .map(|path| crate::indexer::content::snippet_for_path(Path::new(path), query))
        .collect()
}

/// Backend selected for one MCP session.
///
/// `Daemon` never opens SQLite, Tantivy or the embedding table in this
/// process; tool calls are forwarded to the single writer. `Local` is the
/// read-only fallback used when no daemon is running. `None` still answers
/// `initialize` and returns actionable errors from tools.
pub enum AgentSession<'a> {
    Daemon,
    Local(&'a HeadlessIndex),
    None,
}

impl AgentSession<'_> {
    pub fn is_daemon(&self) -> bool {
        matches!(self, Self::Daemon)
    }

    /// Configured agent-scope roots, fetched once per call. Empty means the
    /// whole index is visible to agents. Fails closed if the daemon cannot
    /// provide its config so a transient IPC error never drops scope checks.
    pub fn scoped_roots(&self) -> Result<Vec<String>, String> {
        match self {
            Self::Daemon => {
                let value = crate::daemon::request("get_config", json!({}))?;
                let config: BabbageConfig = serde_json::from_value(value)
                    .map_err(|e| format!("invalid daemon config: {}", e))?;
                Ok(config.agent_scoped_roots)
            }
            Self::Local(index) => Ok(index.config.agent_scoped_roots.clone()),
            Self::None => Ok(Vec::new()),
        }
    }

    /// Extensions the index refuses to read content from. Fails closed on
    /// daemon IPC errors so credential/excluded-extension checks cannot be
    /// bypassed during transient failures.
    pub fn excluded_extensions(&self) -> Result<Vec<String>, String> {
        match self {
            Self::Daemon => {
                let value = crate::daemon::request("get_config", json!({}))?;
                let config: BabbageConfig = serde_json::from_value(value)
                    .map_err(|e| format!("invalid daemon config: {}", e))?;
                Ok(config.excluded_extensions)
            }
            Self::Local(index) => Ok(index.config.excluded_extensions.clone()),
            Self::None => Ok(Vec::new()),
        }
    }

    pub fn search_page(
        &self,
        query: &str,
        limit: usize,
        offset: usize,
    ) -> Result<SearchResponse, String> {
        match self {
            Self::Daemon => {
                let value = crate::daemon::request(
                    "search",
                    json!({
                        "query": query,
                        "limit": limit,
                        "offset": offset,
                        "snippets": false
                    }),
                )?;
                serde_json::from_value(value).map_err(|e| e.to_string())
            }
            Self::Local(index) => index.search_local_page(query, limit, offset),
            Self::None => Err(NO_INDEX_MESSAGE.to_string()),
        }
    }

    /// Keyset-paginated exhaustive search: matches strictly after
    /// `start_after` (a path), for pagination past the 10k exhaustive cap.
    pub fn search_page_after(
        &self,
        query: &str,
        limit: usize,
        start_after: &str,
    ) -> Result<SearchResponse, String> {
        match self {
            Self::Daemon => {
                let value = crate::daemon::request(
                    "search",
                    json!({
                        "query": query,
                        "limit": limit,
                        "offset": 0,
                        "snippets": false,
                        "start_after": start_after,
                        "mode": "exhaustive",
                    }),
                )?;
                serde_json::from_value(value).map_err(|e| e.to_string())
            }
            Self::Local(index) => {
                index.refresh_if_needed();
                let metadata = index.metadata.read();
                let content = index.content.read();
                let units = index.units.read();
                // Callers pass a composed query that already carries
                // `mode:exhaustive`; the keyset filter does the rest.
                Ok(SearchDispatcher::search_response_exhaustive_after(
                    query.trim(),
                    &metadata,
                    &content,
                    Some(&units),
                    index.config.semantic_enabled,
                    limit,
                    0,
                    &index.config.alias_pairs(),
                    start_after,
                    false,
                ))
            }
            Self::None => Err(NO_INDEX_MESSAGE.to_string()),
        }
    }

    pub fn state(&self) -> Result<Value, String> {
        match self {
            Self::Daemon => crate::daemon::request("index_state", json!({})),
            Self::Local(index) => index.state_local(),
            Self::None => Err(NO_INDEX_MESSAGE.to_string()),
        }
    }

    pub fn health(&self) -> Value {
        match self {
            Self::Daemon => crate::daemon::request("health", json!({})).unwrap_or_else(|error| {
                json!({
                    "ok": false,
                    "daemon": true,
                    "db": false,
                    "index": false,
                    "model": false,
                    "error": error,
                })
            }),
            Self::Local(index) => index.health_local(),
            Self::None => json!({
                "ok": false,
                "daemon": false,
                "db": false,
                "index": false,
                "model": false,
                "error": NO_INDEX_MESSAGE,
            }),
        }
    }

    pub fn snippets(&self, paths: &[String], query: &str) -> Vec<Option<String>> {
        snippets_for_paths(paths, query)
    }

    /// Looks up visually similar images.
    pub fn find_similar_images(
        &self,
        path: &str,
        limit: usize,
    ) -> Result<Vec<crate::embed::visual::SimilarImageResult>, String> {
        match self {
            Self::Daemon => {
                let value = crate::daemon::request(
                    "find_similar_images",
                    json!({
                        "path": path,
                        "limit": limit,
                    }),
                )?;
                serde_json::from_value(value).map_err(|e| e.to_string())
            }
            Self::Local(index) => index.find_similar_images_local(path, limit),
            Self::None => Err(NO_INDEX_MESSAGE.to_string()),
        }
    }

    /// `reindex` is the only write tool. It requires both the config opt-in
    /// and a running daemon, so read-only fallback can never write.
    pub fn reindex(&self) -> Result<Value, String> {
        match self {
            Self::Daemon => crate::daemon::request("reindex", json!({})),
            Self::Local(_) => Err(
                "reindex requires the Babbage daemon; start it before enabling this tool"
                    .to_string(),
            ),
            Self::None => Err(NO_INDEX_MESSAGE.to_string()),
        }
    }
}

/// Applies the configured agent-scope roots to an optional requested path.
///
/// - No roots configured: pass the request through unchanged.
/// - Roots configured: a requested path must live under one of them (else
///   the request is rejected); an absent path defaults to the union of the
///   roots.
///
/// Containment is decided on resolved paths: existing paths are canonicalized
/// (which resolves `..`, `.` and symlinks) and non-existent paths fall back to
/// a lexical normalization, so a request cannot escape a root with `..`.
///
/// Returns the scope paths to append as `in:"..."` tokens, or an error for
/// out-of-scope requests.
pub fn agent_scope_paths(roots: &[String], requested: Option<&str>) -> Result<Vec<String>, String> {
    if roots.is_empty() {
        return Ok(requested
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .map(|path| vec![normalize_scope_path(path)])
            .unwrap_or_default());
    }

    let requested = requested.map(str::trim).filter(|path| !path.is_empty());
    if let Some(path) = requested {
        if roots.iter().any(|root| scope_contains(root, path)) {
            // Keep the caller's spelling for query matching; containment was
            // already decided on the resolved path.
            return Ok(vec![normalize_scope_path(path)]);
        }
        return Err(format!(
            "path is outside the configured agent scope: {}",
            path
        ));
    }
    Ok(roots
        .iter()
        .map(|root| normalize_scope_path(root))
        .collect())
}

/// Expands a leading `~` and lexically normalizes `.`/`..` components.
///
/// This is for display/composition only; use [`scope_contains`] for
/// containment checks so symlinks are resolved where possible.
fn normalize_scope_path(path: &str) -> String {
    lexical_scope_path(&expand_tilde(path))
        .to_string_lossy()
        .into_owned()
}

fn expand_tilde(path: &str) -> String {
    let path = path.trim();
    let Some(rest) = path.strip_prefix('~') else {
        return path.to_string();
    };
    if !rest.is_empty() && !rest.starts_with('/') && !rest.starts_with('\\') {
        // `~user` is not supported; leave it untouched rather than
        // concatenating it onto the current home directory.
        return path.to_string();
    }
    let Some(home) =
        std::env::var_os("HOME").or_else(|| dirs::home_dir().map(|p| p.into_os_string()))
    else {
        return path.to_string();
    };
    let mut expanded = home.to_string_lossy().into_owned();
    if !rest.is_empty() {
        expanded.push_str(rest);
    }
    expanded
}

fn lexical_scope_path(path: &str) -> PathBuf {
    use std::path::Component;

    let mut out = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                out.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() && !out.has_root() {
                    out.push("..");
                }
            }
        }
    }
    out
}

/// Resolves a path for scope comparison. Existing paths are canonicalized so
/// symlinks and `..` resolve exactly as the OS would; non-existent paths use a
/// lexical normalization (enough to stop `..` escapes).
fn resolved_scope_path(path: &str) -> PathBuf {
    let lexical = lexical_scope_path(&expand_tilde(path));
    // Canonicalize the deepest ancestor that exists and re-append the rest,
    // so a not-yet-existing subpath resolves the same way as its existing
    // root (mixing canonical and lexical forms made containment fail).
    let mut existing = lexical.as_path();
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        if let Ok(canonical) = std::fs::canonicalize(existing) {
            let mut out = strip_verbatim(canonical);
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name);
                existing = parent;
            }
            _ => return lexical,
        }
    }
}

/// Windows `canonicalize` returns verbatim (`\\?\C:\...`) paths; drop the
/// prefix so they compare against ordinary spellings. No-op elsewhere.
fn strip_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

fn scope_contains(root: &str, path: &str) -> bool {
    let root = resolved_scope_path(root);
    let path = resolved_scope_path(path);
    // NTFS paths are case-insensitive; compare that way on Windows.
    #[cfg(windows)]
    let (root, path) = (
        PathBuf::from(root.to_string_lossy().to_lowercase()),
        PathBuf::from(path.to_string_lossy().to_lowercase()),
    );
    path == root || path.starts_with(&root)
}

/// True when `path` is within the configured agent-scope roots (or no roots
/// are configured). Used to gate `read_snippet`-style single-path reads.
pub fn agent_path_allowed(roots: &[String], path: &str) -> bool {
    if roots.is_empty() {
        return true;
    }
    roots.iter().any(|root| scope_contains(root, path))
}

/// Extensions a direct agent read must never return, whatever the scope says.
///
/// Indexing already excludes these by default (private keys, certificates,
/// password databases); a single-path read must not be a way around that.
const ALWAYS_DENIED_EXTENSIONS: &[&str] = &[
    "pem", "key", "pfx", "p12", "crt", "cer", "kdbx", "gpg", "asc", "jks", "keystore",
];

/// Filenames that carry credentials regardless of extension.
const ALWAYS_DENIED_NAMES: &[&str] = &[
    ".env",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".pgpass",
    "credentials",
    "credentials.json",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "known_hosts",
    "secring.gpg",
];

fn path_is_denied(path_str: &str, excluded_extensions: &[String]) -> bool {
    let p = Path::new(path_str);
    if p.components().any(|c| {
        c.as_os_str().to_str().is_some_and(|name| {
            crate::indexer::walker::SENSITIVE_NAMES
                .iter()
                .any(|s| name.eq_ignore_ascii_case(s))
        })
    }) {
        return true;
    }

    let file_name = path_str.rsplit(['/', '\\']).next().unwrap_or(path_str);
    let lower_name = file_name.to_ascii_lowercase();
    if ALWAYS_DENIED_NAMES.contains(&lower_name.as_str()) {
        return true;
    }
    if lower_name.starts_with(".env.")
        && !matches!(
            lower_name.as_str(),
            ".env.example" | ".env.sample" | ".env.template"
        )
    {
        return true;
    }
    if lower_name.starts_with("id_rsa")
        || lower_name.starts_with("id_ed25519")
        || lower_name.starts_with("id_ecdsa")
        || lower_name.starts_with("id_dsa")
    {
        return true;
    }

    let extension = lower_name
        .rsplit_once('.')
        .map(|(_, ext)| ext)
        .unwrap_or_default();
    !extension.is_empty()
        && (ALWAYS_DENIED_EXTENSIONS.contains(&extension)
            || excluded_extensions
                .iter()
                .any(|excluded| excluded.trim_start_matches('.').eq_ignore_ascii_case(extension)))
}

/// Whether the agent surface may read `path` directly.
///
/// Scope answers "where"; this answers "what". An empty scope means the whole
/// index is searchable, which is the documented default, but it must not also
/// mean "and any file on disk": without this check `read_snippet` on an
/// absolute path returned the contents of `~/.ssh/id_ed25519` to any connected
/// MCP client, because a direct read never consults the indexing denylist.
pub fn agent_read_allowed(roots: &[String], excluded_extensions: &[String], path: &str) -> bool {
    if !agent_path_allowed(roots, path) {
        return false;
    }
    if path_is_denied(path, excluded_extensions) {
        return false;
    }
    // Always resolve symlinks when the path exists on disk so a symlink inside
    // an allowed directory cannot point to `~/.ssh/id_ed25519` or `.env`.
    if let Ok(canonical) = std::fs::canonicalize(expand_tilde(path)) {
        let canonical = strip_verbatim(canonical);
        let canonical_str = canonical.to_string_lossy();
        if path_is_denied(&canonical_str, excluded_extensions) {
            return false;
        }
    }

    true
}

/// Strips positive `in:` tokens and leading directory-like tokens from `base`
/// when `scope_paths` is non-empty, preventing query injection from widening
/// an agent-scoped search (multiple include scopes are OR'd by the search
/// dispatcher).
fn sanitize_query_for_scope(base: &str, scope_paths: &[String]) -> String {
    if scope_paths.is_empty() {
        return base.to_string();
    }
    use crate::query::lexer::{Token, tokenize};
    let mut parts = Vec::new();
    for (idx, token) in tokenize(base).into_iter().enumerate() {
        match token {
            Token::Word(w) => {
                let is_dir_like = w.ends_with('/')
                    || w.ends_with('\\')
                    || w.starts_with("~/")
                    || w.starts_with("./");
                if idx == 0 && is_dir_like {
                    continue;
                }
                parts.push(w);
            }
            Token::Quoted(s) => {
                parts.push(format!("\"{}\"", escape_query_value(&s)));
            }
            Token::NegatedWord(w) => {
                parts.push(format!("-{}", w));
            }
            Token::NegatedQuoted(s) => {
                parts.push(format!("-\"{}\"", escape_query_value(&s)));
            }
            Token::Regex(p) => {
                parts.push(format!("re:\"{}\"", escape_query_value(&p)));
            }
            Token::KeyValue {
                negated,
                key,
                value,
                quoted_value,
            } => {
                if !negated && key.eq_ignore_ascii_case("in") {
                    continue;
                }
                let prefix = if negated { "-" } else { "" };
                if quoted_value || value.chars().any(char::is_whitespace) {
                    parts.push(format!(
                        "{}{}:\"{}\"",
                        prefix,
                        key,
                        escape_query_value(&value)
                    ));
                } else {
                    parts.push(format!("{}{}:{}", prefix, key, value));
                }
            }
        }
    }
    parts.join(" ")
}

/// Composes a Babbage query from a base query plus one or more scope paths.
///
/// Like [`compose_query`], but every scope path becomes an `in:"..."` token
/// (multiple include scopes are OR'd by the parser — the agent-scope union).
pub fn compose_query_scoped(
    base: &str,
    scope_paths: &[String],
    ext: Option<&str>,
    modified_after: Option<&str>,
    exhaustive: bool,
) -> String {
    let sanitized_base = sanitize_query_for_scope(base, scope_paths);
    let (first, rest) = match scope_paths.split_first() {
        Some((first, rest)) => (Some(first.as_str()), rest),
        None => (None, &[][..]),
    };
    let mut composed = compose_query(&sanitized_base, first, ext, modified_after, exhaustive);
    for path in rest {
        if !composed.is_empty() {
            composed.push(' ');
        }
        composed.push_str(&format!("in:\"{}\"", escape_query_value(path)));
    }
    composed
}

/// Composes a Babbage query from a base query plus optional agent filters.
///
/// Paths are quoted so a path containing spaces (or a `:` / `"`) survives the
/// query lexer; embedded quotes and backslashes are escaped.
pub fn compose_query(
    base: &str,
    path: Option<&str>,
    ext: Option<&str>,
    modified_after: Option<&str>,
    exhaustive: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let base = base.trim();
    if !base.is_empty() {
        parts.push(base.to_string());
    }

    if let Some(path) = path.map(str::trim).filter(|p| !p.is_empty()) {
        parts.push(format!("in:\"{}\"", escape_query_value(path)));
    }

    if let Some(ext) = ext.map(str::trim).filter(|e| !e.is_empty()) {
        let ext = ext.trim_start_matches('.');
        if !ext.is_empty() {
            parts.push(format!("ext:{}", ext));
        }
    }

    if let Some(modified) = modified_after.map(str::trim).filter(|m| !m.is_empty()) {
        parts.push(format!("modified:{}", modified));
    }

    if exhaustive {
        parts.push("mode:exhaustive".to_string());
    }

    parts.join(" ")
}

fn escape_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Truncates `text` to at most `max_chars` characters without splitting a
/// UTF-8 code point.
pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

/// High-entropy bearer token for a loopback-only local socket or HTTP endpoint.
///
/// Derives 256 bits from the OS CSPRNG (via 4 `RandomState` instances) mixed
/// with PID and timestamp through SHA-256, hex encoded (64 chars).
pub fn new_connection_token() -> String {
    use sha2::{Digest, Sha256};
    use std::collections::hash_map::RandomState;
    use std::fmt::Write;
    use std::hash::{BuildHasher, Hasher};

    let mut hasher = Sha256::new();
    for i in 0u64..4 {
        let state = RandomState::new();
        let mut h = state.build_hasher();
        h.write_u64(i);
        hasher.update(h.finish().to_le_bytes());
    }
    hasher.update(std::process::id().to_le_bytes());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(nanos.to_le_bytes());

    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut out, "{:02x}", byte);
    }
    out
}

/// Unix timestamp (seconds) used for `as_of` / freshness fields.
pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

use crate::util::dir_size_bytes;

/// Sums files in `dir` whose name starts with `prefix` (e.g. `metadata.db`,
/// `metadata.db-wal`, `metadata.db-shm`).
fn prefixed_file_bytes(dir: &Path, prefix: &str) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(prefix) {
            continue;
        }
        if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            total = total.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
        }
    }
    total
}

fn last_modified_secs(paths: &[PathBuf]) -> Option<u64> {
    paths
        .iter()
        .filter_map(|path| {
            std::fs::metadata(path)
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
        })
        .max()
}

#[cfg(test)]
mod scope_tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "babbage-scope-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("inside.txt"), "x").unwrap();
        std::fs::write(dir.join("sub/inside.txt"), "x").unwrap();
        std::fs::write(dir.with_extension("sibling"), "x").unwrap();
        dir
    }

    #[test]
    fn direct_reads_refuse_credential_files() {
        // No scope configured is the documented default, and it means the
        // whole index is searchable. It must not also mean every file on disk
        // is readable: this is how #95-class "agent read anything" bugs get in.
        let roots: Vec<String> = Vec::new();
        let excluded: Vec<String> = vec!["db".to_string(), "sqlite".to_string()];

        assert!(agent_read_allowed(&roots, &excluded, "/home/u/notes.txt"));
        assert!(agent_read_allowed(&roots, &excluded, "/home/u/project/README.md"));

        // Known credential filenames.
        assert!(!agent_read_allowed(&roots, &excluded, "/home/u/.ssh/id_ed25519"));
        assert!(!agent_read_allowed(&roots, &excluded, "/home/u/id_rsa"));
        assert!(!agent_read_allowed(&roots, &excluded, "/srv/app/.env"));

        // Credential extensions, whatever the configured index excludes say.
        assert!(!agent_read_allowed(&roots, &[], "/home/u/certs/server.pem"));
        assert!(!agent_read_allowed(&roots, &[], "/home/u/private.KEY"));
        assert!(!agent_read_allowed(&roots, &[], "/home/u/client.pfx"));

        // Extensions the user excluded from the index are not readable either.
        assert!(!agent_read_allowed(&roots, &excluded, "/home/u/app.sqlite"));
        assert!(!agent_read_allowed(&roots, &excluded, "/home/u/state.db"));

        // Scope still wins when it is configured.
        let scoped = vec!["/home/u/project".to_string()];
        assert!(!agent_read_allowed(
            &scoped,
            &excluded,
            "/home/u/elsewhere/notes.txt"
        ));
    }

    #[test]
    fn accepts_paths_inside_a_root() {
        let root = temp_root("inside");
        let roots = vec![root.to_string_lossy().into_owned()];
        assert!(agent_path_allowed(
            &roots,
            &root.join("inside.txt").to_string_lossy()
        ));
        assert!(agent_path_allowed(
            &roots,
            &root.join("sub/inside.txt").to_string_lossy()
        ));
        assert_eq!(
            agent_scope_paths(&roots, Some(&root.join("sub").to_string_lossy())).unwrap(),
            vec![root.join("sub").to_string_lossy().into_owned()]
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_scope_ignores_case_and_missing_subpaths() {
        let root = temp_root("wincase");
        let roots = vec![root.to_string_lossy().into_owned()];
        let upper = root.join("Not Yet").join("x.txt").to_string_lossy().to_uppercase();
        assert!(agent_path_allowed(&roots, &upper));
    }

    #[test]
    fn rejects_parent_dir_escape() {
        let root = temp_root("dotdot");
        let roots = vec![root.to_string_lossy().into_owned()];
        let escape = root.join("sub/../../outside.txt");
        let escape = escape.to_string_lossy().into_owned();
        assert!(!agent_path_allowed(&roots, &escape));
        assert!(agent_scope_paths(&roots, Some(&escape)).is_err());
    }

    #[test]
    fn rejects_sibling_prefix() {
        let root = temp_root("sibling");
        let roots = vec![root.to_string_lossy().into_owned()];
        let sibling = root.with_extension("sibling");
        assert!(!agent_path_allowed(&roots, &sibling.to_string_lossy()));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape() {
        let root = temp_root("symlink");
        let outside = temp_root("symlink-outside");
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        let roots = vec![root.to_string_lossy().into_owned()];
        let escaped = root.join("escape/inside.txt");
        assert!(!agent_path_allowed(&roots, &escaped.to_string_lossy()));
        assert!(agent_scope_paths(&roots, Some(&escaped.to_string_lossy())).is_err());
    }

    #[test]
    fn empty_roots_allow_anything() {
        assert!(agent_path_allowed(&[], "/etc/passwd"));
        // The normalization preserves POSIX roots, so with no configured
        // roots the request passes through lexically unchanged. Windows
        // renders the POSIX root with the native separator.
        let expected = if cfg!(windows) { r"\tmp\demo" } else { "/tmp/demo" };
        assert_eq!(
            agent_scope_paths(&[], Some("/tmp/demo")).unwrap(),
            vec![expected.to_string()]
        );
    }

    #[test]
    fn lexical_normalization_stays_above_root() {
        // Traversing above the root collides with the root in both cases,
        // but the fallback `..` for relative escapes is rendered with the
        // native separator on Windows.
        let (above_root, relative_escape) = if cfg!(windows) {
            (r"\", r"..\a")
        } else {
            ("/", "../a")
        };
        assert_eq!(lexical_scope_path("/a/../..").to_string_lossy(), above_root);
        assert_eq!(lexical_scope_path("../a").to_string_lossy(), relative_escape);
    }

    #[test]
    fn compose_query_scoped_strips_injected_in_and_leading_dir() {
        let roots = vec!["/allowed".to_string()];
        let q = compose_query_scoped("foo in:/outside -in:tmp", &roots, None, None, false);
        assert!(!q.contains("/outside"), "got: {q}");
        assert!(q.contains("in:\"/allowed\""), "got: {q}");
        assert!(q.contains("-in:tmp"), "got: {q}");

        let q2 = compose_query_scoped("/outside/ foo", &roots, None, None, false);
        assert!(!q2.contains("/outside"), "got: {q2}");
        assert!(q2.contains("foo"), "got: {q2}");
    }

    #[test]
    fn new_connection_token_is_64_hex_chars_and_unique() {
        let a = new_connection_token();
        let b = new_connection_token();
        assert_eq!(a.len(), 64);
        assert_eq!(b.len(), 64);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
