use interprocess::local_socket::prelude::*;
use babbage_lib::config::BabbageConfig;
use babbage_lib::indexer::IndexerManager;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

const MAX_CONCURRENT_CLIENTS: usize = 32;
const MAX_REQUEST_LINE_BYTES: u64 = 1024 * 1024;
const CLIENT_IO_TIMEOUT: Duration = Duration::from_secs(30);

static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static ACTIVE_CLIENTS: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
fn socket_path(config_dir: &Path) -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        Path::new(&runtime).join("babbage.sock")
    } else {
        config_dir.join("babbage.sock")
    }
}

#[cfg(unix)]
fn socket_name(config_dir: &Path) -> std::io::Result<interprocess::local_socket::Name<'static>> {
    use interprocess::local_socket::{GenericFilePath, ToFsName};
    socket_path(config_dir).to_fs_name::<GenericFilePath>()
}

#[cfg(windows)]
fn socket_name(_config_dir: &Path) -> std::io::Result<interprocess::local_socket::Name<'static>> {
    use interprocess::local_socket::{GenericNamespaced, ToNsName};
    babbage_lib::daemon::windows_pipe_name().to_ns_name::<GenericNamespaced>()
}

fn token_path(config_dir: &Path) -> PathBuf {
    config_dir.join("daemon.token")
}

fn ensure_token(config_dir: &Path) -> std::io::Result<String> {
    let path = token_path(config_dir);
    if let Ok(existing) = fs::read_to_string(&path) {
        let t = existing.trim().to_string();
        if !t.is_empty() {
            return Ok(t);
        }
    }
    let token = babbage_lib::agent::new_connection_token();
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    file.write_all(token.as_bytes())?;
    Ok(token)
}

#[cfg(unix)]
mod unix_cleanup {
    use std::ffi::CString;
    use std::sync::OnceLock;

    static SOCKET_C: OnceLock<CString> = OnceLock::new();
    static PID_C: OnceLock<CString> = OnceLock::new();

    pub fn remember(socket: &std::path::Path, pid: &std::path::Path) {
        if let Ok(c) = CString::new(socket.to_string_lossy().as_bytes()) {
            let _ = SOCKET_C.set(c);
        }
        if let Ok(c) = CString::new(pid.to_string_lossy().as_bytes()) {
            let _ = PID_C.set(c);
        }
    }

    pub fn cleanup_paths() {
        if let Some(path) = SOCKET_C.get() {
            unsafe { libc::unlink(path.as_ptr()) };
        }
        if let Some(path) = PID_C.get() {
            unsafe { libc::unlink(path.as_ptr()) };
        }
    }

    extern "C" fn handle_term(_sig: libc::c_int) {
        // Storing an atomic boolean is async-signal-safe; the accept loop
        // notices the flag, exits cleanly, and unlinks the socket/pid files.
        super::SHUTDOWN_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn install_signal_handlers() {
        unsafe {
            libc::signal(
                libc::SIGTERM,
                handle_term as *const () as libc::sighandler_t,
            );
            libc::signal(libc::SIGINT, handle_term as *const () as libc::sighandler_t);
        }
    }
}

#[cfg(unix)]
fn cleanup_paths() {
    unix_cleanup::cleanup_paths();
}

#[cfg(not(unix))]
fn cleanup_paths() {}

#[cfg(unix)]
fn install_signal_handlers() {
    unix_cleanup::install_signal_handlers();
}

#[cfg(not(unix))]
fn install_signal_handlers() {}

fn main() {
    install_signal_handlers();
    let config_dir = BabbageConfig::config_dir();
    let _ = fs::create_dir_all(&config_dir);
    #[cfg(unix)]
    let _ = fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700));
    let token = match ensure_token(&config_dir) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("babbage-daemon: token: {}", e);
            std::process::exit(1);
        }
    };

    // Single instance lock
    let lock_path = config_dir.join("babbage.lock");
    let lock_file = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("babbage-daemon: lock: {}", e);
            std::process::exit(1);
        }
    };
    match lock_file.try_lock() {
        Ok(()) => {}
        Err(_) => {
            eprintln!("babbage-daemon: another daemon is running; exiting");
            std::process::exit(0);
        }
    }

    #[cfg(unix)]
    let sock = socket_path(&config_dir);
    #[cfg(unix)]
    let _ = fs::remove_file(&sock);
    let name = match socket_name(&config_dir) {
        Ok(name) => name,
        Err(e) => {
            eprintln!("babbage-daemon: socket name: {}", e);
            std::process::exit(1);
        }
    };
    let listener = match interprocess::local_socket::ListenerOptions::new()
        .name(name)
        .create_sync()
    {
        Ok(l) => l,
        Err(e) => {
            eprintln!("babbage-daemon: bind: {}", e);
            std::process::exit(1);
        }
    };
    #[cfg(unix)]
    let _ = fs::set_permissions(&sock, fs::Permissions::from_mode(0o600));

    let pid_path = config_dir.join("daemon.pid");
    let _ = fs::write(&pid_path, std::process::id().to_string());
    #[cfg(unix)]
    unix_cleanup::remember(&sock, &pid_path);

    // Start indexer only after first-run setup is complete, matching `lib.rs`
    // so fresh Unix installs never crawl the entire home directory before the
    // user picks folders in the setup wizard.
    let cfg = BabbageConfig::load();
    let is_setup = cfg.is_setup_complete;
    let manager = Arc::new(IndexerManager::new(cfg));
    {
        // OCR the already-indexed images once the PP-OCR pack lands.
        let manager = Arc::clone(&manager);
        babbage_lib::models::on_ocr_pack_ready(move || manager.start_indexing_when_idle());
    }
    if is_setup {
        manager.start_indexing();
    }

    let _ = listener.set_nonblocking(interprocess::local_socket::ListenerNonblockingMode::Accept);

    while !SHUTDOWN_REQUESTED.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok(stream) => {
                let prev = ACTIVE_CLIENTS.fetch_add(1, Ordering::AcqRel);
                if prev >= MAX_CONCURRENT_CLIENTS {
                    ACTIVE_CLIENTS.fetch_sub(1, Ordering::AcqRel);
                    drop(stream);
                    continue;
                }
                let token = token.clone();
                let manager = Arc::clone(&manager);
                if std::thread::Builder::new()
                    .name("babbage-client".into())
                    .spawn(move || {
                        struct ClientGuard;
                        impl Drop for ClientGuard {
                            fn drop(&mut self) {
                                ACTIVE_CLIENTS.fetch_sub(1, Ordering::AcqRel);
                            }
                        }
                        let _guard = ClientGuard;
                        handle_client(stream, &token, &manager);
                    })
                    .is_err()
                {
                    ACTIVE_CLIENTS.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {
                continue;
            }
            Err(_) => {
                if SHUTDOWN_REQUESTED.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    cleanup_paths();
}

fn handle_client(stream: LocalSocketStream, token: &str, manager: &Arc<IndexerManager>) {
    let _ = stream.set_recv_timeout(Some(CLIENT_IO_TIMEOUT));
    let mut reader = BufReader::new(&stream);
    let mut writer = &stream;
    let mut line = String::new();
    loop {
        line.clear();
        let bytes_read = match reader
            .by_ref()
            .take(MAX_REQUEST_LINE_BYTES + 1)
            .read_line(&mut line)
        {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => break,
        };
        if (bytes_read as u64) > MAX_REQUEST_LINE_BYTES {
            let _ = writeln!(
                writer,
                "{}",
                json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"request too large"}})
            );
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                let _ = writeln!(
                    writer,
                    "{}",
                    json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}})
                );
                continue;
            }
        };
        // Handshake/auth: require params.token
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(Value::Null);

        let provided = params.get("token").and_then(|t| t.as_str());
        let protocol_version = params.get("protocol_version").and_then(|v| v.as_u64());
        if let Err((code, message)) =
            babbage_lib::daemon::authenticate(token, provided, protocol_version)
        {
            let _ = writeln!(
                writer,
                "{}",
                json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
            );
            continue;
        }

        let result = match method {
            "ping" => Ok(json!({"ok": true, "protocol_version": 1})),
            "health" => match manager.state_json() {
                Ok(state) => Ok(json!({
                    "ok": true,
                    "daemon": true,
                    "protocol_version": 1,
                    "pid": std::process::id(),
                    "watcher_ok": manager.watcher_ok(),
                    "db": true,
                    "index": state["content_index_ready"].as_bool().unwrap_or(false),
                    "model": state["active_model_id"].as_u64().is_some(),
                    "state": state,
                })),
                Err(e) => Ok(json!({
                    "ok": true,
                    "daemon": true,
                    "protocol_version": 1,
                    "pid": std::process::id(),
                    "watcher_ok": manager.watcher_ok(),
                    "db": false,
                    "index": false,
                    "model": false,
                    "error": e,
                })),
            },
            "get_stats" => babbage_lib::commands::stats_for(manager),
            "get_home_data" => babbage_lib::commands::home_data_for(manager)
                .and_then(|data| serde_json::to_value(data).map_err(|e| e.to_string())),
            "toggle_pin" => {
                let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if path.is_empty() {
                    Err("toggle_pin requires a path".to_string())
                } else {
                    babbage_lib::commands::toggle_pin_for(manager, path.to_string())
                        .map(|pinned| json!(pinned))
                }
            }
            "get_scope_suggestions" => {
                let prefix = params
                    .get("prefix")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let limit = params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize);
                babbage_lib::commands::scope_suggestions_for(manager, prefix, limit)
                    .and_then(|items| serde_json::to_value(items).map_err(|e| e.to_string()))
            }
            "find_duplicates" => {
                let max_distance = params
                    .get("max_distance")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                let limit = params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize);
                babbage_lib::commands::duplicates_for(manager, max_distance, limit)
                    .and_then(|groups| serde_json::to_value(groups).map_err(|e| e.to_string()))
            }
            "find_similar_images" => {
                let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
                if path.is_empty() {
                    Err("find_similar_images requires a path".to_string())
                } else {
                    manager
                        .find_similar_images(std::path::Path::new(path), limit)
                        .and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
                }
            }
            "get_status" => serde_json::to_value(manager.get_status()).map_err(|e| e.to_string()),
            "get_config" => {
                serde_json::to_value(manager.config.read().clone()).map_err(|e| e.to_string())
            }
            "save_config" => {
                let config: BabbageConfig = match serde_json::from_value(
                    params
                        .get("config")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                ) {
                    Ok(config) => config,
                    Err(e) => {
                        let _ = writeln!(
                            writer,
                            "{}",
                            serde_json::json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":e.to_string()}})
                        );
                        continue;
                    }
                };
                match manager.apply_config(config) {
                    Ok(()) => Ok(serde_json::json!({"ok": true})),
                    Err(e) => Err(e),
                }
            }
            "reindex" => {
                if !manager.config.read().mcp_allow_reindex {
                    Err("reindex is disabled; enable mcp_allow_reindex in config.json".to_string())
                } else {
                    manager.start_indexing();
                    Ok(json!({"started": true}))
                }
            }
            "rescan" => {
                // GUI-initiated re-scan of the watched folders. Unlike the
                // MCP `reindex` tool this is not gated on
                // `mcp_allow_reindex`: it is the user speaking from the
                // app's own UI, not an agent.
                //
                // Reload the config the GUI just saved (setup completion,
                // wizard changes): crawling the previous in-memory config
                // would either use stale watched dirs or, worse, the default
                // pre-setup roots if setup finished while the daemon was up.
                let _ = manager.apply_config(BabbageConfig::load());
                manager.start_indexing();
                Ok(json!({"started": true}))
            }
            "reembed_all" => {
                manager.on_semantic_model_changed();
                Ok(json!({"started": true}))
            }
            "search" => {
                let query = params.get("query").and_then(|v| v.as_str()).unwrap_or("");
                let limit = params.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
                let offset = params.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let with_snippets = params
                    .get("snippets")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if let Some(start_after) = params.get("start_after").and_then(|v| v.as_str()) {
                    manager
                        .search_page_after(query, limit, start_after, with_snippets)
                        .and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
                } else {
                    let sort = params
                        .get("sort")
                        .and_then(Value::as_str)
                        .map(babbage_lib::search::SortOrder::parse)
                        .unwrap_or_default();
                    manager
                        .search_page_sorted(query, limit, offset, with_snippets, sort)
                        .and_then(|r| serde_json::to_value(r).map_err(|e| e.to_string()))
                }
            }
            "get_snippets" => {
                let paths: Vec<String> = {
                    let metadata = manager.metadata.read();
                    params
                        .get("paths")
                        .and_then(|v| v.as_array())
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|item| item.as_str())
                                .filter(|p| metadata.get(Path::new(p)).is_some())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let query = params.get("query").and_then(|v| v.as_str()).unwrap_or("");
                serde_json::to_value(babbage_lib::commands::compute_snippets(paths, query))
                    .map_err(|e| e.to_string())
            }
            "read_snippet" => {
                let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("");
                if path.is_empty() {
                    Err("read_snippet requires a path".to_string())
                } else {
                    let allowed = {
                        let cfg = manager.config.read();
                        babbage_lib::agent::agent_read_allowed(
                            &cfg.agent_scoped_roots,
                            &cfg.excluded_extensions,
                            path,
                        )
                    };
                    if !allowed {
                        Err("read_snippet: path is not permitted by agent policy".to_string())
                    } else if manager.metadata.read().get(Path::new(path)).is_none() {
                        Err(format!("read_snippet: path is not in the index: {}", path))
                    } else {
                        let query = params.get("query").and_then(|v| v.as_str());
                        let max_tokens = params
                            .get("max_tokens")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(256)
                            .clamp(32, 1024) as usize;
                        match babbage_lib::agent::mcp::extract_text(Path::new(path)) {
                            Some(text) => {
                                let (line_start, line_end, window, truncated) =
                                    babbage_lib::agent::mcp::read_snippet_window(
                                        &text, query, max_tokens,
                                    );
                                Ok(json!({
                                    "path": path,
                                    "line_start": line_start,
                                    "line_end": line_end,
                                    "text": window,
                                    "truncated": truncated,
                                }))
                            }
                            None => Err(format!("Could not read text from {}", path)),
                        }
                    }
                }
            }
            "index_state" => manager.state_json(),
            "shutdown" => {
                let resp = json!({"jsonrpc":"2.0","id":id,"result":{"ok":true,"shutting_down":true}});
                let _ = writeln!(writer, "{}", resp);
                let _ = writer.flush();
                SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
                break;
            }
            _ => Err(format!("unknown method {}", method)),
        };

        let resp = match result {
            Ok(r) => json!({"jsonrpc":"2.0","id":id,"result":r}),
            Err(e) => json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":e}}),
        };
        let _ = writeln!(writer, "{}", resp);
    }
}
