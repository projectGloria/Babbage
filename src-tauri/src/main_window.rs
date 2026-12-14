//! The one place the main search window is created, shown, and hidden.
//!
//! Hiding destroys the webview, so the WebKit processes exit and the hidden
//! app keeps only the Rust side (indexer, watcher, daemon client). Showing
//! creates the window again from the same settings. The last query is kept in
//! Rust so the search comes back where the user left it.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};

pub const LABEL: &str = "main";

static LAST_QUERY: Mutex<String> = Mutex::new(String::new());
static RECENT_QUERIES: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static CREATED_TRANSPARENT: AtomicBool = AtomicBool::new(false);
type WindowBounds = ((u32, u32), (i32, i32));
static LAST_APP_BOUNDS: Mutex<Option<WindowBounds>> = Mutex::new(None);
/// Serializes window show/hide/toggle/mode-recreate transitions across threads.
static WINDOW_OP_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// Set once the on-disk copy has been read (or found absent), so a missing
/// file is not looked for again on every window open.
static LAST_QUERY_LOADED: AtomicBool = AtomicBool::new(false);

const LAST_QUERY_FILE: &str = "last_query.txt";
/// A query longer than this is not something a person typed; ignore the file.
const LAST_QUERY_MAX_BYTES: u64 = 4096;

/// Whether `query` is a search worth reopening on. An emptied field and a
/// slash command are not: the window should open on the last real search.
fn is_restorable(query: &str) -> bool {
    let trimmed = query.trim();
    !trimmed.is_empty() && !trimmed.starts_with('/') && !trimmed.starts_with('>')
}

pub fn remember_query(query: &str) {
    if !is_restorable(query) {
        return;
    }
    if let Ok(mut q) = LAST_QUERY.lock() {
        q.clear();
        q.push_str(query);
    }
}

fn read_last_query(path: &Path) -> Option<String> {
    if std::fs::metadata(path).ok()?.len() > LAST_QUERY_MAX_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let line = text.lines().next().unwrap_or_default();
    is_restorable(line).then(|| line.to_string())
}

fn write_last_query(path: &Path, query: &str) {
    if !is_restorable(query) {
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, query);
}

/// Writes the last search to disk so the next launch opens on it. Called when
/// the window is hidden and when the app exits, not per keystroke.
pub fn persist_last_query() {
    let query = LAST_QUERY.lock().map(|q| q.clone()).unwrap_or_default();
    write_last_query(
        &crate::config::BabbageConfig::config_dir().join(LAST_QUERY_FILE),
        &query,
    );
}

pub fn record_recent_query(query: &str) {
    let trimmed = query.trim();
    if trimmed.starts_with('/') {
        return;
    }
    let count = trimmed.chars().count();
    if count == 0 {
        return;
    }
    if count == 1 {
        let ch = trimmed.chars().next().unwrap_or_default();
        if !crate::indexer::tokenizer::is_cjk(ch) {
            return;
        }
    }
    let mut list = match RECENT_QUERIES.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let trimmed_lower = trimmed.to_lowercase();
    // Case-insensitive deduplication. A new query that extends an older one
    // ("invo" -> "invoice") supersedes it: the older entry was a step along
    // the way, not a search worth offering again.
    list.retain(|q| {
        let q_lower = q.to_lowercase();
        q_lower != trimmed_lower && !trimmed_lower.starts_with(q_lower.as_str())
    });
    list.push_front(trimmed.to_string());
    if list.len() > 5 {
        list.pop_back();
    }
}

pub fn recent_queries() -> Vec<String> {
    let list = match RECENT_QUERIES.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    list.iter().cloned().collect()
}

pub fn clear_recent_queries() {
    let mut list = match RECENT_QUERIES.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    list.clear();
}

pub fn last_query() -> String {
    let Ok(mut q) = LAST_QUERY.lock() else {
        return String::new();
    };
    // First open after a launch: nothing typed yet, so fall back to what the
    // previous run left on disk.
    if q.is_empty() && !LAST_QUERY_LOADED.swap(true, Ordering::Relaxed) {
        let path = crate::config::BabbageConfig::config_dir().join(LAST_QUERY_FILE);
        if let Some(saved) = read_last_query(&path) {
            *q = saved;
        }
    }
    q.clone()
}

fn existing(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(LABEL)
}

fn create(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    // In "app" mode the window is a normal application window: decorated,
    // opaque, in the dock/taskbar, and not pinned above other windows. In
    // "launcher" mode it stays frameless, off the taskbar, and floats like a
    // palette. (`app_mode` itself defaults to launcher in the config so
    // existing installs keep their behavior; Setup defaults new users to app.)
    //
    // Before setup is complete the window is always created as an ordinary
    // app window. The first-run wizard can index for a long time, so it has to
    // be minimisable and findable in the dock/taskbar; a frameless, off-taskbar,
    // always-on-top palette cannot be minimised or restored, and that is what a
    // fresh install used to get while the wizard was running. The user's mode
    // choice is applied when the wizard closes (`apply_window_mode`).
    let config = crate::config::BabbageConfig::load();
    let in_setup = !config.is_setup_complete;
    let launcher = !in_setup && config.app_mode != "app";
    CREATED_TRANSPARENT.store(launcher, Ordering::Relaxed);
    let window = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("index.html".into()))
        .title("Babbage")
        .inner_size(920.0, 640.0)
        .min_inner_size(720.0, 520.0)
        .decorations(!launcher)
        .transparent(launcher)
        // Never pinned above other windows, in either mode: a floating
        // palette that covers everything else was more annoying than useful.
        .always_on_top(false)
        .skip_taskbar(launcher)
        .visible_on_all_workspaces(launcher)
        .center()
        .shadow(true)
        .resizable(true)
        .visible(false)
        .build()?;

    if !launcher
        && let Ok(guard) = LAST_APP_BOUNDS.lock()
        && let Some(((w, h), (x, y))) = *guard
    {
        let _ = window.set_size(tauri::PhysicalSize::new(w, h));
        let _ = window.set_position(tauri::PhysicalPosition::new(x, y));
    }

    // Closing the window hides it and keeps the app running in the tray.
    //
    // App mode used to call `exit(0)` here, which threw away the loaded
    // metadata database, full-text index and semantic units, and paid for them
    // again on the next open. On a large corpus that is several seconds per
    // open, for a window the user is about to close again. Hiding keeps the
    // Rust side warm; `hide` destroys the webview and trims memory, so what
    // stays resident is the index, not a UI.
    //
    // Quitting stays explicit: the tray's Quit item, or `close_to_background`
    // turned off. Both modes now behave the same way, because both are
    // background-resident apps; the mode only decides what the window looks
    // like.
    //
    // Config is read inside the handler so a Settings change applies to the
    // live window without recreating it.
    let app_handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event {
            if !crate::config::BabbageConfig::load().close_to_background {
                app_handle.exit(0);
                return;
            }
            api.prevent_close();
            hide(&app_handle);
        }
    });
    Ok(window)
}

/// Applies the parts of `app_mode` that can change on a live window. App mode
/// gets native decorations (title bar, minimize/close) so it behaves like a
/// normal desktop window; launcher mode stays frameless.
pub fn apply_mode(window: &WebviewWindow, app_mode: &str) {
    // While the setup wizard is up, the window stays an ordinary app window
    // whatever mode is configured: a frameless, off-taskbar, always-on-top
    // palette cannot be minimised or restored, and the wizard sits there for
    // the whole first scan. `apply_window_mode` runs again when it closes.
    // `is_setup_complete` rather than `is_setup_done`: the latter also waits
    // for the first scan to finish, and the wizard closes before that, so the
    // user's chosen mode would be ignored until the next launch.
    let setup_complete = crate::config::BabbageConfig::load().is_setup_complete;
    let launcher = app_mode != "app" && setup_complete;
    if launcher != CREATED_TRANSPARENT.load(Ordering::Relaxed) {
        // `transparent(...)` can only be configured at window creation time;
        // recreate so switching modes leaves no opaque-corner artifacts.
        // Run off the caller's thread so an IPC handler invoking `apply_mode`
        // finishes returning before the window is destroyed, and never call
        // `kill_webview_processes()` right before recreating (that races with
        // WebView2 initialization).
        let app_handle = window.app_handle().clone();
        std::thread::spawn(move || {
            // Brief yield so the in-flight IPC reply flushes cleanly.
            std::thread::sleep(std::time::Duration::from_millis(30));
            let _guard = WINDOW_OP_LOCK.lock();
            hide_locked(&app_handle, false);
            for _ in 0..40 {
                if app_handle.get_webview_window(LABEL).is_none() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            show_locked(&app_handle);
        });
        return;
    }
    let _guard = WINDOW_OP_LOCK.lock();
    let _ = window.set_decorations(!launcher);
    let _ = window.set_skip_taskbar(launcher);
    let _ = window.set_always_on_top(false);
    let _ = window.set_visible_on_all_workspaces(launcher);
}

/// Tells the user why the app has no window, even when release builds run
/// without a console. The log path is included so a bug report is actionable.
fn report_creation_failure(app: &AppHandle, error: &str) {
    crate::crashlog::record_error("main window creation", error);
    crate::say_err!("[Babbage] could not create the window: {error}");

    use tauri_plugin_dialog::DialogExt;
    let hint = if cfg!(windows) {
        "\n\nThis usually means the Microsoft Edge WebView2 runtime is missing or broken. Install it from Microsoft, then try again."
    } else {
        ""
    };
    // `blocking_show` must not run on the main thread, and this is called from
    // `.setup` and tray handlers. `show` is non-blocking and posts the dialog
    // to the platform's event loop.
    app.dialog()
        .message(format!(
            "Babbage could not open its window.\n\n{error}{hint}\n\nDetails were written to:\n{}",
            crate::crashlog::path().display()
        ))
        .title("Babbage could not start")
        .show(|_| {});
}

fn show_locked(app: &AppHandle) {
    let window = match existing(app) {
        Some(w) => w,
        None => match create(app) {
            Ok(w) => w,
            Err(e) => {
                report_creation_failure(app, &e.to_string());
                return;
            }
        },
    };
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
}

/// Shows the search window, creating it if it was hidden (destroyed).
pub fn show(app: &AppHandle) {
    let _guard = WINDOW_OP_LOCK.lock();
    show_locked(app);
}

fn hide_locked(app: &AppHandle, kill_webview: bool) {
    persist_last_query();
    if let Some(window) = existing(app) {
        if crate::config::BabbageConfig::load().app_mode == "app"
            && !window.is_minimized().unwrap_or(false)
            && let (Ok(size), Ok(pos)) = (window.inner_size(), window.outer_position())
            && size.width >= 320
            && size.height >= 240
            && let Ok(mut guard) = LAST_APP_BOUNDS.lock()
        {
            *guard = Some(((size.width, size.height), (pos.x, pos.y)));
        }
        // Hide first, then destroy: on Windows, tearing down a visible
        // transparent + always-on-top window while WebView2 crashes out (the
        // process list is killed below) can briefly leave a composited ghost
        // frame on screen. Once hidden, nothing of the window is visible.
        let _ = window.hide();
        let _ = window.destroy();
    }
    if kill_webview {
        // WebKit/WebView helpers otherwise stay alive after the window is
        // destroyed, keeping tens to hundreds of MB resident. Kill them and trim
        // the allocator so the hidden app keeps only the Rust side.
        crate::util::memory::kill_webview_processes();
        crate::util::memory::trim_working_set();
    }
}

/// Hides the search window by destroying it, then returns freed memory.
pub fn hide(app: &AppHandle) {
    let _guard = WINDOW_OP_LOCK.lock();
    hide_locked(app, true);
}

/// Shows the window if it is hidden, hides it if it is shown.
///
/// Desktop-app windows are never hidden by a toggle: the tray item, a stray
/// `--toggle`, or a shortcut registered before a mode change should bring the
/// window forward, not make a normal app vanish from the taskbar.
pub fn toggle(app: &AppHandle) {
    let _guard = WINDOW_OP_LOCK.lock();
    let should_hide = existing(app).is_some_and(|w| {
        w.is_visible().unwrap_or(false)
            && !w.is_minimized().unwrap_or(false)
            && w.is_focused().unwrap_or(false)
    });
    if should_hide && crate::config::BabbageConfig::load().app_mode != "app" {
        hide_locked(app, true);
    } else {
        show_locked(app);
    }
}

/// Returns freed heap pages to the OS. glibc otherwise keeps them, so the
/// process can report more memory than it still uses.
pub fn release_free_memory() {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_query_file_round_trips_and_skips_what_is_not_a_search() {
        let dir = std::env::temp_dir().join(format!(
            "babbage-last-query-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let path = dir.join(LAST_QUERY_FILE);

        assert_eq!(read_last_query(&path), None, "no file yet");

        write_last_query(&path, "Nihil.cfg");
        assert_eq!(read_last_query(&path).as_deref(), Some("Nihil.cfg"));

        // An emptied field or a slash command never replaces the last search.
        write_last_query(&path, "");
        write_last_query(&path, "   ");
        write_last_query(&path, "/reindex");
        assert_eq!(read_last_query(&path).as_deref(), Some("Nihil.cfg"));

        // A file that is not a plausible query is ignored, not restored.
        std::fs::write(&path, "x".repeat(LAST_QUERY_MAX_BYTES as usize + 1)).unwrap();
        assert_eq!(read_last_query(&path), None);
        std::fs::write(&path, "/doctor").unwrap();
        assert_eq!(read_last_query(&path), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_queries_records_deduplicates_and_caps_at_five() {
        clear_recent_queries();
        assert!(recent_queries().is_empty());

        // Single Latin character and empty strings are ignored
        record_recent_query("");
        record_recent_query("   ");
        record_recent_query("a");
        record_recent_query("  b  ");
        assert!(recent_queries().is_empty());

        // Slash commands are ignored
        record_recent_query("/settings");
        record_recent_query("/doctor");
        assert!(recent_queries().is_empty());

        // Single CJK characters are valid and retained
        record_recent_query("税");
        assert_eq!(recent_queries(), vec!["税"]);
        record_recent_query("书");
        assert_eq!(recent_queries(), vec!["书", "税"]);

        clear_recent_queries();

        // Valid queries
        record_recent_query("alpha");
        record_recent_query("beta");
        record_recent_query("gamma");
        assert_eq!(recent_queries(), vec!["gamma", "beta", "alpha"]);

        // Case-insensitive deduplication moves to front
        record_recent_query("Alpha");
        assert_eq!(recent_queries(), vec!["Alpha", "gamma", "beta"]);

        // Prefix extension superseding
        record_recent_query("Alpha project");
        assert_eq!(recent_queries(), vec!["Alpha project", "gamma", "beta"]);

        // Typing prefixes collapse into the final query
        record_recent_query("inv");
        record_recent_query("invo");
        record_recent_query("invoice");
        assert_eq!(recent_queries(), vec!["invoice", "Alpha project", "gamma", "beta"]);
        clear_recent_queries();
        record_recent_query("gamma");
        record_recent_query("Alpha project");

        // Cap at 5
        record_recent_query("delta");
        record_recent_query("epsilon");
        record_recent_query("zeta");
        assert_eq!(
            recent_queries(),
            vec!["zeta", "epsilon", "delta", "Alpha project", "gamma"]
        );
        assert_eq!(recent_queries().len(), 5);

        clear_recent_queries();
        assert!(recent_queries().is_empty());
    }
}
