#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use minutes_core::Config;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tauri::{
    menu::{Menu, MenuItem, SubmenuBuilder},
    tray::TrayIconBuilder,
    Emitter, LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindowBuilder,
};

#[cfg(feature = "parakeet")]
#[used]
static PARAKEET_FEATURE_SENTINEL: &[u8] = b"transcribe_parakeet parakeet_helper\0";

mod call_capture;
mod call_detect;
#[cfg(target_os = "macos")]
mod capture_recovery_qa;
#[cfg(target_os = "macos")]
mod cli_setup;
mod commands;
mod context;
mod customize_theme;
mod dictation_experience;
mod dictation_field;
mod dictation_transcribe_commands;
mod meeting_doc_commands;
mod palette_dispatch;
mod parakeet_install_commands;
mod pty;
mod pty_foreground;
mod recall_herdr;
mod recall_tabs;
mod recording_audio;
mod secret_store;
mod semantic_commands;
mod shortcut_manager;
mod text_insertion;
mod transcribe_install_commands;
mod tray_schedule;
mod voice_enroll_commands;
mod voice_settings;
mod workspace_commands;

const MINUTES_WEBSITE_URL: &str = "https://useminutes.app";
const MINUTES_CHANGELOG_URL: &str = "https://github.com/silverstein/minutes/releases";
const MINUTES_DISCUSSIONS_URL: &str = "https://github.com/silverstein/minutes/discussions";
const MAIN_WINDOW_TRANSPARENT: bool = false;
#[cfg(target_os = "macos")]
const MAIN_WINDOW_APPLY_VIBRANCY: bool = false;
#[cfg(target_os = "macos")]
const APPLE_SPEECH_TRANSPORT_ACCEPTANCE_ARG: &str = "--apple-speech-transport-acceptance";
#[cfg(target_os = "macos")]
const APPLE_SPEECH_RUNTIME_ACCEPTANCE_ARG: &str = "--apple-speech-runtime-acceptance";

static CLEAN_EXIT_STARTED: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "macos")]
static MACOS_TERMINATE_APP_HANDLE: OnceLock<tauri::AppHandle> = OnceLock::new();

#[cfg(target_os = "macos")]
fn maybe_run_apple_speech_transport_acceptance() -> Option<i32> {
    let mut arguments = std::env::args_os();
    let _executable = arguments.next();
    if arguments.next().as_deref()
        != Some(std::ffi::OsStr::new(APPLE_SPEECH_TRANSPORT_ACCEPTANCE_ARG))
    {
        return None;
    }
    if arguments.next().is_some() {
        eprintln!("Apple Speech transport acceptance accepts no caller-supplied input");
        return Some(64);
    }
    match minutes_core::apple_speech_worker::run_signed_transport_acceptance() {
        Ok(runtime_supported) => {
            println!("apple-speech-signed-byte-transport=accepted");
            println!("apple-speech-signed-runtime-supported={runtime_supported}");
            Some(0)
        }
        Err(error) => {
            eprintln!("Apple Speech signed byte-transport acceptance failed: {error}");
            Some(1)
        }
    }
}

#[cfg(target_os = "macos")]
fn maybe_run_apple_speech_runtime_acceptance() -> Option<i32> {
    let mut arguments = std::env::args_os();
    let _executable = arguments.next();
    if arguments.next().as_deref()
        != Some(std::ffi::OsStr::new(APPLE_SPEECH_RUNTIME_ACCEPTANCE_ARG))
    {
        return None;
    }
    if arguments.next().is_some() {
        eprintln!("Apple Speech runtime acceptance accepts no caller-supplied input");
        return Some(64);
    }
    match minutes_core::apple_speech_worker::run_signed_runtime_acceptance() {
        Ok(receipt) => {
            println!("apple-speech-signed-runtime=accepted");
            println!("apple-speech-signed-runtime-supported=true");
            println!("apple-speech-module={}", receipt.module_id);
            println!("apple-speech-word-count={}", receipt.word_count);
            println!("apple-speech-segment-count={}", receipt.segment_count);
            println!(
                "apple-speech-first-result-ms={}",
                receipt
                    .first_result_elapsed_ms
                    .map_or_else(|| "null".to_string(), |value| value.to_string())
            );
            println!("apple-speech-total-elapsed-ms={}", receipt.total_elapsed_ms);
            Some(0)
        }
        Err(error) => {
            eprintln!("Apple Speech signed runtime acceptance failed: {error}");
            Some(1)
        }
    }
}

/// Window-state flags we write ourselves. VISIBLE is left out on purpose: the
/// main window is often hidden to the tray when we save, and recording that
/// would reopen the app with no window.
fn persisted_window_state_flags() -> tauri_plugin_window_state::StateFlags {
    tauri_plugin_window_state::StateFlags::all() - tauri_plugin_window_state::StateFlags::VISIBLE
}

/// Write window sizes and positions to `window-state.json` now.
///
/// tauri-plugin-window-state only writes on `RunEvent::Exit`, and Minutes
/// never emits it: quit, restart and update all leave through
/// `exit_process_without_destructors` (`_exit` on macOS, `process::exit`
/// elsewhere) to avoid the C++ static-destructor crash. So the file was
/// never refreshed after the first save, and every launch restored that old
/// size. We save after resizes settle and once more before exiting.
///
/// Call this only on the event-loop thread; use
/// [`persist_window_state_on_event_loop`] from anywhere else.
/// `save_window_state` holds the plugin's cache lock while it reads each
/// window's geometry. Off the event-loop thread every one of those reads is a
/// blocking round trip to the event loop, and the plugin's own move, resize
/// and close handlers take the same lock on that thread. A window event
/// arriving mid-save therefore deadlocks the app (#1358).
fn persist_window_state(app: &tauri::AppHandle) {
    use tauri_plugin_window_state::AppHandleExt;
    if let Err(error) = app.save_window_state(persisted_window_state_flags()) {
        eprintln!("[window-state] save failed: {error}");
    }
}

/// The thread running the Tauri event loop, recorded in `setup`.
static EVENT_LOOP_THREAD: OnceLock<std::thread::ThreadId> = OnceLock::new();

fn on_event_loop_thread() -> bool {
    EVENT_LOOP_THREAD
        .get()
        .is_some_and(|id| *id == std::thread::current().id())
}

/// Save window state on the event-loop thread, from any thread.
///
/// On the event-loop thread this saves directly. Elsewhere it queues the save
/// there; with `wait` it then waits up to that long (exit paths), and gives up
/// rather than hang if the event loop is busy or gone.
fn persist_window_state_on_event_loop(app: &tauri::AppHandle, wait: Option<std::time::Duration>) {
    if on_event_loop_thread() {
        persist_window_state(app);
        return;
    }
    let (done, finished) = std::sync::mpsc::sync_channel::<()>(1);
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        persist_window_state(&handle);
        let _ = done.send(());
    }) {
        eprintln!("[window-state] could not reach the event loop to save: {error}");
        return;
    }
    if let Some(timeout) = wait {
        if finished.recv_timeout(timeout).is_err() {
            eprintln!(
                "[window-state] save did not finish within {timeout:?}; continuing without it"
            );
        }
    }
}

/// How long an exit path off the event loop waits for the final save.
const WINDOW_STATE_EXIT_SAVE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

static WINDOW_STATE_LAST_CHANGE_MS: AtomicU64 = AtomicU64::new(0);
static WINDOW_STATE_SAVE_PENDING: AtomicBool = AtomicBool::new(false);
const WINDOW_STATE_SETTLE_MS: u64 = 800;

fn window_state_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Save once the window has stopped moving or resizing for a moment. A drag
/// fires dozens of events; one background waiter covers all of them.
fn schedule_window_state_save(app: &tauri::AppHandle) {
    WINDOW_STATE_LAST_CHANGE_MS.store(window_state_now_ms(), Ordering::Relaxed);
    if WINDOW_STATE_SAVE_PENDING.swap(true, Ordering::AcqRel) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(WINDOW_STATE_SETTLE_MS / 2));
        let last = WINDOW_STATE_LAST_CHANGE_MS.load(Ordering::Relaxed);
        if window_state_now_ms().saturating_sub(last) >= WINDOW_STATE_SETTLE_MS {
            WINDOW_STATE_SAVE_PENDING.store(false, Ordering::Release);
            persist_window_state_on_event_loop(&app, None);
            break;
        }
    });
}

/// Pure state machine for the macOS post-fullscreen-exit WebView redraw nudge
/// (#1564). Kept platform-agnostic so the transition, debounce, and re-entry
/// invariants are unit-tested on every OS.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Default)]
struct FullscreenExitRedrawTracker {
    was_fullscreen: bool,
    exit_pending: bool,
    nudging: bool,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FullscreenExitAction {
    None,
    /// Ignore window-state persistence because this event was caused by our
    /// synthetic 1pt redraw nudge.
    IgnoreSynthetic,
    /// Fullscreen exit detected (or still animating); arm/refresh the settle
    /// timer so we nudge once the Space transition completes.
    ScheduleRedraw,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl FullscreenExitRedrawTracker {
    fn observe(&mut self, is_fullscreen: bool, is_resize: bool) -> FullscreenExitAction {
        if is_fullscreen {
            self.was_fullscreen = true;
            self.exit_pending = false;
            return if self.nudging {
                FullscreenExitAction::IgnoreSynthetic
            } else {
                FullscreenExitAction::None
            };
        }
        if self.nudging {
            return FullscreenExitAction::IgnoreSynthetic;
        }
        if self.was_fullscreen {
            self.was_fullscreen = false;
            self.exit_pending = true;
            return FullscreenExitAction::ScheduleRedraw;
        }
        if self.exit_pending && is_resize {
            return FullscreenExitAction::ScheduleRedraw;
        }
        FullscreenExitAction::None
    }

    fn begin_nudge_if_pending(&mut self) -> bool {
        if self.exit_pending && !self.was_fullscreen && !self.nudging {
            self.exit_pending = false;
            self.nudging = true;
            true
        } else {
            false
        }
    }

    fn finish_nudge(&mut self) {
        self.nudging = false;
    }

    fn is_exit_pending(&self) -> bool {
        self.exit_pending && !self.was_fullscreen
    }
}

/// Choose a 1-logical-pixel temporary width that never violates the window's
/// minimum width and never expands past a screen-wide window.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn compute_redraw_nudge_width(logical_width: f64, min_width: f64) -> f64 {
    if logical_width >= min_width + 1.0 {
        logical_width - 1.0
    } else {
        logical_width + 1.0
    }
}

/// Only restore the original size if the user hasn't manually dragged the
/// window during the 2-frame redraw nudge.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn should_restore_after_nudge(
    current_logical_w: f64,
    current_logical_h: f64,
    expected_nudge_w: f64,
    original_h: f64,
) -> bool {
    (current_logical_w - expected_nudge_w).abs() <= 2.0
        && (current_logical_h - original_h).abs() <= 2.0
}

#[cfg(target_os = "macos")]
const MAIN_WINDOW_MIN_LOGICAL_WIDTH: f64 = 460.0;
#[cfg(target_os = "macos")]
const FULLSCREEN_EXIT_SETTLE_MS: u64 = 220;
#[cfg(target_os = "macos")]
const FULLSCREEN_NUDGE_FRAME_MS: u64 = 32;

#[cfg(target_os = "macos")]
static FULLSCREEN_EXIT_TRACKER: std::sync::OnceLock<std::sync::Mutex<FullscreenExitRedrawTracker>> =
    std::sync::OnceLock::new();
#[cfg(target_os = "macos")]
static FULLSCREEN_EXIT_LAST_RESIZE_MS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "macos")]
static FULLSCREEN_EXIT_WAITER_ACTIVE: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "macos")]
fn fullscreen_exit_tracker() -> &'static std::sync::Mutex<FullscreenExitRedrawTracker> {
    FULLSCREEN_EXIT_TRACKER
        .get_or_init(|| std::sync::Mutex::new(FullscreenExitRedrawTracker::default()))
}

/// Track fullscreen -> windowed transitions on the macOS main window and
/// trigger a 1-logical-pixel resize-and-restore nudge once the native Space
/// exit animation settles. Returns `true` when the caller should skip
/// scheduling a window-state save (synthetic nudge event).
///
/// Workaround for #1564: on macOS 26/27 (especially multi-display setups),
/// WKWebView behind `TitleBarStyle::Overlay` can stall its compositor surface
/// after exiting native fullscreen until a real frame size change forces WebKit
/// to re-commit its backing store.
#[cfg(target_os = "macos")]
fn handle_macos_fullscreen_window_event(window: &tauri::Window, is_resize: bool) -> bool {
    let is_fullscreen = window.is_fullscreen().unwrap_or(false);
    let action = match fullscreen_exit_tracker().lock() {
        Ok(mut guard) => guard.observe(is_fullscreen, is_resize),
        Err(poisoned) => poisoned.into_inner().observe(is_fullscreen, is_resize),
    };
    match action {
        FullscreenExitAction::None => false,
        FullscreenExitAction::IgnoreSynthetic => true,
        FullscreenExitAction::ScheduleRedraw => {
            FULLSCREEN_EXIT_LAST_RESIZE_MS.store(window_state_now_ms(), Ordering::Relaxed);
            if !FULLSCREEN_EXIT_WAITER_ACTIVE.swap(true, Ordering::AcqRel) {
                let app = window.app_handle().clone();
                std::thread::spawn(move || loop {
                    std::thread::sleep(std::time::Duration::from_millis(
                        FULLSCREEN_EXIT_SETTLE_MS / 2,
                    ));
                    let still_pending = match fullscreen_exit_tracker().lock() {
                        Ok(guard) => guard.is_exit_pending(),
                        Err(poisoned) => poisoned.into_inner().is_exit_pending(),
                    };
                    if !still_pending {
                        FULLSCREEN_EXIT_WAITER_ACTIVE.store(false, Ordering::Release);
                        break;
                    }
                    let last = FULLSCREEN_EXIT_LAST_RESIZE_MS.load(Ordering::Relaxed);
                    if window_state_now_ms().saturating_sub(last) >= FULLSCREEN_EXIT_SETTLE_MS {
                        let should_nudge = match fullscreen_exit_tracker().lock() {
                            Ok(mut guard) => guard.begin_nudge_if_pending(),
                            Err(poisoned) => poisoned.into_inner().begin_nudge_if_pending(),
                        };
                        FULLSCREEN_EXIT_WAITER_ACTIVE.store(false, Ordering::Release);
                        if should_nudge {
                            perform_macos_fullscreen_redraw_nudge(app);
                        }
                        break;
                    }
                });
            }
            false
        }
    }
}

#[cfg(target_os = "macos")]
fn perform_macos_fullscreen_redraw_nudge(app: tauri::AppHandle) {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Option<(f64, f64, f64)>>(1);
    let app_step1 = app.clone();
    let dispatch_ok = app
        .run_on_main_thread(move || {
            let result = (|| {
                let win = app_step1.get_webview_window("main")?;
                if !win.is_visible().unwrap_or(false) || win.is_fullscreen().unwrap_or(true) {
                    return None;
                }
                let scale = win
                    .scale_factor()
                    .ok()
                    .filter(|s| s.is_finite() && *s > 0.0)?;
                let size = win.inner_size().ok()?;
                let orig_w = (size.width as f64 / scale).round();
                let orig_h = (size.height as f64 / scale).round();
                if orig_w <= 0.0 || orig_h <= 0.0 {
                    return None;
                }
                let nudge_w = compute_redraw_nudge_width(orig_w, MAIN_WINDOW_MIN_LOGICAL_WIDTH);
                win.set_size(tauri::Size::Logical(tauri::LogicalSize::new(
                    nudge_w, orig_h,
                )))
                .ok()?;
                Some((orig_w, orig_h, nudge_w))
            })();
            let _ = tx.send(result);
        })
        .is_ok();

    let Some((orig_w, orig_h, nudge_w)) = dispatch_ok
        .then(|| {
            rx.recv_timeout(std::time::Duration::from_secs(1))
                .ok()
                .flatten()
        })
        .flatten()
    else {
        match fullscreen_exit_tracker().lock() {
            Ok(mut guard) => guard.finish_nudge(),
            Err(poisoned) => poisoned.into_inner().finish_nudge(),
        }
        return;
    };

    // Wait ~2 display frames so WebKit's RemoteLayerTreeDrawingAreaProxy commits
    // a real frame at the nudged dimensions instead of coalescing with restore.
    std::thread::sleep(std::time::Duration::from_millis(FULLSCREEN_NUDGE_FRAME_MS));

    let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let app_step2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(win) = app_step2.get_webview_window("main") {
            if win.is_visible().unwrap_or(false) && !win.is_fullscreen().unwrap_or(true) {
                if let (Ok(scale), Ok(size)) = (win.scale_factor(), win.inner_size()) {
                    if scale.is_finite() && scale > 0.0 {
                        let cur_w = size.width as f64 / scale;
                        let cur_h = size.height as f64 / scale;
                        if should_restore_after_nudge(cur_w, cur_h, nudge_w, orig_h) {
                            let _ = win.set_size(tauri::Size::Logical(tauri::LogicalSize::new(
                                orig_w, orig_h,
                            )));
                        }
                    }
                }
            }
        }
        let _ = done_tx.send(());
    });
    let _ = done_rx.recv_timeout(std::time::Duration::from_secs(1));

    // Brief settle so the synchronous restore Resized event passes through
    // on_window_event while `nudging` is still true.
    std::thread::sleep(std::time::Duration::from_millis(FULLSCREEN_NUDGE_FRAME_MS));
    match fullscreen_exit_tracker().lock() {
        Ok(mut guard) => guard.finish_nudge(),
        Err(poisoned) => poisoned.into_inner().finish_nudge(),
    }
}

fn cleanup_before_process_exit(app: &tauri::AppHandle) {
    persist_window_state_on_event_loop(app, Some(WINDOW_STATE_EXIT_SAVE_WAIT));
    if let Some(state) = app.try_state::<commands::AppState>() {
        if state.copilot_active.load(Ordering::Relaxed) {
            state.copilot_stop_flag.store(true, Ordering::Release);
            let _ = minutes_core::copilot::request_stop();
        }
    }
    let sessions = app
        .try_state::<commands::AppState>()
        .and_then(|state| {
            state
                .pty_manager
                .lock()
                .ok()
                .map(|mut mgr| mgr.take_all_sessions())
        })
        .unwrap_or_default();
    crate::pty::kill_all(sessions);
    minutes_core::parakeet_sidecar::shutdown_global_parakeet_sidecar();
    minutes_core::dictation_transcribe::shutdown_persistent_transcribe_worker();
}

fn exit_process_without_destructors(code: i32) -> ! {
    #[cfg(target_os = "macos")]
    unsafe {
        libc::_exit(code);
    }

    #[cfg(not(target_os = "macos"))]
    {
        std::process::exit(code);
    }
}

/// Relaunch the app without running C++ static destructors.
/// `AppHandle::restart` ends in `std::process::exit`, which aborts via
/// `__cxa_finalize_ranges` on macOS and shows a crash dialog after every update.
pub(crate) fn restart_without_destructors(app: &tauri::AppHandle) -> ! {
    #[cfg(not(target_os = "macos"))]
    app.restart();

    #[cfg(target_os = "macos")]
    restart_macos_without_destructors(app)
}

#[cfg(target_os = "macos")]
fn restart_macos_without_destructors(app: &tauri::AppHandle) -> ! {
    // Process cleanup persists window state through AppKit. The updater
    // restarts from a tokio worker, so keep that work on the main thread
    // when available and park this one until the process exits.
    if unsafe { libc::pthread_main_np() } == 0 {
        let handle = app.clone();
        if app
            .run_on_main_thread(move || restart_macos_on_main_thread(&handle))
            .is_ok()
        {
            loop {
                std::thread::park();
            }
        }
        eprintln!("[restart] main thread unavailable; relaunching with process cleanup only");
        let env = app.env();
        let binary = tauri::process::current_binary(&env);
        cleanup_before_process_exit(app);
        relaunch_and_exit(&env, binary);
    }
    restart_macos_on_main_thread(app)
}

#[cfg(target_os = "macos")]
fn restart_macos_on_main_thread(app: &tauri::AppHandle) -> ! {
    // Match normal quit: preserve app state, then leave via _exit. Explicit
    // Tauri cleanup removes the live NSStatusItem and AppKit erases its saved
    // preferred position. Leave tray/window teardown to process termination.
    let env = app.env();
    let binary = tauri::process::current_binary(&env);
    cleanup_before_process_exit(app);
    relaunch_and_exit(&env, binary)
}

/// The `.app` bundle that contains `binary`, if any.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn enclosing_app_bundle(binary: &std::path::Path) -> Option<std::path::PathBuf> {
    binary
        .ancestors()
        .find(|p| p.extension().is_some_and(|ext| ext == "app"))
        .map(std::path::Path::to_path_buf)
}

/// Waits for `pid` to exit (up to ~10 s), then opens the bundle through
/// LaunchServices. `$1` pid, `$2` bundle, the rest are app arguments.
#[cfg(target_os = "macos")]
const RELAUNCH_AFTER_EXIT_SCRIPT: &str = r#"pid=$1; bundle=$2; shift 2
i=0
while kill -0 "$pid" 2>/dev/null && [ "$i" -lt 100 ]; do sleep 0.1; i=$((i+1)); done
if [ "$#" -gt 0 ]; then exec /usr/bin/open "$bundle" --args "$@"; fi
exec /usr/bin/open "$bundle""#;

#[cfg(target_os = "macos")]
fn relaunch_and_exit(env: &tauri::Env, binary: std::io::Result<std::path::PathBuf>) -> ! {
    // Keep the #1299 waiter: launch through LaunchServices only after the old
    // PID is gone, so the two status items do not overlap. Position retention
    // also requires leaving the old item intact until _exit; explicitly
    // removing it erases "NSStatusItem Preferred Position Item-0" before the
    // new process can restore it.
    match binary {
        Ok(path) => {
            let spawned = match enclosing_app_bundle(&path) {
                Some(bundle) => std::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg(RELAUNCH_AFTER_EXIT_SCRIPT)
                    .arg("minutes-relaunch")
                    .arg(std::process::id().to_string())
                    .arg(bundle)
                    .args(env.args_os.iter().skip(1))
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn(),
                // A raw target binary has no bundle to open.
                None => std::process::Command::new(path)
                    .args(env.args_os.iter().skip(1))
                    .spawn(),
            };
            if let Err(error) = spawned {
                eprintln!("[restart] failed to relaunch app: {error}");
            }
        }
        Err(error) => eprintln!("[restart] could not resolve current binary: {error}"),
    }
    exit_process_without_destructors(0);
}

fn finish_clean_exit(app: tauri::AppHandle, code: i32) -> ! {
    cleanup_before_process_exit(&app);
    exit_process_without_destructors(code);
}

fn request_clean_exit(app: &tauri::AppHandle, code: i32) {
    if CLEAN_EXIT_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }

    let state = app.state::<commands::AppState>();
    if commands::recording_active(&state.recording) {
        if commands::request_stop(&state.recording, &state.stop_flag).is_err() {
            CLEAN_EXIT_STARTED.store(false, Ordering::SeqCst);
            return;
        }

        let app_handle = app.clone();
        std::thread::spawn(move || {
            commands::wait_for_recording_shutdown_forever();
            finish_clean_exit(app_handle, code);
        });
    } else {
        finish_clean_exit(app.clone(), code);
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    fn class_addMethod(
        cls: *mut c_void,
        name: *mut c_void,
        imp: *const c_void,
        types: *const c_char,
    ) -> libc::c_schar;
}

#[cfg(target_os = "macos")]
unsafe extern "C" fn application_should_terminate(
    _this: *mut c_void,
    _cmd: *mut c_void,
    _sender: *mut c_void,
) -> isize {
    const NS_TERMINATE_CANCEL: isize = 0;
    const NS_TERMINATE_NOW: isize = 1;

    if let Some(app) = MACOS_TERMINATE_APP_HANDLE.get() {
        request_clean_exit(app, 0);
        NS_TERMINATE_CANCEL
    } else {
        NS_TERMINATE_NOW
    }
}

#[cfg(target_os = "macos")]
fn install_macos_terminate_hook(app: &tauri::AppHandle) {
    let _ = MACOS_TERMINATE_APP_HANDLE.set(app.clone());

    unsafe {
        let cls = objc_getClass(c"TaoAppDelegateParent".as_ptr());
        if cls.is_null() {
            eprintln!("[macos] unable to install quit hook: TaoAppDelegateParent not registered");
            return;
        }

        let selector = sel_registerName(c"applicationShouldTerminate:".as_ptr());
        if selector.is_null() {
            eprintln!("[macos] unable to install quit hook: selector registration failed");
            return;
        }

        let added = class_addMethod(
            cls,
            selector,
            application_should_terminate as *const () as *const c_void,
            c"q@:@".as_ptr(),
        );

        if added == 0 {
            eprintln!("[macos] quit hook already installed or unavailable");
        }
    }
}

#[cfg(target_os = "macos")]
fn maybe_run_hotkey_diagnostic() -> Option<i32> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if !args.iter().any(|arg| arg == "--diagnose-hotkey") {
        return None;
    }

    let config = minutes_core::Config::load();
    let mut keycode = if config.dictation.hotkey_enabled {
        config.dictation.hotkey_keycode
    } else {
        minutes_core::hotkey_macos::KEYCODE_FN
    };
    let mut output_path: Option<std::path::PathBuf> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--diagnose-hotkey-keycode" {
            if let Some(value) = iter.next() {
                if let Ok(parsed) = value.parse::<i64>() {
                    keycode = parsed;
                }
            }
        } else if arg == "--diagnose-hotkey-output" {
            if let Some(value) = iter.next() {
                output_path = Some(std::path::PathBuf::from(value));
            }
        } else if let Some(value) = arg.strip_prefix("--diagnose-hotkey-keycode=") {
            if let Ok(parsed) = value.parse::<i64>() {
                keycode = parsed;
            }
        } else if let Some(value) = arg.strip_prefix("--diagnose-hotkey-output=") {
            output_path = Some(std::path::PathBuf::from(value));
        }
    }

    let probe = minutes_core::hotkey_macos::probe_hotkey_monitor(
        keycode,
        std::time::Duration::from_millis(1200),
    );
    let current_exe = std::env::current_exe()
        .ok()
        .map(|path| path.display().to_string());
    let bundle_root = current_exe.as_ref().and_then(|path| {
        path.strip_suffix("/Contents/MacOS/minutes-app")
            .map(|root| root.to_string())
    });

    let payload = serde_json::json!({
        "mode": "diagnose-hotkey",
        "current_exe": current_exe,
        "bundle_root": bundle_root,
        "probe": probe,
    });

    match serde_json::to_string_pretty(&payload) {
        Ok(json) => {
            if let Some(path) = output_path {
                if let Some(parent) = path.parent() {
                    if let Err(error) = std::fs::create_dir_all(parent) {
                        eprintln!("failed to create diagnostic output directory: {}", error);
                        return Some(1);
                    }
                }
                if let Err(error) = std::fs::write(&path, &json) {
                    eprintln!("failed to write hotkey diagnostic: {}", error);
                    return Some(1);
                }
            }
            println!("{}", json);
        }
        Err(error) => {
            eprintln!("failed to encode hotkey diagnostic: {}", error);
            return Some(1);
        }
    }

    Some(if probe.status == "active" { 0 } else { 2 })
}

fn maybe_run_process_queue_worker() -> Option<i32> {
    if !std::env::args()
        .skip(1)
        .any(|arg| arg == "--process-queue-worker")
    {
        return None;
    }

    let config = minutes_core::config::Config::load();
    match minutes_core::jobs::process_pending_jobs(&config, |_| {}) {
        Ok(()) => Some(0),
        Err(error) => {
            eprintln!("[minutes] processing worker failed: {}", error);
            Some(1)
        }
    }
}

pub(crate) fn show_main_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        if !win.is_visible().ok().unwrap_or(false) {
            win.show().ok();
        }
        if win.is_minimized().ok().unwrap_or(false) {
            win.unminimize().ok();
        }
        if !win.is_focused().ok().unwrap_or(false) {
            win.set_focus().ok();
        }
        return;
    }
    let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        // Empty title hides the centered "Minutes" text in any native chrome.
        // The in-app brand mark (italic m + recording dot) carries the identity.
        .title("")
        // 560px was sized for a single list pane. Chat expands to half the
        // window and a document opens beside it; three panes need ~820px just
        // to reach their minimums and stop fighting near 1000. First launch
        // now opens wide enough for the layout the app actually has. Returning
        // users keep their saved size (tauri_plugin_window_state).
        .inner_size(1120.0, 720.0)
        .min_inner_size(460.0, 520.0)
        // The main window is hidden, shown, and resized while the app lives in
        // the tray. On macOS 26, keeping that long-lived WebView transparent
        // and backed by vibrancy can trip a WebKit frame-update PAC trap when
        // the hidden window is re-framed. The UI already paints solid app
        // surfaces, so keep this WebView opaque and reserve transparency for
        // short-lived overlays that need it.
        .transparent(MAIN_WINDOW_TRANSPARENT)
        .content_protected(Config::load().privacy.hide_from_screen_share)
        .focused(true);

    #[cfg(target_os = "macos")]
    {
        builder = builder
            // Keep this as a normal app window, but let the in-app header own the
            // visual chrome instead of stacking below a separate gray title bar.
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true)
            // Measured: y = 16 put the buttons' centre at ~14px, and the centre
            // moves 1:1 with y. y = 28 lands it at ~26px, the middle of the
            // 52px title row in index.html.
            .traffic_light_position(tauri::LogicalPosition::new(16.0, 28.0));
    }

    if let Ok(win) = builder.build() {
        #[cfg(target_os = "macos")]
        if MAIN_WINDOW_APPLY_VIBRANCY {
            use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial};
            apply_vibrancy(&win, NSVisualEffectMaterial::Sidebar, None, None).ok();
        }
        // Re-seed the tray appearance from the fresh window's theme. In
        // normal flow CloseRequested hides instead of destroys (see
        // on_window_event for "main"), so this branch is rare — but if
        // the main window was ever destroyed and the system appearance
        // flipped while it was absent, `ThemeChanged` never fired and the
        // cached state is stale. Reseed + repaint here is idempotent
        // when the cache is already correct (codex diff-review P2).
        if let Some(state) = app.try_state::<TrayAppearanceState>() {
            if let Some(appearance) = customize_theme::tray_appearance(app, win.theme().ok()) {
                state.set(appearance);
                sync_tray_appearance(app);
            }
        }
    }
}

#[tauri::command]
fn cmd_show_main_window(app: tauri::AppHandle) {
    show_main_window(&app);
}

#[tauri::command]
fn cmd_apply_recall_window_layout(
    app: tauri::AppHandle,
    width: f64,
    // None keeps the window's current height: Recall only ever needs width.
    height: Option<f64>,
    avoid_right_edge: bool,
) -> Result<(), String> {
    const MIN_WIDTH: f64 = 460.0;
    const MAX_WIDTH: f64 = 1400.0;
    const MIN_HEIGHT: f64 = 520.0;
    const MAX_HEIGHT: f64 = 1000.0;
    const FRAME_EPSILON: f64 = 1.0;

    if !width.is_finite() || height.is_some_and(|height| !height.is_finite()) {
        return Err("invalid recall window layout size".into());
    }

    let Some(win) = app.get_webview_window("main") else {
        return Ok(());
    };
    if !win.is_visible().ok().unwrap_or(false) {
        return Ok(());
    }
    if win.is_fullscreen().ok().unwrap_or(false) {
        return Ok(());
    }

    let width = width.clamp(MIN_WIDTH, MAX_WIDTH);
    let monitor = win.current_monitor().ok().flatten();
    let scale = monitor.as_ref().map(|monitor| monitor.scale_factor());
    let height = match (height, win.inner_size(), scale) {
        (Some(height), _, _) => height.clamp(MIN_HEIGHT, MAX_HEIGHT),
        (None, Ok(size), Some(scale)) => size.height as f64 / scale,
        (None, _, _) => return Err("could not read the window height".into()),
    };

    if avoid_right_edge {
        if let (Some(monitor), Some(scale)) = (monitor.as_ref(), scale) {
            let position = win.outer_position().map_err(|e| e.to_string())?;
            let logical_x = position.x as f64 / scale;
            let logical_y = position.y as f64 / scale;
            let work_area = monitor.work_area();
            let work_x = work_area.position.x as f64 / scale;
            let work_width = work_area.size.width as f64 / scale;
            let work_right = work_x + work_width;
            let new_right = logical_x + width;
            if new_right - work_right > FRAME_EPSILON {
                let shift_x = (logical_x - (new_right - work_right)).max(work_x);
                if (shift_x - logical_x).abs() > FRAME_EPSILON {
                    win.set_position(LogicalPosition::new(shift_x, logical_y))
                        .map_err(|e| e.to_string())?;
                }
            }
        }
    }

    let size_needs_update = match (win.inner_size(), scale) {
        (Ok(size), Some(scale)) => {
            let logical_width = size.width as f64 / scale;
            let logical_height = size.height as f64 / scale;
            (logical_width - width).abs() > FRAME_EPSILON
                || (logical_height - height).abs() > FRAME_EPSILON
        }
        _ => true,
    };

    if size_needs_update {
        win.set_size(LogicalSize::new(width, height))
            .map_err(|e| e.to_string())?;
    }

    Ok(())
}

mod voice_hud;

/// Unscaled (zoom=16) logical size each secondary window is built at. Scaling
/// always derives from this constant, never from the window's current size, so
/// repeated opens can't compound the dimensions. Keep in sync with each
/// window's `.inner_size(..)` in its builder.
fn window_base_size(label: &str) -> Option<(f64, f64)> {
    match label {
        "palette" => Some((640.0, 420.0)),
        "note" => Some((420.0, 260.0)),
        "dictation-overlay" => Some((320.0, 88.0)),
        "copilot-hud" => Some(commands::COPILOT_HUD_SIZE),
        voice_hud::LABEL => Some(voice_hud::SIZE),
        "meeting-prompt" => Some((380.0, 240.0)),
        _ => None,
    }
}

#[tauri::command]
fn cmd_scale_window(app: tauri::AppHandle, label: String, zoom: f64) -> Result<(), String> {
    const BASE: f64 = 16.0;
    let Some(win) = app.get_webview_window(&label) else {
        return Ok(());
    };
    let Some((base_w, base_h)) = window_base_size(&label) else {
        return Ok(());
    };
    let ratio = zoom / BASE;
    let width = (base_w * ratio).round();
    let height = (base_h * ratio).round();

    // setFrame from Rust works on non-resizable windows; no resizable toggle is
    // needed
    win.set_size(LogicalSize::new(width, height))
        .map_err(|e| e.to_string())?;

    // Clamp position so bottom-right anchored windows (e.g. dictation overlay)
    // don't extend off-screen after scaling up.
    let monitor = win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| win.primary_monitor().ok().flatten())
        .or_else(|| {
            app.get_webview_window("main")
                .and_then(|m| m.current_monitor().ok().flatten())
        });
    if let (Some(monitor), Ok(pos)) = (monitor, win.outer_position()) {
        let scale = monitor.scale_factor();
        let work_area = monitor.work_area();
        let work_x = work_area.position.x as f64 / scale;
        let work_y = work_area.position.y as f64 / scale;
        let work_right = work_x + work_area.size.width as f64 / scale;
        let work_bottom = work_y + work_area.size.height as f64 / scale;
        let logical_x = pos.x as f64 / scale;
        let logical_y = pos.y as f64 / scale;
        let clamped_x = logical_x.min(work_right - width).max(work_x);
        let clamped_y = logical_y.min(work_bottom - height).max(work_y);
        if (clamped_x - logical_x).abs() > 0.5 || (clamped_y - logical_y).abs() > 0.5 {
            win.set_position(LogicalPosition::new(clamped_x, clamped_y))
                .ok();
        }
    }

    Ok(())
}

fn show_note_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("note") {
        win.show().ok();
        win.set_focus().ok();
        return;
    }
    let _win = WebviewWindowBuilder::new(app, "note", WebviewUrl::App("note.html".into()))
        .title(minutes_core::i18n::tr("Add Note"))
        .inner_size(420.0, 260.0)
        .resizable(false)
        .content_protected(Config::load().privacy.hide_from_screen_share)
        .always_on_top(true)
        .center()
        .focused(true)
        .build();
}

pub fn show_terminal_window(app: &tauri::AppHandle, session_id: &str, title: &str) {
    // Use session_id as the window label (must be unique)
    let label = session_id.replace(':', "-");
    if let Some(win) = app.get_webview_window(&label) {
        win.set_title(title).ok();
        win.show().ok();
        win.set_focus().ok();
        app.emit_to(
            &label,
            &format!("terminal:title:{}", session_id),
            title.to_string(),
        )
        .ok();
        return;
    }
    // Pass session_id via a fragment so terminal.html can read it
    let url = format!("terminal.html#{}", session_id);
    let url_log = url.clone();
    match WebviewWindowBuilder::new(app, &label, WebviewUrl::App(url.into()))
        .title(title)
        .inner_size(900.0, 600.0)
        .min_inner_size(600.0, 400.0)
        .content_protected(Config::load().privacy.hide_from_screen_share)
        .center()
        .focused(true)
        .build()
    {
        Ok(_) => eprintln!("[terminal] window created: label={} url={}", label, url_log),
        Err(e) => eprintln!(
            "[terminal] window creation FAILED: {} (label={}, url={})",
            e, label, url_log
        ),
    }
}

/// Cloned references to the tray's recording-related menu items, registered
/// via `app.manage()` after menu construction so any recording-state change
/// (regardless of source — tray click, main window, hotkey, CLI, call-detect,
/// palette) can flip the menu items' enabled state through the central
/// `sync_tray_state` function.
///
/// Without this, items built with `MenuItem::with_id(..., enabled, ...)` are
/// frozen in their startup state because `enabled` is only consulted at
/// construction time. Issue #223 surfaced this: stop was always grayed out
/// when recordings started from outside the tray.
///
/// Tauri 2's `MenuItem<R>` is `Send + Sync` (it's `Arc<MenuItemInner<R>>`
/// internally with explicit unsafe impls; all setter operations marshal back
/// to the main thread), so no extra wrapping is needed.
pub struct TrayMenuHandles {
    pub record: tauri::menu::MenuItem<tauri::Wry>,
    pub quick_thought: tauri::menu::MenuItem<tauri::Wry>,
    pub stop: tauri::menu::MenuItem<tauri::Wry>,
    pub coach: tauri::menu::MenuItem<tauri::Wry>,
    /// Only exists in voice-live builds. A build that cannot open a session
    /// shows no Voice entry at all, rather than one that always errors.
    #[cfg(feature = "voice-live")]
    pub voice: tauri::menu::MenuItem<tauri::Wry>,
    // Remaining static-label items, held so a UI language switch can relabel
    // them in place via `tr()` without an app restart (see
    // `rebuild_localized_shell`). The dynamic Stop label + tooltip are handled
    // separately through `apply_tray_activity`.
    pub open: tauri::menu::MenuItem<tauri::Wry>,
    pub sensitive: tauri::menu::MenuItem<tauri::Wry>,
    pub mic_mute: tauri::menu::MenuItem<tauri::Wry>,
    pub note: tauri::menu::MenuItem<tauri::Wry>,
    pub copy_last_dictation: tauri::menu::MenuItem<tauri::Wry>,
    pub paste_last_dictation: tauri::menu::MenuItem<tauri::Wry>,
    pub reprocess_last_dictation: tauri::menu::MenuItem<tauri::Wry>,
    pub assistant: tauri::menu::MenuItem<tauri::Wry>,
    pub list: tauri::menu::MenuItem<tauri::Wry>,
    pub paste_summary: tauri::menu::MenuItem<tauri::Wry>,
    pub paste_transcript: tauri::menu::MenuItem<tauri::Wry>,
    pub screen_share: tauri::menu::MenuItem<tauri::Wry>,
    pub check_update: tauri::menu::MenuItem<tauri::Wry>,
    pub quit: tauri::menu::MenuItem<tauri::Wry>,
}

/// The active "recording-class" activity that the tray reflects. Each
/// acquisition path (`launch_recording`, `try_acquire_live`,
/// `try_acquire_dictation`) gates against the other two — but those gates
/// are check-then-CAS across separate atomics, so under concurrent starts
/// the cross-mode race window can briefly leave two flags set. The core
/// layer still serializes the actual capture session via PID + flock
/// (see `minutes_core::pid` and the run-start checks in `dictation::run` /
/// `live_transcript::run`), so the underlying audio stream is exclusive
/// even when the in-app atomics drift. The losing session's flag clears
/// when its `run` fails and its RAII guard drops, re-syncing the tray.
///
/// `derive_tray_activity` defines a deterministic priority order
/// (Recording > Live > Dictation > Copilot > Idle) so the tray renders coherently
/// during the brief drift window. Properly closing the cross-mode race
/// needs a single serialized lifecycle primitive (e.g. an `AtomicU8` mode
/// CAS or a mutex around mode reservation) — out of scope here, tracked
/// for follow-up.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TrayActivity {
    Idle,
    Recording,
    Live,
    Dictation,
    Copilot,
    /// A voice session. It does not own the capture pipeline, but it does hold
    /// the microphone, and recording is refused while it runs, so unlike
    /// Copilot it grays out the capture controls.
    Voice,
}

/// Inferred macOS menu-bar appearance. Honestly a proxy: we read the app's
/// `NSApplication.effectiveAppearance` via Tauri's `Window::theme()` API,
/// which is the system Aqua/DarkAqua choice — NOT the status item's actual
/// rendering background (which can drift in translucent / wallpaper-tinted
/// menu bar configurations). It's a good-enough heuristic for the common
/// case (status items track system appearance on stock macOS), which beats
/// the current state of a low-contrast icon on every dark menu bar.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TrayAppearance {
    Light,
    Dark,
}

impl TrayAppearance {
    fn from_theme(theme: tauri::Theme) -> Self {
        // Tauri's Theme has Light/Dark/_NonExhaustive. Default to Light for
        // any future variant — matches current asset's design target.
        match theme {
            tauri::Theme::Dark => Self::Dark,
            _ => Self::Light,
        }
    }
}

/// Last-known menu-bar appearance, seeded from `Window::theme()` and
/// updated by the `WindowEvent::ThemeChanged` listener. Stored as a
/// managed `AtomicU8` so tray syncs from any thread read a current value
/// without locking. Light = 0, Dark = 1.
pub struct TrayAppearanceState(pub Arc<AtomicU8>);

impl TrayAppearanceState {
    pub fn new(initial: TrayAppearance) -> Self {
        Self(Arc::new(AtomicU8::new(match initial {
            TrayAppearance::Light => 0,
            TrayAppearance::Dark => 1,
        })))
    }

    pub fn get(&self) -> TrayAppearance {
        match self.0.load(Ordering::Relaxed) {
            1 => TrayAppearance::Dark,
            _ => TrayAppearance::Light,
        }
    }

    pub fn set(&self, appearance: TrayAppearance) {
        self.0.store(
            match appearance {
                TrayAppearance::Light => 0,
                TrayAppearance::Dark => 1,
            },
            Ordering::Relaxed,
        );
    }
}

fn current_tray_appearance(app: &tauri::AppHandle) -> TrayAppearance {
    app.try_state::<TrayAppearanceState>()
        .map(|s| s.get())
        .unwrap_or(TrayAppearance::Light)
}

impl TrayActivity {
    fn is_active(self) -> bool {
        !matches!(self, Self::Idle)
    }

    fn blocks_capture_controls(self) -> bool {
        // Voice belongs here and Copilot does not, even though neither owns the
        // capture pipeline. The test is not who owns capture, it is whether
        // clicking Start Recording will work: a recording can begin during
        // Coach, and is refused during Voice. An enabled item that is going to
        // be refused is a lie, and Quick Thought's tray handler discards the
        // launch result, so it would fail silently.
        matches!(
            self,
            Self::Recording | Self::Live | Self::Dictation | Self::Voice
        )
    }

    fn icon_bytes(self, appearance: TrayAppearance) -> &'static [u8] {
        match (self, appearance) {
            (Self::Idle, _) => include_bytes!("../icons/icon-tray.png"),
            (Self::Recording | Self::Dictation, TrayAppearance::Light) => {
                include_bytes!("../icons/icon-recording.png")
            }
            (Self::Recording | Self::Dictation, TrayAppearance::Dark) => {
                include_bytes!("../icons/icon-recording-dark.png")
            }
            (Self::Voice, TrayAppearance::Light) => {
                include_bytes!("../icons/icon-live.png")
            }
            (Self::Voice, TrayAppearance::Dark) => {
                include_bytes!("../icons/icon-live-dark.png")
            }
            (Self::Live | Self::Copilot, TrayAppearance::Light) => {
                include_bytes!("../icons/icon-live.png")
            }
            (Self::Live | Self::Copilot, TrayAppearance::Dark) => {
                include_bytes!("../icons/icon-live-dark.png")
            }
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            Self::Idle => "Minutes",
            Self::Recording => "Minutes — Recording...",
            Self::Live => "Minutes — Live Transcribing...",
            Self::Dictation => "Minutes — Dictating...",
            Self::Copilot => "Minutes — Coach Listening...",
            Self::Voice => "Minutes — Voice Session...",
        }
    }

    fn stop_label(self) -> &'static str {
        match self {
            // Idle reuses the construction-time label at main.rs ~1535 so
            // the menu reads "Stop Recording" by default before any session.
            Self::Idle | Self::Recording => "Stop Recording",
            Self::Live => "Stop Live Transcript",
            Self::Dictation => "Stop Dictation",
            Self::Copilot => "Stop Coach",
            Self::Voice => "Close Voice",
        }
    }

    fn palette_source(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Recording => "recording",
            Self::Live => "live-transcript",
            Self::Dictation => "dictation",
            Self::Copilot => "copilot",
            Self::Voice => "voice",
        }
    }
}

/// Snapshot of the lifecycle flags used to derive `TrayActivity`. Capturing
/// once per sync keeps derivation deterministic if a flag flips between
/// reads, and makes the derivation testable as a pure function.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TrayStateSnapshot {
    pub recording: bool,
    pub live: bool,
    pub dictation: bool,
    pub copilot: bool,
    pub voice: bool,
}

/// Derive the tray activity from a state snapshot. Pure function; tested in
/// the module's `#[cfg(test)]` block. Priority is Recording > Live >
/// Dictation > Copilot > Idle so an external CLI recording (surfaced through
/// `recording_active` PID check) keeps the tray rendering as recording even
/// if an in-app dictation flag is somehow also set. Copilot comes after every
/// capture mode because it can coexist with them and never owns capture.
pub fn derive_tray_activity(snapshot: TrayStateSnapshot) -> TrayActivity {
    if snapshot.recording {
        TrayActivity::Recording
    } else if snapshot.live {
        TrayActivity::Live
    } else if snapshot.dictation {
        TrayActivity::Dictation
    } else if snapshot.voice {
        // Above Copilot: voice owns the microphone for a live conversation,
        // so it is the more specific thing to report when both are somehow on.
        TrayActivity::Voice
    } else if snapshot.copilot {
        TrayActivity::Copilot
    } else {
        TrayActivity::Idle
    }
}

fn snapshot_tray_state(app: &tauri::AppHandle) -> TrayStateSnapshot {
    match app.try_state::<commands::AppState>() {
        Some(state) => TrayStateSnapshot {
            // Use the PID-aware helper so external/CLI recordings keep the
            // tray showing Recording at app launch (codex plan-review catch).
            recording: commands::recording_active(&state.recording),
            live: state.live_transcript_active.load(Ordering::Relaxed),
            dictation: state.dictation_active.load(Ordering::Relaxed),
            copilot: state.copilot_active.load(Ordering::Relaxed),
            voice: state.voice_active.load(Ordering::Relaxed),
        },
        None => TrayStateSnapshot {
            recording: false,
            live: false,
            dictation: false,
            copilot: false,
            voice: false,
        },
    }
}

/// Apply the tray rendering for `activity` against the last-known menu-bar
/// appearance. `emit_palette_refresh` separates lifecycle transitions
/// (which must wake the palette so its visible command list re-fetches)
/// from appearance-only repaints (which would otherwise spam the palette
/// with no-op refreshes — codex plan-review #4).
fn apply_tray_activity(
    app: &tauri::AppHandle,
    snapshot: TrayStateSnapshot,
    activity: TrayActivity,
    emit_palette_refresh: bool,
) {
    let appearance = current_tray_appearance(app);
    if let Some(tray) = app.tray_by_id("minutes-tray") {
        if let Ok(icon) = tauri::image::Image::from_bytes(activity.icon_bytes(appearance)) {
            // Active-state icons (recording/live/dictation) render with
            // template tinting OFF so their colored dot is visible; idle
            // uses the template so the M adopts the menu-bar tint.
            if activity.is_active() {
                tray.set_icon(Some(icon)).ok();
            } else {
                tray.set_icon_templated(Some(icon)).ok();
            }
        }
        tray.set_tooltip(Some(minutes_core::i18n::tr(activity.tooltip())))
            .ok();
    }

    // Sync tray menu item enabled state with the lifecycle. Tray callback
    // handlers used to do this on their own immediate paths, but any
    // non-tray-initiated recording (main window, hotkey, CLI, call-detect,
    // palette) bypassed those callbacks and left the menu stuck in its
    // construction-time state. Centralizing here fixes #223 (and the
    // dictation follow-on) and removes a class of race between tray
    // callback post-async-work cleanup and external state updates.
    //
    // No-op + warn if the handles aren't registered (programmer error caught
    // at the first recording state transition — quieter than panic, louder
    // than silent regression).
    match app.try_state::<TrayMenuHandles>() {
        Some(handles) => {
            handles
                .record
                .set_enabled(!activity.blocks_capture_controls())
                .ok();
            handles
                .quick_thought
                .set_enabled(!activity.blocks_capture_controls())
                .ok();
            handles
                .paste_last_dictation
                .set_enabled(!activity.is_active())
                .ok();
            handles
                .reprocess_last_dictation
                .set_enabled(!activity.is_active())
                .ok();
            handles.stop.set_enabled(activity.is_active()).ok();
            handles
                .stop
                .set_text(minutes_core::i18n::tr(activity.stop_label()))
                .ok();
            handles
                .coach
                .set_text(minutes_core::i18n::tr(if snapshot.copilot {
                    "Coach ✓"
                } else {
                    "Coach"
                }))
                .ok();
            #[cfg(feature = "voice-live")]
            handles
                .voice
                .set_text(minutes_core::i18n::tr(if snapshot.voice {
                    "Voice ✓"
                } else {
                    "Voice"
                }))
                .ok();
        }
        None => {
            tracing::warn!(
                "TrayMenuHandles not registered; tray record/stop menu items will not \
                 reflect recording state changes from non-tray sources"
            );
        }
    }

    if emit_palette_refresh {
        // Notify the palette overlay that lifecycle state changed so it
        // can re-fetch its visible command list. The source string lets
        // the palette distinguish recording / live / dictation transitions.
        let _ = app.emit(
            "palette:refresh",
            serde_json::json!({
                "source": activity.palette_source(),
                "active": activity.is_active(),
            }),
        );
    }
}

/// Re-applies localized strings to the native tray after a UI language switch
/// (invoked by `cmd_set_ui_language`).
///
/// `minutes_core::i18n::set_locale` has already been called. `apply_tray_activity`
/// refreshes the dynamic bits (tooltip + Stop label), and this then relabels the
/// static tray items in place via `tr()` so the whole tray switches language
/// without an app restart. The `✓`-bearing items derive their variant from
/// current state (mic mute is global; screen-share reads config — a rare
/// language switch may briefly show a stale checkmark that self-corrects on the
/// next toggle or launch).
pub fn rebuild_localized_shell(app: &tauri::AppHandle) {
    use minutes_core::i18n::tr;

    let snapshot = snapshot_tray_state(app);
    let activity = derive_tray_activity(snapshot);
    apply_tray_activity(app, snapshot, activity, false);

    if let Some(h) = app.try_state::<TrayMenuHandles>() {
        h.open.set_text(tr("Open Minutes")).ok();
        h.record.set_text(tr("Start Recording")).ok();
        h.quick_thought.set_text(tr("Quick Thought")).ok();
        h.sensitive.set_text(tr("Sensitive Meeting")).ok();
        h.coach
            .set_text(tr(if snapshot.copilot {
                "Coach ✓"
            } else {
                "Coach"
            }))
            .ok();
        #[cfg(feature = "voice-live")]
        h.voice
            .set_text(tr(if snapshot.voice { "Voice ✓" } else { "Voice" }))
            .ok();
        h.mic_mute
            .set_text(tr(if minutes_core::streaming::is_mic_muted() {
                "Mute My Mic (Recording Only) ✓"
            } else {
                "Mute My Mic (Recording Only)"
            }))
            .ok();
        h.note.set_text(tr("Add Note...")).ok();
        h.copy_last_dictation
            .set_text(tr("Copy Last Dictation"))
            .ok();
        h.paste_last_dictation
            .set_text(tr("Paste Last Dictation"))
            .ok();
        h.reprocess_last_dictation
            .set_text(tr("Reprocess Last Dictation"))
            .ok();
        h.assistant.set_text(tr("Recall")).ok();
        h.list.set_text(tr("Open Meetings Folder")).ok();
        h.paste_summary.set_text(tr("Copy Latest Summary")).ok();
        h.paste_transcript
            .set_text(tr("Copy Latest Transcript"))
            .ok();
        let hidden = minutes_core::config::Config::load()
            .privacy
            .hide_from_screen_share;
        h.screen_share
            .set_text(tr(if hidden {
                "Hide from Screen Share ✓"
            } else {
                "Hide from Screen Share"
            }))
            .ok();
        h.check_update.set_text(tr("Check for Updates")).ok();
        h.quit.set_text(tr("Quit Minutes")).ok();
        // Note: the Stop item's label is dynamic and already set by
        // `apply_tray_activity` above, so it is intentionally not touched here.
    }
}

/// Re-sync the tray (icon, tooltip, menu enabled/labels, palette refresh)
/// from the current AppState lifecycle flags. Callers must mutate
/// recording / live / dictation flags BEFORE invoking this — the function
/// reads, it does not write.
pub fn sync_tray_state(app: &tauri::AppHandle) {
    let snapshot = snapshot_tray_state(app);
    let activity = derive_tray_activity(snapshot);
    apply_tray_activity(app, snapshot, activity, true);
}

/// Re-paint the tray for an appearance change (system Light/Dark toggle)
/// without re-emitting `palette:refresh`. The lifecycle activity is
/// unchanged; only the icon variant differs. Called from the
/// `WindowEvent::ThemeChanged` listener.
pub fn sync_tray_appearance(app: &tauri::AppHandle) {
    let snapshot = snapshot_tray_state(app);
    let activity = derive_tray_activity(snapshot);
    apply_tray_activity(app, snapshot, activity, false);
}

// ── Auto-updater ────────────────────────────────────────────

async fn check_for_update(app: &tauri::AppHandle, manual: bool) {
    use tauri_plugin_updater::UpdaterExt;

    let updater = match app.updater() {
        Ok(u) => u,
        Err(e) => {
            eprintln!("[updater] init failed (non-fatal): {}", e);
            if manual {
                commands::show_user_notification(
                    app,
                    "Updates",
                    &format!("Could not initialize the updater: {}", e),
                );
            }
            return;
        }
    };

    let update = match updater.check().await {
        Ok(Some(u)) => u,
        Ok(None) => {
            if manual {
                commands::show_user_notification(app, "Updates", "Minutes is up to date.");
            }
            return;
        }
        Err(e) => {
            eprintln!("[updater] check failed (non-fatal): {}", e);
            if manual {
                commands::show_user_notification(
                    app,
                    "Updates",
                    &format!("Could not check for updates: {}", e),
                );
            }
            return;
        }
    };

    let version = update.version.clone();
    let body = update.body.clone().unwrap_or_default();
    let download_bytes = commands::fetch_update_download_size(&update.download_url).await;
    eprintln!(
        "[updater] v{} available (check only, no download yet)",
        version
    );

    // Store pending update info in AppState
    if let Some(state) = app.try_state::<commands::AppState>() {
        if let Ok(mut pending) = state.pending_update.lock() {
            *pending = Some(commands::PendingUpdate {
                version: version.clone(),
                body: body.clone(),
                download_bytes,
            });
        }

        // Defer notification if any session activity is in progress.
        // The pending_update is stored either way, so it will be surfaced
        // by the 30s deferred poll once the session ends.
        if state.recording.load(Ordering::Relaxed)
            || state.starting.load(Ordering::Relaxed)
            || state.processing.load(Ordering::Relaxed)
            || state.live_transcript_active.load(Ordering::Relaxed)
            || state.dictation_active.load(Ordering::Relaxed)
        {
            eprintln!("[updater] deferring notification (session active)");
            if manual {
                commands::show_user_notification(
                    app,
                    "Update available",
                    &format!(
                        "Minutes {} is ready. Finish the current session and the update banner will appear.",
                        version
                    ),
                );
            }
            return;
        }
    }

    if manual {
        show_main_window(app);
    }
    notify_update_available(app, &version, &body, download_bytes);
}

fn build_app_menu(app: &tauri::AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    // Labels + submenu titles go through `tr()` (the process locale is set at
    // the start of `main()`). This menu is cross-platform: the `app_menu`
    // submenu is macOS-only, but File/Edit/View/Window/Help build everywhere.
    use minutes_core::i18n::tr;
    #[cfg(target_os = "macos")]
    let app_menu = {
        let about_item = MenuItem::with_id(
            app,
            "app-show-about",
            tr("About Minutes"),
            true,
            None::<&str>,
        )?;
        let whats_new_item = MenuItem::with_id(
            app,
            "app-show-whats-new",
            tr("What’s New…"),
            true,
            None::<&str>,
        )?;
        let settings_item = MenuItem::with_id(
            app,
            "app-open-settings",
            tr("Settings…"),
            true,
            Some("Cmd+,"),
        )?;
        let check_updates_item = MenuItem::with_id(
            app,
            "app-check-for-updates",
            tr("Check for Updates…"),
            true,
            None::<&str>,
        )?;
        let quit_item =
            MenuItem::with_id(app, "app-quit", tr("Quit Minutes"), true, Some("Cmd+Q"))?;

        SubmenuBuilder::new(app, &app.package_info().name)
            .item(&about_item)
            .item(&whats_new_item)
            .item(&settings_item)
            .item(&check_updates_item)
            .separator()
            .services()
            .separator()
            .hide()
            .hide_others()
            .show_all()
            .separator()
            .item(&quit_item)
            .build()?
    };

    let file_menu = {
        let open_item =
            MenuItem::with_id(app, "app-open-main", tr("Open Minutes"), true, None::<&str>)?;
        let note_item = MenuItem::with_id(
            app,
            "app-add-note",
            tr("Add Note…"),
            true,
            // `CmdOrCtrl`, not `Cmd`: this File menu also builds on Windows
            // and Linux, where a bare `Cmd` modifier makes menu construction
            // fail and the app exits at startup (#1322).
            Some("CmdOrCtrl+Shift+N"),
        )?;
        let close_item = MenuItem::with_id(
            app,
            "app-close-context",
            tr("Close"),
            true,
            Some("CmdOrCtrl+W"),
        )?;
        let list_item = MenuItem::with_id(
            app,
            "app-open-meetings-folder",
            tr("Open Meetings Folder"),
            true,
            None::<&str>,
        )?;

        #[cfg(target_os = "macos")]
        {
            SubmenuBuilder::new(app, tr("File"))
                .item(&open_item)
                .separator()
                .item(&note_item)
                .item(&list_item)
                .separator()
                .item(&close_item)
                .build()?
        }

        #[cfg(not(target_os = "macos"))]
        {
            let quit_item =
                MenuItem::with_id(app, "app-quit", tr("Quit Minutes"), true, None::<&str>)?;

            SubmenuBuilder::new(app, tr("File"))
                .item(&open_item)
                .separator()
                .item(&note_item)
                .item(&list_item)
                .separator()
                .item(&close_item)
                .item(&quit_item)
                .build()?
        }
    };

    let edit_menu = SubmenuBuilder::new(app, tr("Edit"))
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;

    #[cfg(target_os = "macos")]
    let view_menu = SubmenuBuilder::new(app, tr("View")).fullscreen().build()?;

    let window_menu = {
        let close_item = MenuItem::with_id(
            app,
            "app-close-window",
            tr("Close Window"),
            true,
            None::<&str>,
        )?;
        let bring_all_to_front = MenuItem::with_id(
            app,
            "window-bring-all-to-front",
            tr("Bring All to Front"),
            true,
            None::<&str>,
        )?;

        SubmenuBuilder::new(app, tr("Window"))
            .minimize()
            .maximize()
            .separator()
            .item(&bring_all_to_front)
            .item(&close_item)
            .build()?
    };

    let help_menu = {
        let website_item = MenuItem::with_id(
            app,
            "help-open-website",
            tr("Minutes Website"),
            true,
            None::<&str>,
        )?;
        let changelog_item = MenuItem::with_id(
            app,
            "help-open-changelog",
            tr("Release Notes"),
            true,
            None::<&str>,
        )?;
        let discussions_item = MenuItem::with_id(
            app,
            "help-open-discussions",
            tr("Get Help / Discussions"),
            true,
            None::<&str>,
        )?;

        SubmenuBuilder::new(app, tr("Help"))
            .item(&website_item)
            .item(&changelog_item)
            .item(&discussions_item)
            .build()?
    };

    Menu::with_items(
        app,
        &[
            #[cfg(target_os = "macos")]
            &app_menu,
            &file_menu,
            &edit_menu,
            #[cfg(target_os = "macos")]
            &view_menu,
            &window_menu,
            &help_menu,
        ],
    )
}

fn notify_update_available(
    app: &tauri::AppHandle,
    version: &str,
    body: &str,
    download_bytes: Option<u64>,
) {
    let _ = app.emit(
        "update-ready",
        serde_json::json!({
            "version": version,
            "body": body,
            "downloadBytes": download_bytes,
        }),
    );
}

// ── Calendar items in tray menu ──────────────────────────────

const CALENDAR_REFRESH_SECS: u64 = 60;
const MEETING_NOTIFY_MINUTES: i64 = 3; // Show prompt this many minutes before

struct CalendarMenuState {
    items: Vec<MenuItem<tauri::Wry>>,
    separator: Option<MenuItem<tauri::Wry>>,
    /// Occurrences (title + start) we've already sent a notification for
    /// (prevents repeat alerts without silencing a later same-title event).
    notified: std::collections::HashSet<String>,
    /// The events behind the menu's `cal-ev-{index}` items.
    events: Vec<minutes_core::calendar::CalendarEvent>,
}

fn calendar_notify_key(event: &minutes_core::calendar::CalendarEvent) -> String {
    let id = event.uid.as_deref().unwrap_or(&event.title);
    format!("{}\u{1f}{}", id, event.start)
}

/// Show a floating overlay prompt for an upcoming meeting.
/// The overlay has "Join & Record" (if URL) or "Record" + "Dismiss" buttons.
fn show_meeting_prompt(app: &tauri::AppHandle, event: &minutes_core::calendar::CalendarEvent) {
    // Don't show if already recording
    if let Some(state) = app.try_state::<commands::AppState>() {
        if state.recording.load(Ordering::Relaxed) {
            return;
        }
    }

    // Close any existing prompt window
    if let Some(win) = app.get_webview_window("meeting-prompt") {
        win.destroy().ok();
    }

    // Stage the payload keyed by a monotonic token. The overlay reads its
    // token from the URL query string and calls `cmd_get_meeting_prompt` to
    // drain exactly its own entry. Keying avoids a race where back-to-back
    // `show_meeting_prompt` calls (two meetings firing in the same
    // `refresh_calendar_items` tick) would let the first overlay's still-in-
    // flight JS consume the second's payload.
    //
    // Why a query string, not a fragment: the previous fragment-based
    // approach tripped over Tauri's URL normalizer double-encoding percent
    // sequences (space → `%20` → `%2520`), so titles with spaces rendered as
    // `X1%20payout`. A bare u64 token has no characters that need encoding.
    static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);
    let token = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);

    let Some(state) = app.try_state::<commands::AppState>() else {
        eprintln!("[calendar] AppState missing; skipping meeting prompt");
        return;
    };
    match state.pending_meeting_prompts.lock() {
        Ok(mut map) => {
            // Cap the map to bound memory if some overlay's JS never
            // consumes (e.g. window build failed below, or webview crashed
            // before invoke). Evict lowest token IDs first — they're oldest.
            const MAX_PENDING: usize = 16;
            while map.len() >= MAX_PENDING {
                if let Some(&oldest) = map.keys().min() {
                    map.remove(&oldest);
                } else {
                    break;
                }
            }
            map.insert(
                token,
                commands::MeetingPromptData {
                    title: event.title.clone(),
                    minutes_until: event.minutes_until,
                    url: event.url.clone().filter(|u| !u.is_empty()),
                },
            );
        }
        Err(e) => {
            eprintln!(
                "[calendar] pending_meeting_prompts mutex poisoned, skipping stage: {}",
                e
            );
            return;
        }
    }

    // Position: top-right of main screen, below menu bar
    let (pos_x, pos_y) = get_top_right_position(380.0, 240.0);

    let url = format!("meeting-prompt.html?t={}", token);
    match WebviewWindowBuilder::new(app, "meeting-prompt", WebviewUrl::App(url.into()))
        .title(minutes_core::i18n::tr("Upcoming Meeting"))
        .inner_size(380.0, 240.0)
        .position(pos_x, pos_y)
        .resizable(false)
        .decorations(false)
        .content_protected(Config::load().privacy.hide_from_screen_share)
        .always_on_top(true)
        .focused(true)
        .skip_taskbar(true)
        .build()
    {
        Ok(_) => eprintln!("[calendar] meeting prompt shown for: {}", event.title),
        Err(e) => {
            eprintln!("[calendar] failed to show meeting prompt: {}", e);
            // Window never opened, so no JS will consume the entry. Drop it
            // now rather than waiting for the MAX_PENDING eviction.
            if let Ok(mut map) = state.pending_meeting_prompts.lock() {
                map.remove(&token);
            }
        }
    }
}

/// Calculate position for top-right placement, 16px from screen edge.
fn get_top_right_position(width: f64, height: f64) -> (f64, f64) {
    let _ = height;
    // Default to a reasonable position; Tauri doesn't expose screen size easily
    // from a non-window context, so we use a heuristic for common displays.
    // The window will be placed at x=screen_width - window_width - 16, y=38 (below menu bar).
    // For a 1440px-wide MacBook display at 2x: logical width ~1440
    // For a 1920px-wide external: logical width ~1920
    // We'll use 1440 as a safe default — the window stays visible on any Mac screen.
    let screen_width = 1440.0;
    let x = screen_width - width - 16.0;
    let y = 38.0; // Below the macOS menu bar
    (x, y)
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn minutes_request_calendar_access() -> bool;
}

#[tauri::command]
fn cmd_manage_calendar_access(app: tauri::AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if !minutes_core::config::Config::load().calendar.enabled {
            return Err("Calendar integration is disabled.".into());
        }
        app.run_on_main_thread(|| {
            // Safety: the Swift bridge runs only on the app's main thread.
            if !unsafe { minutes_request_calendar_access() } {
                let _ = minutes_core::spawn_reaped(std::process::Command::new("open").arg(
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_Calendars",
                ));
            }
        })
        .map_err(|error| error.to_string())
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        Err("Calendar access is available only on macOS.".into())
    }
}

/// Rebuilds the calendar block. Returns how long the calendar query took, the
/// signal for the caller's back-off (menu edits wait on the main thread and
/// would otherwise read as a hung Calendar).
fn refresh_calendar_items(
    app: &tauri::AppHandle,
    menu: &Menu<tauri::Wry>,
    state: &std::sync::Mutex<CalendarMenuState>,
) -> std::time::Duration {
    // Query the schedule: rest of today and tomorrow, plus anything that
    // started earlier and is still running.
    let query_started = std::time::Instant::now();
    let now = chrono::Local::now();
    let all_events = minutes_core::calendar::schedule_events(
        tray_schedule::LOOKBACK_MINUTES,
        tray_schedule::lookahead_minutes(now),
    );
    let query_time = query_started.elapsed();
    let mut state = match state.lock() {
        Ok(s) => s,
        Err(_) => return query_time,
    };

    // Remove old items from menu
    for item in state.items.drain(..) {
        menu.remove(&item).ok();
    }
    if let Some(sep) = state.separator.take() {
        menu.remove(&sep).ok();
    }

    // When reads are blocked (Add-Only/denied), an empty menu is a lie:
    // say so, with a clickable line that opens the Calendars privacy pane
    // (#300).
    if all_events.is_empty() && !minutes_core::calendar::calendar_access_status().can_read() {
        if let Ok(item) = MenuItem::with_id(
            app,
            "calendar-access-warning",
            "Calendar access limited — reminders off (click to fix)",
            true,
            None::<&str>,
        ) {
            if menu.append(&item).is_ok() {
                state.items.push(item);
            }
        }
    }
    eprintln!("[calendar] queried {} schedule events", all_events.len());
    // Show meeting prompt overlay for meetings starting in ≤ MEETING_NOTIFY_MINUTES (once per event)
    for e in &all_events {
        let key = calendar_notify_key(e);
        if e.minutes_until >= 0
            && e.minutes_until <= MEETING_NOTIFY_MINUTES
            && !state.notified.contains(&key)
        {
            show_meeting_prompt(app, e);
            state.notified.insert(key);
            eprintln!(
                "[calendar] prompted: {} (in {} min)",
                e.title, e.minutes_until
            );
        }
    }

    // Clean up old notifications (events that have passed)
    state.notified.retain(|key| {
        all_events
            .iter()
            .any(|e| &calendar_notify_key(e) == key && e.minutes_until >= -5)
    });

    // Insert at position 2 (after "Open Minutes" + first separator)
    let rows = tray_schedule::rows(&all_events, now);
    for (position, row) in rows.iter().enumerate() {
        let item = match row {
            tray_schedule::Row::Header(text) => {
                MenuItem::with_id(app, format!("cal-h-{position}"), text, false, None::<&str>)
            }
            tray_schedule::Row::Event { label, index } => {
                MenuItem::with_id(app, format!("cal-ev-{index}"), label, true, None::<&str>)
            }
        };
        if let Ok(item) = item {
            if menu.insert(&item, 2 + state.items.len()).is_ok() {
                state.items.push(item);
            }
        }
    }
    state.events = all_events;

    // Separator after calendar items
    if !rows.is_empty() && !state.items.is_empty() {
        if let Ok(sep) = MenuItem::with_id(app, "cal-sep", "──────────", false, None::<&str>)
        {
            if menu.insert(&sep, 2 + state.items.len()).is_ok() {
                state.separator = Some(sep);
            }
        }
    }
    query_time
}

fn should_refresh_meetings_for_paths(paths: &[std::path::PathBuf]) -> bool {
    paths.iter().any(|path| {
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.eq_ignore_ascii_case("md"))
            .unwrap_or(false)
    })
}

/// Reads/atime-only touches never change what the meetings list shows, but
/// desktop search indexers (Tracker on GNOME, Baloo on KDE) commonly `stat`
/// or touch atime on files under a watched, recursive home-dir tree like
/// `~/meetings`. On Linux those show up as their own inotify events
/// (`Access`, `Modify(Metadata(AccessTime))`) distinct from a real write, so
/// filter them out here instead of treating every touch as a reason to
/// rebuild the list.
fn is_content_change(kind: &notify::EventKind) -> bool {
    use notify::event::ModifyKind;
    !matches!(
        kind,
        notify::EventKind::Access(_) | notify::EventKind::Modify(ModifyKind::Metadata(_))
    )
}

fn bind_meetings_refresh_watcher(
    watcher: &mut RecommendedWatcher,
    output_dir: &std::path::Path,
) -> Result<(), notify::Error> {
    std::fs::create_dir_all(output_dir)
        .map_err(|error| notify::Error::generic(&error.to_string()))?;
    watcher.watch(output_dir, RecursiveMode::Recursive)
}

fn spawn_meetings_refresh_watcher(app: &tauri::AppHandle, output_dir: std::path::PathBuf) {
    let app_handle = app.clone();
    std::thread::spawn(move || {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher: RecommendedWatcher = match notify::recommended_watcher(move |result| {
            let _ = tx.send(result);
        }) {
            Ok(watcher) => watcher,
            Err(error) => {
                eprintln!("[meetings-watcher] failed to create watcher: {}", error);
                return;
            }
        };

        let mut watched_output_dir = output_dir;

        if let Err(error) = bind_meetings_refresh_watcher(&mut watcher, &watched_output_dir) {
            eprintln!(
                "[meetings-watcher] failed to watch {}: {}",
                watched_output_dir.display(),
                error
            );
            return;
        }

        loop {
            let configured_output_dir = Config::load().output_dir;
            if configured_output_dir != watched_output_dir {
                if let Err(error) = watcher.unwatch(&watched_output_dir) {
                    eprintln!(
                        "[meetings-watcher] failed to unwatch {}: {}",
                        watched_output_dir.display(),
                        error
                    );
                }
                if let Err(error) =
                    bind_meetings_refresh_watcher(&mut watcher, &configured_output_dir)
                {
                    eprintln!(
                        "[meetings-watcher] failed to rebind {}: {}",
                        configured_output_dir.display(),
                        error
                    );
                } else {
                    watched_output_dir = configured_output_dir;
                    let _ = app_handle.emit("artifacts:changed", ());
                }
            }

            let event = match rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(event) => event,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            };

            let hit = matches!(
                &event,
                Ok(event) if is_content_change(&event.kind) && should_refresh_meetings_for_paths(&event.paths)
            );
            if let Err(error) = &event {
                eprintln!("[meetings-watcher] watch error: {}", error);
            }
            if !hit {
                continue;
            }

            // Coalesce a burst of raw fs events into a single emit. On Linux,
            // inotify delivers one event per syscall (write/chmod/rename/
            // close-write) instead of the batched events FSEvents gives us on
            // macOS, so a single logical save can fire this arm many times in
            // a row. Each emit drives a full list rebuild in the UI, so
            // without this drain the list visibly flashes once per raw event
            // instead of once per save.
            while let Ok(Ok(_event)) = rx.recv_timeout(std::time::Duration::from_millis(250)) {
                // drained, ignored
            }
            let _ = app_handle.emit("artifacts:changed", ());
        }
    });
}

fn main() {
    if let Some(code) = recall_tabs::maybe_run_hook() {
        std::process::exit(code);
    }
    if let Some(code) = minutes_core::graph_worker::maybe_run_policy_projection_worker() {
        std::process::exit(code);
    }
    // Must stay ahead of any window or tray setup. The decode worker's
    // allow-list names this binary, so it has to honour the marker: an install
    // with no adjacent CLI sidecar (Windows desktop ships none) would otherwise
    // launch a second full desktop instance as its "decode child", emit no PCM,
    // and block the import until the wall-clock deadline.
    if let Some(code) = minutes_core::audio_decode_worker::maybe_run_audio_decode_worker() {
        std::process::exit(code);
    }
    if let Some(code) = minutes_core::transcribe_worker::maybe_run_transcribe_worker() {
        std::process::exit(code);
    }
    // Tauri runs its event loop on the thread that calls `run`: this one.
    let _ = EVENT_LOOP_THREAD.set(std::thread::current().id());
    let app_context: tauri::Context<tauri::Wry> = tauri::generate_context!();
    minutes_core::assistant_workspace::AssistantWorkspace::configure_desktop(
        &app_context.config().identifier,
    );
    #[cfg(target_os = "macos")]
    if std::env::args_os().any(|arg| arg == "--capture-recovery-test-root") {
        // LaunchServices can supply arguments, but not a per-launch environment.
        // Install the isolated Dev acceptance environment before starting threads.
        if let Err(error) = capture_recovery_qa::configure(&app_context.config().identifier) {
            eprintln!("Capture recovery acceptance setup refused: {error}");
            std::process::exit(64);
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(sidecar) = std::env::current_exe()
        .ok()
        .and_then(|executable| {
            executable.parent().and_then(|macos| {
                macos.parent().map(|contents| {
                    contents
                        .join("XPCServices")
                        .join("com.useminutes.graph-worker.xpc")
                })
            })
        })
        .filter(|candidate| candidate.is_dir())
    {
        let _ = minutes_core::graph_worker::install_policy_projection_worker_executable(sidecar);
    }
    #[cfg(target_os = "macos")]
    if let Some(service) = std::env::current_exe()
        .ok()
        .and_then(|executable| {
            executable.parent().and_then(|macos| {
                macos.parent().map(|contents| {
                    contents
                        .join("XPCServices")
                        .join("com.useminutes.apple-speech-worker.xpc")
                })
            })
        })
        .filter(|candidate| candidate.is_dir())
    {
        let _ = minutes_core::apple_speech_worker::install_apple_speech_worker_service(service);
    }
    #[cfg(target_os = "macos")]
    if let Some(code) = maybe_run_apple_speech_transport_acceptance() {
        std::process::exit(code);
    }
    #[cfg(target_os = "macos")]
    if let Some(code) = maybe_run_apple_speech_runtime_acceptance() {
        std::process::exit(code);
    }
    // Route whisper.cpp + ggml C-level logs through Rust `tracing` so they
    // do not leak to raw stderr. The Tauri menu-bar app records audio in
    // process and runs the same VAD path the CLI does, so the
    // `whisper_vad_detect_speech` flood happens here too without this hook
    // (issue #163). Install BEFORE the early-exit checks below: the
    // process-queue worker (`maybe_run_process_queue_worker`) reaches
    // `pipeline::transcribe_to_artifact` and spins up whisper contexts of
    // its own, so the worker subprocess needs the same routing or it
    // floods stderr while a recording is processing. The Tauri app
    // currently has no `tracing_subscriber` installed; tracing events
    // with no subscriber are dropped, which is the silencing behavior we
    // want for the chatty C INFO logs. If a future change wires a
    // subscriber into this process, set `whisper_rs=warn` and `ggml=warn`
    // in the filter or the flood returns.
    minutes_core::install_whisper_logging_hooks();

    // Resolve the UI language once at startup so native shell strings (tray,
    // menus, notifications) built during setup render in the configured locale.
    // The frontend reconciles separately via `cmd_get_ui_language`.
    minutes_core::i18n::set_locale_from_str(&minutes_core::config::Config::load().ui.language);

    #[cfg(target_os = "macos")]
    if let Some(code) = maybe_run_hotkey_diagnostic() {
        std::process::exit(code);
    }

    if let Some(code) = maybe_run_process_queue_worker() {
        // Worker subprocess exit: skip C++ static teardown on macOS.
        //
        // Letting `main` return (or calling `std::process::exit`) runs
        // `atexit` handlers and C++ static destructors via
        // `__cxa_finalize_ranges`. whisper.cpp / ggml / parakeet helpers
        // register global C++ state whose destructors can call `abort()`
        // on partially-initialized contexts (issue #229: a transcription
        // spawn failure left a context in a bad state, then the normal
        // exit path crashed the worker via SIGABRT inside
        // `__cxa_finalize_ranges`). `_exit` skips that teardown
        // entirely; we drain the sidecar manager explicitly above and
        // rely on the OS to reclaim the rest.
        minutes_core::parakeet_sidecar::shutdown_global_parakeet_sidecar();
        exit_process_without_destructors(code);
    }

    // Load with first-run and upgrade migrations so palette defaults
    // stay enabled across upgrades and fresh installs.
    let mut startup_config_snapshot = minutes_core::config::Config::load_with_migrations();
    // Apply the same directory/privacy bootstrap the CLI uses before the
    // desktop app creates logs, scratch audio, or other runtime state.
    if let Err(e) = startup_config_snapshot.ensure_dirs() {
        tracing::warn!(
            "failed to ensure Minutes directories on desktop startup: {}",
            e
        );
    }
    // Auto-heal a stale `recording.device` pin: when the configured
    // input device (USB mixer, Bluetooth headset, virtual loopback) is
    // unplugged before launch, clear it and fall back to the system
    // default. Historically this caused a deterministic crash on
    // record start because the missing-device error reached call sites
    // that aborted the process.
    if minutes_core::capture::auto_heal_missing_recording_device(&mut startup_config_snapshot) {
        if let Err(e) = startup_config_snapshot.save() {
            tracing::warn!(
                "failed to persist auto-healed recording.device clear: {}",
                e
            );
        }
    }
    let _ = secret_store::hydrate_openai_compatible_api_key_env();
    match secret_store::voice_api_key_env(&startup_config_snapshot) {
        Ok(env_var) => {
            let _ = secret_store::hydrate_voice_api_key_env(&env_var);
        }
        // Never fatal at startup: voice is optional and every other feature has
        // to keep working with a bad [voice_live] api_key_env.
        Err(message) => tracing::warn!("voice key not hydrated: {}", message),
    }
    let recording = Arc::new(AtomicBool::new(false));
    let starting = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let processing = Arc::new(AtomicBool::new(false));
    let processing_stage = Arc::new(Mutex::new(None));
    let latest_output = Arc::new(Mutex::new(None));
    let activation_progress = commands::load_activation_progress(&startup_config_snapshot);
    let completion_notifications_enabled = Arc::new(AtomicBool::new(
        startup_config_snapshot.notifications.completion_enabled,
    ));
    let global_hotkey_enabled = Arc::new(AtomicBool::new(
        startup_config_snapshot.global_hotkey.shortcut_enabled,
    ));
    let global_hotkey_shortcut = Arc::new(Mutex::new(
        startup_config_snapshot.global_hotkey.shortcut.clone(),
    ));
    let dictation_shortcut_enabled = Arc::new(AtomicBool::new(false));
    let dictation_shortcut = Arc::new(Mutex::new(
        startup_config_snapshot.dictation.shortcut.clone(),
    ));
    let hotkey_runtime = Arc::new(Mutex::new(commands::HotkeyRuntime::default()));
    let discard_short_hotkey_capture = Arc::new(AtomicBool::new(false));
    let dictation_active = Arc::new(AtomicBool::new(false));
    let dictation_stop_flag = Arc::new(AtomicBool::new(false));
    let dictation_cancel_flag = Arc::new(AtomicBool::new(false));
    let dictation_capture_style = Arc::new(Mutex::new(None));
    let dictation_release_started_at = Arc::new(Mutex::new(None));
    let live_transcript_active = Arc::new(AtomicBool::new(false));
    let live_transcript_stop_flag = Arc::new(AtomicBool::new(false));
    let copilot_active = Arc::new(AtomicBool::new(false));
    let copilot_stop_flag = Arc::new(AtomicBool::new(false));
    let copilot_paused = Arc::new(AtomicBool::new(false));
    let copilot_critical_notifications_enabled = Arc::new(AtomicBool::new(
        startup_config_snapshot
            .notifications
            .copilot_critical_enabled,
    ));
    let copilot_hud = Arc::new(Mutex::new(commands::CopilotHudSnapshot::off(
        startup_config_snapshot
            .notifications
            .copilot_critical_enabled,
    )));
    let screen_share_hidden = Arc::new(AtomicBool::new(
        startup_config_snapshot.privacy.hide_from_screen_share,
    ));
    let palette_shortcut_enabled = Arc::new(AtomicBool::new(false));
    let palette_shortcut = Arc::new(Mutex::new(startup_config_snapshot.palette.shortcut.clone()));
    let palette_lifecycle = Arc::new(Mutex::new(commands::PaletteLifecycle::default()));
    let palette_reopen_pending = Arc::new(AtomicBool::new(false));
    let recording_clone = recording.clone();
    let recording_for_detector = recording.clone();
    let processing_clone = processing.clone();
    let stop_clone = stop_flag.clone();
    let recording_started_by_call_detect = Arc::new(AtomicBool::new(false));
    let call_end_countdown_cancel = Arc::new(AtomicBool::new(false));
    let call_end_countdown_active = Arc::new(AtomicBool::new(false));
    let call_end_countdown_terminal_state = Arc::new(AtomicU8::new(
        commands::CallEndCountdownTerminalState::None as u8,
    ));
    let started_by_call_detect_for_detector = recording_started_by_call_detect.clone();
    let countdown_cancel_for_detector = call_end_countdown_cancel.clone();
    let countdown_active_for_detector = call_end_countdown_active.clone();
    let countdown_terminal_state_for_detector = call_end_countdown_terminal_state.clone();
    let stop_for_detector = stop_flag.clone();

    let initial_customization = minutes_core::customize::load();

    tauri::Builder::default()
        .menu(build_app_menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "app-show-about" => {
                show_main_window(app);
                let _ = app.emit("minutes://show-about", ());
            }
            "app-show-whats-new" => {
                show_main_window(app);
                let _ = app.emit("minutes://show-whats-new", ());
            }
            "calendar-access-warning" => {
                let _ = cmd_manage_calendar_access(app.clone());
            }
            "app-open-settings" => {
                show_main_window(app);
                let _ = app.emit("minutes://show-settings", ());
            }
            "app-check-for-updates" => {
                let handle = app.clone();
                tauri::async_runtime::spawn(async move {
                    check_for_update(&handle, true).await;
                });
            }
            "app-open-main" => {
                show_main_window(app);
            }
            "app-add-note" => {
                show_main_window(app);
                show_note_window(app);
            }
            "app-close-context" | "app-close-window" => {
                if let Some(window) = app
                    .webview_windows()
                    .values()
                    .find(|window| window.is_focused().unwrap_or(false))
                {
                    if event.id().as_ref() == "app-close-context" && window.label() == "main" {
                        // The native Cmd/Ctrl+W accelerator runs before DOM keydown.
                        // Recall decides whether to close its tab or hide the main window.
                        let _ = window.emit("minutes://close-context", ());
                    } else {
                        let _ = window.close();
                    }
                }
            }
            "app-open-meetings-folder" => {
                let meetings_dir = minutes_core::config::Config::load().output_dir;
                if let Err(err) = commands::open_target(app, &meetings_dir.display().to_string()) {
                    commands::show_user_notification(app, "Meetings", &err);
                }
            }
            "help-open-website" => {
                if let Err(err) = commands::open_target(app, MINUTES_WEBSITE_URL) {
                    commands::show_user_notification(app, "Minutes Website", &err);
                }
            }
            "help-open-changelog" => {
                if let Err(err) = commands::open_target(app, MINUTES_CHANGELOG_URL) {
                    commands::show_user_notification(app, "Release Notes", &err);
                }
            }
            "help-open-discussions" => {
                if let Err(err) = commands::open_target(app, MINUTES_DISCUSSIONS_URL) {
                    commands::show_user_notification(app, "Discussions", &err);
                }
            }
            "window-bring-all-to-front" => {
                let mut windows: Vec<_> = app.webview_windows().into_values().collect();
                windows
                    .sort_by_key(|window| (window.label() != "main", window.label().to_string()));
                for window in &windows {
                    if window.label() == "main" {
                        continue;
                    }
                    let _ = window.unminimize();
                    let _ = window.show();
                }
                show_main_window(app);
            }
            "app-quit" => {
                request_clean_exit(app, 0);
            }
            _ => {}
        })
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, shortcut, event| {
                    use tauri::Manager;
                    let shortcut_id = shortcut.id();

                    // Try the new unified shortcut manager first.
                    // IMPORTANT: Extract the action under the lock, then execute
                    // AFTER dropping it to avoid deadlock.
                    type UnifiedResult = Option<(
                        shortcut_manager::ShortcutSlot,
                        shortcut_manager::StateMachineAction,
                    )>;
                    let unified_result: UnifiedResult = {
                        if let Some(mgr_state) =
                            app.try_state::<Arc<Mutex<shortcut_manager::ShortcutManager>>>()
                        {
                            if let Ok(mut mgr) = mgr_state.lock() {
                                if let Some(slot) = mgr.find_slot_for_shortcut_id(shortcut_id) {
                                    match event.state() {
                                        tauri_plugin_global_shortcut::ShortcutState::Pressed => {
                                            if slot == shortcut_manager::ShortcutSlot::Dictation {
                                                commands::capture_pending_dictation_target(app);
                                            }
                                            let session_active =
                                                shortcut_manager::is_slot_session_active_fast(
                                                    app, slot,
                                                );
                                            let (_s, action) =
                                                mgr.handle_press(slot, session_active);
                                            Some((slot, action))
                                        }
                                        tauri_plugin_global_shortcut::ShortcutState::Released => {
                                            let session_active =
                                                shortcut_manager::is_slot_session_active_fast(
                                                    app, slot,
                                                );
                                            let (_s, action) =
                                                mgr.handle_release(slot, session_active);
                                            Some((slot, action))
                                        }
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    }; // lock dropped here

                    if let Some((slot, action)) = unified_result {
                        if !matches!(action, shortcut_manager::StateMachineAction::None) {
                            shortcut_manager::execute_action(app, slot, action);
                        }
                        return;
                    }

                    // Fall through to legacy handlers for shortcuts registered by old code
                    let state = app.state::<commands::AppState>();
                    let dictation_shortcut_value = state
                        .dictation_shortcut
                        .lock()
                        .ok()
                        .map(|value| value.clone())
                        .unwrap_or_else(|| commands::default_dictation_shortcut().to_string());
                    let dictation_shortcut_id =
                        <tauri_plugin_global_shortcut::Shortcut as std::str::FromStr>::from_str(
                            dictation_shortcut_value.as_str(),
                        )
                        .ok()
                        .map(|shortcut| shortcut.id());
                    let live_shortcut_value = state
                        .live_shortcut
                        .lock()
                        .ok()
                        .map(|value| value.clone())
                        .unwrap_or_else(|| "CmdOrCtrl+Shift+L".to_string());
                    let live_shortcut_id =
                        <tauri_plugin_global_shortcut::Shortcut as std::str::FromStr>::from_str(
                            live_shortcut_value.as_str(),
                        )
                        .ok()
                        .map(|shortcut| shortcut.id());
                    let palette_shortcut_value = state
                        .palette_shortcut
                        .lock()
                        .ok()
                        .map(|value| value.clone())
                        .unwrap_or_else(|| "CmdOrCtrl+Shift+K".to_string());
                    let palette_shortcut_id =
                        <tauri_plugin_global_shortcut::Shortcut as std::str::FromStr>::from_str(
                            palette_shortcut_value.as_str(),
                        )
                        .ok()
                        .map(|shortcut| shortcut.id());

                    if Some(shortcut_id) == dictation_shortcut_id {
                        commands::handle_dictation_shortcut_event(app, event.state());
                    } else if Some(shortcut_id) == live_shortcut_id {
                        commands::handle_live_shortcut_event(app, event.state());
                    } else if Some(shortcut_id) == palette_shortcut_id {
                        commands::handle_palette_shortcut_event(app, event.state());
                    } else {
                        commands::handle_global_hotkey_event(app, event.state());
                    }
                })
                .build(),
        )
        .plugin(customize_theme::plugin(&initial_customization))
        .manage(customize_theme::ThemeState::new(initial_customization))
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_filename("window-state.json")
                .skip_initial_state("note")
                .skip_initial_state("meeting-prompt")
                .skip_initial_state("dictation-overlay")
                .skip_initial_state("copilot-hud")
                .skip_initial_state(voice_hud::LABEL)
                .build(),
        )
        .manage(voice_hud::VoiceHud::default())
        .manage(meeting_doc_commands::LiveAutopilotState::default())
        .manage(commands::AppState {
            recording: recording.clone(),
            starting: starting.clone(),
            stop_flag: stop_flag.clone(),
            processing: processing.clone(),
            processing_stage: processing_stage.clone(),
            latest_output: latest_output.clone(),
            resummarize_in_flight: Arc::new(Mutex::new(None)),
            activation_progress: activation_progress.clone(),
            call_capture_health: Arc::new(Mutex::new(None)),
            completion_notifications_enabled: completion_notifications_enabled.clone(),
            screen_share_hidden: screen_share_hidden.clone(),
            global_hotkey_enabled: global_hotkey_enabled.clone(),
            global_hotkey_shortcut: global_hotkey_shortcut.clone(),
            dictation_shortcut_enabled: dictation_shortcut_enabled.clone(),
            dictation_shortcut: dictation_shortcut.clone(),
            hotkey_runtime: hotkey_runtime.clone(),
            discard_short_hotkey_capture: discard_short_hotkey_capture.clone(),
            pty_manager: Arc::new(Mutex::new(pty::PtyManager::default())),
            dictation_active: dictation_active.clone(),
            dictation_stop_flag: dictation_stop_flag.clone(),
            dictation_cancel_flag: dictation_cancel_flag.clone(),
            dictation_capture_style: dictation_capture_style.clone(),
            dictation_focus_guard: Arc::new(Mutex::new(None)),
            pending_dictation_target: Arc::new(Mutex::new(None)),
            dictation_release_started_at: dictation_release_started_at.clone(),
            dictation_overlay: Arc::new(Mutex::new(commands::DictationOverlaySnapshot::default())),
            live_transcript_active: live_transcript_active.clone(),
            live_transcript_stop_flag: live_transcript_stop_flag.clone(),
            voice_active: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "voice-live")]
            voice_session: Arc::new(Mutex::new(None)),
            copilot_active: copilot_active.clone(),
            copilot_stop_flag: copilot_stop_flag.clone(),
            copilot_paused: copilot_paused.clone(),
            copilot_hud: copilot_hud.clone(),
            copilot_critical_notifications_enabled: copilot_critical_notifications_enabled.clone(),
            live_shortcut_enabled: {
                let cfg = minutes_core::config::Config::load();
                Arc::new(AtomicBool::new(cfg.live_transcript.shortcut_enabled))
            },
            live_shortcut: {
                let cfg = minutes_core::config::Config::load();
                let s = if cfg.live_transcript.shortcut.is_empty() {
                    "CmdOrCtrl+Shift+L".to_string()
                } else {
                    cfg.live_transcript.shortcut.clone()
                };
                Arc::new(Mutex::new(s))
            },
            pending_update: Arc::new(Mutex::new(None)),
            update_install_running: Arc::new(AtomicBool::new(false)),
            update_install_cancel: Arc::new(AtomicBool::new(false)),
            update_install_state: Arc::new(Mutex::new(commands::UpdateUiState::default())),
            palette_shortcut_enabled: palette_shortcut_enabled.clone(),
            palette_shortcut: palette_shortcut.clone(),
            palette_lifecycle: palette_lifecycle.clone(),
            palette_reopen_pending: palette_reopen_pending.clone(),
            pending_meeting_prompts: Arc::new(Mutex::new(HashMap::new())),
            recording_started_by_call_detect: recording_started_by_call_detect.clone(),
            auto_record_app: Arc::new(Mutex::new(None)),
            call_end_countdown_cancel: call_end_countdown_cancel.clone(),
            call_end_countdown_active: call_end_countdown_active.clone(),
            call_end_countdown_terminal_state: call_end_countdown_terminal_state.clone(),
            recall_chat_history: Arc::new(Mutex::new(Vec::new())),
            recall_chat_turn: Arc::new(Mutex::new(None)),
            recall_chat_next_turn_id: Arc::new(AtomicU64::new(1)),
        })
        .manage(recall_herdr::live::Sharing::default())
        .manage(Arc::new(Mutex::new(
            shortcut_manager::ShortcutManager::new(),
        )))
        .setup(move |app| {
            recall_tabs::start_observer(app.handle().clone());
            recall_herdr::live::start_observer(app.handle().clone());
            customize_theme::apply_at_startup(app.handle());
            let initial_recording = minutes_core::pid::status().recording;
            let startup_config = minutes_core::config::Config::load();

            dictation_experience::install_shortcuts(app.handle());
            let recovered_dictations = commands::adopt_orphaned_dictation_audio();
            if recovered_dictations > 0 {
                eprintln!(
                    "[dictation] adopted {recovered_dictations} interrupted capture(s) for recovery"
                );
            }

            #[cfg(target_os = "macos")]
            install_macos_terminate_hook(app.handle());

            spawn_meetings_refresh_watcher(app.handle(), startup_config.output_dir.clone());
            // RFC 0009: failure-isolated watcher for live/notes.md two-way sync.
            workspace_commands::spawn_workspace_watcher(app.handle());

            // Clean up stale terminal workspaces from previous sessions
            context::cleanup_stale_workspaces();

            // Raw-audio retention runs only when the operator opted into both
            // automatic apply and startup cleanup. Background thread: the scan
            // reads every meeting's frontmatter, which can stall on slow disks.
            if startup_config.retention.auto_cleanup && startup_config.retention.cleanup_on_startup
            {
                let retention_config = startup_config.clone();
                std::thread::spawn(move || {
                    let moved =
                        minutes_core::retention::retry_failed_audio_handoffs(&retention_config);
                    if moved > 0 {
                        eprintln!("[retention] moved audio for {moved} earlier recording(s)");
                    }
                    let plan = minutes_core::retention::preview_audio_retention(
                        &retention_config,
                        chrono::Local::now(),
                    );
                    let removal = minutes_core::retention::apply_audio_retention(&plan);
                    eprintln!(
                        "[retention] startup cleanup removed {} file(s), {} error(s)",
                        removal.removed.len(),
                        removal.errors.len()
                    );
                });
            }

            let debug_update_state =
                std::env::var("MINUTES_DEBUG_UPDATE_STATE")
                    .ok()
                    .or_else(|| {
                        let path = minutes_core::config::Config::minutes_dir()
                            .join("debug-update-state.txt");
                        let value = std::fs::read_to_string(&path)
                            .ok()
                            .map(|s| s.trim().to_string());
                        if value.is_some() {
                            let _ = std::fs::remove_file(path);
                        }
                        value
                    });
            let allow_debug_update_state = app.config().identifier.contains(".dev");

            if allow_debug_update_state {
                if let Some(debug_update_state) = debug_update_state.clone() {
                    let debug_handle = app.handle().clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(2500));
                        if let Err(error) =
                            commands::debug_emit_update_state(&debug_handle, &debug_update_state)
                        {
                            eprintln!(
                                "[updater] debug startup state '{}' failed: {}",
                                debug_update_state, error
                            );
                        }
                    });
                }
            }

            if !allow_debug_update_state {
                // Auto-update: check on launch, then every 6 hours.
                // Check-only (no download). Download starts only when the user
                // accepts the update from the desktop banner.
                // Defers notification if recording/live/dictation is active.
                // Between checks, polls every 30s to surface deferred updates once sessions end.
                //
                // Dev builds (bundle id ending in .dev) skip the auto-update thread entirely:
                // a dev app shouldn't replace itself with a release-channel build, and the
                // auto-check was surfacing release banners (and hardcoded debug versions
                // resurrected from localStorage) that obscured the real UI. Manual "Check
                // for Updates" from the tray/app menu still works for end-to-end testing.
                let update_handle = app.handle().clone();
                std::thread::spawn(move || {
                    const CHECK_INTERVAL_SECS: u64 = 6 * 60 * 60;
                    const DEFERRED_POLL_SECS: u64 = 30;

                    loop {
                        tauri::async_runtime::block_on(check_for_update(&update_handle, false));

                        let polls = CHECK_INTERVAL_SECS / DEFERRED_POLL_SECS;
                        for _ in 0..polls {
                            std::thread::sleep(std::time::Duration::from_secs(DEFERRED_POLL_SECS));
                            commands::surface_deferred_update(&update_handle);
                        }
                    }
                });
            }

            // Preload whisper model for dictation in background thread.
            // Only if dictation shortcuts are enabled — avoids 150MB RAM for
            // users who never use dictation.
            if startup_config.dictation.shortcut_enabled || startup_config.dictation.hotkey_enabled
            {
                let preload_config = startup_config.clone();
                std::thread::spawn(move || {
                    if let Err(e) = minutes_core::dictation::preload_model(&preload_config) {
                        eprintln!("[dictation] model preload failed (non-fatal): {}", e);
                    }
                });
            }

            // Create main window on launch
            commands::seed_latest_retryable_output(&latest_output);
            show_main_window(app.handle());
            commands::spawn_permission_monitor(app.handle().clone());

            if minutes_core::jobs::active_job_count() > 0 {
                commands::spawn_processing_worker(
                    app.handle().clone(),
                    processing.clone(),
                    processing_stage.clone(),
                    latest_output.clone(),
                    activation_progress.clone(),
                    completion_notifications_enabled.clone(),
                );
            }

            // Restore dictation shortcut via the unified ShortcutManager.
            // This replaces the old dual-path (legacy hotkey + legacy standard shortcut).
            {
                let cfg = &startup_config;
                let app_handle = app.handle().clone();
                if cfg.dictation.hotkey_enabled || cfg.dictation.shortcut_enabled {
                    let (shortcut, keycode) = if cfg.dictation.hotkey_enabled {
                        let kc = cfg.dictation.hotkey_keycode;
                        let label = if kc == 57 {
                            "CapsLock"
                        } else if kc == 63 {
                            "fn"
                        } else {
                            "CapsLock"
                        };
                        (label.to_string(), kc)
                    } else {
                        (cfg.dictation.shortcut.clone(), -1i64)
                    };
                    let register_result = {
                        let mgr_state =
                            app_handle.state::<Arc<Mutex<shortcut_manager::ShortcutManager>>>();
                        let mut mgr = match mgr_state.lock() {
                            Ok(mgr) => mgr,
                            Err(_) => {
                                eprintln!("[shortcut_manager] mutex poisoned at startup");
                                return Ok(());
                            }
                        };
                        mgr.register(
                            shortcut_manager::ShortcutSlot::Dictation,
                            shortcut.clone(),
                            keycode,
                            &app_handle,
                        )
                    };
                    match register_result {
                        Ok(_) => {
                            dictation_shortcut_enabled.store(true, Ordering::Relaxed);
                            if let Ok(mut current) = dictation_shortcut.lock() {
                                *current = shortcut;
                            }
                        }
                        Err(e) => {
                            eprintln!("[shortcut_manager] startup restore dictation failed: {}", e);
                        }
                    }
                }
            }

            if voice_settings::available() && startup_config.voice_live.shortcut_enabled {
                use shortcut_manager::{
                    persisted_shortcut_for_slot, ShortcutManager, ShortcutSlot,
                };
                let (chord, keycode, _) =
                    persisted_shortcut_for_slot(&startup_config, ShortcutSlot::Voice);
                let manager = app.state::<Arc<Mutex<ShortcutManager>>>();
                let mut manager = manager.lock().unwrap_or_else(|e| e.into_inner());
                if let Err(error) =
                    manager.register(ShortcutSlot::Voice, chord, keycode, app.handle())
                {
                    tracing::warn!("could not restore Voice shortcut: {error}");
                }
            }

            // Restore live transcript shortcut from config
            if startup_config.live_transcript.shortcut_enabled {
                use tauri_plugin_global_shortcut::GlobalShortcutExt;
                let shortcut = if startup_config.live_transcript.shortcut.is_empty() {
                    "CmdOrCtrl+Shift+L".to_string()
                } else {
                    startup_config.live_transcript.shortcut.clone()
                };
                if let Err(e) = app.global_shortcut().register(shortcut.as_str()) {
                    eprintln!("[live-shortcut] startup restore failed: {}", e);
                } else {
                    let state = app.state::<commands::AppState>();
                    state.live_shortcut_enabled.store(true, Ordering::Relaxed);
                    if let Ok(mut current) = state.live_shortcut.lock() {
                        *current = shortcut;
                    };
                }
            }

            // Register the palette shortcut if the config opts into it.
            if startup_config.palette.shortcut_enabled {
                use tauri_plugin_global_shortcut::GlobalShortcutExt;
                let shortcut = if startup_config.palette.shortcut.is_empty() {
                    "CmdOrCtrl+Shift+K".to_string()
                } else {
                    startup_config.palette.shortcut.clone()
                };
                if let Err(e) = app.global_shortcut().register(shortcut.as_str()) {
                    eprintln!(
                        "[palette-shortcut] startup register failed ({}): {}",
                        shortcut, e
                    );
                } else {
                    let state = app.state::<commands::AppState>();
                    state
                        .palette_shortcut_enabled
                        .store(true, Ordering::Relaxed);
                    if let Ok(mut current) = state.palette_shortcut.lock() {
                        *current = shortcut;
                    };
                }
            }

            commands::maybe_show_palette_first_run_notice(app.handle());

            // Calendar state for dynamic tray menu items
            let cal_state = Arc::new(std::sync::Mutex::new(CalendarMenuState {
                items: Vec::new(),
                separator: None,
                notified: std::collections::HashSet::new(),
                events: Vec::new(),
            }));
            let cal_click = cal_state.clone();

            // Tray menu. Labels go through `tr()` so the tray renders in the
            // configured UI language (the process locale is set at the top of
            // `main()` before setup runs). `rebuild_localized_shell` relabels
            // these same items in place on a live language switch.
            use minutes_core::i18n::tr;
            let open_item = MenuItem::with_id(app, "open", tr("Open Minutes"), true, None::<&str>)?;
            let sep0 = MenuItem::with_id(app, "sep0", "──────────", false, None::<&str>)?;
            let record_item = MenuItem::with_id(
                app,
                "record",
                tr("Start Recording"),
                !initial_recording,
                None::<&str>,
            )?;
            let record_item_ref = record_item.clone();
            let quick_thought_item = MenuItem::with_id(
                app,
                "quick-thought",
                tr("Quick Thought"),
                !initial_recording,
                None::<&str>,
            )?;
            let quick_thought_item_ref = quick_thought_item.clone();
            let sensitive_item = MenuItem::with_id(
                app,
                "sensitive",
                tr("Sensitive Meeting"),
                true,
                None::<&str>,
            )?;
            let sensitive_item_ref = sensitive_item.clone();
            let stop_item = MenuItem::with_id(
                app,
                "stop",
                tr("Stop Recording"),
                initial_recording,
                None::<&str>,
            )?;
            let stop_item_ref = stop_item.clone();
            let coach_item = MenuItem::with_id(app, "coach-toggle", "Coach", true, None::<&str>)?;
            #[cfg(feature = "voice-live")]
            let voice_item =
                MenuItem::with_id(app, "voice-toggle", tr("Voice"), true, None::<&str>)?;
            // Enabled regardless of recording state: toggling when no recording
            // is active primes the sentinel so the NEXT dual-source recording
            // starts muted. During a recording, the toggle takes effect on the
            // next loop iteration of record_to_wav_dual_source.
            let initial_mic_muted = minutes_core::streaming::is_mic_muted();
            let mic_mute_item = MenuItem::with_id(
                app,
                "mic-mute-toggle",
                tr(if initial_mic_muted {
                    "Mute My Mic (Recording Only) ✓"
                } else {
                    "Mute My Mic (Recording Only)"
                }),
                true,
                None::<&str>,
            )?;
            let mic_mute_item_ref = mic_mute_item.clone();
            let sep = MenuItem::with_id(app, "sep1", "──────────", false, None::<&str>)?;
            let note_item = MenuItem::with_id(app, "note", tr("Add Note..."), true, None::<&str>)?;
            let copy_last_dictation_item = MenuItem::with_id(
                app,
                "copy-last-dictation",
                tr("Copy Last Dictation"),
                true,
                None::<&str>,
            )?;
            let paste_last_dictation_item = MenuItem::with_id(
                app,
                "paste-last-dictation",
                tr("Paste Last Dictation"),
                true,
                None::<&str>,
            )?;
            let reprocess_last_dictation_item = MenuItem::with_id(
                app,
                "reprocess-last-dictation",
                tr("Reprocess Last Dictation"),
                true,
                None::<&str>,
            )?;
            let list_item =
                MenuItem::with_id(app, "list", tr("Open Meetings Folder"), true, None::<&str>)?;
            let paste_summary_item = MenuItem::with_id(
                app,
                "paste-summary",
                tr("Copy Latest Summary"),
                true,
                None::<&str>,
            )?;
            let paste_transcript_item = MenuItem::with_id(
                app,
                "paste-transcript",
                tr("Copy Latest Transcript"),
                true,
                None::<&str>,
            )?;
            let assistant_item =
                MenuItem::with_id(app, "assistant", tr("Recall"), true, None::<&str>)?;
            let screen_share_item = MenuItem::with_id(
                app,
                "screen-share-toggle",
                tr(if startup_config.privacy.hide_from_screen_share {
                    "Hide from Screen Share ✓"
                } else {
                    "Hide from Screen Share"
                }),
                true,
                None::<&str>,
            )?;
            let screen_share_item_ref = screen_share_item.clone();
            let check_update_item = MenuItem::with_id(
                app,
                "check-for-updates",
                tr("Check for Updates"),
                true,
                None::<&str>,
            )?;
            let sep2 = MenuItem::with_id(app, "sep2", "──────────", false, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", tr("Quit Minutes"), true, None::<&str>)?;

            let menu = Menu::new(app)?;
            menu.append_items(&[
                &open_item,
                &sep0,
                &record_item,
                &quick_thought_item,
                &sensitive_item,
                &stop_item,
                &coach_item,
            ])?;
            #[cfg(feature = "voice-live")]
            menu.append_items(&[&voice_item])?;
            menu.append_items(&[
                &mic_mute_item,
                &sep,
                &note_item,
                &copy_last_dictation_item,
                &paste_last_dictation_item,
                &reprocess_last_dictation_item,
                &assistant_item,
                &list_item,
            ])?;
            if commands::supports_tray_artifact_copy() {
                menu.append_items(&[&paste_summary_item, &paste_transcript_item])?;
            }
            menu.append_items(&[&sep2, &screen_share_item, &check_update_item, &quit_item])?;

            let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon-tray.png"))
                .expect("load tray icon");

            let _tray = TrayIconBuilder::with_id("minutes-tray")
                .icon_templated(icon)
                .menu(&menu)
                .tooltip("Minutes")
                .on_menu_event(move |app, event| {
                    let recording = recording_clone.clone();
                    let stop = stop_clone.clone();
                    let rec_item = record_item_ref.clone();
                    let quick_item = quick_thought_item_ref.clone();
                    let sensitive_item_ref = sensitive_item_ref.clone();
                    let stp_item = stop_item_ref.clone();
                    let screen_share_hidden = screen_share_hidden.clone();
                    let screen_share_item_ref = screen_share_item_ref.clone();
                    let mic_mute_item_ref = mic_mute_item_ref.clone();
                    match event.id.as_ref() {
                        "open" => {
                            show_main_window(app);
                        }
                        "record" => {
                            let app_state = app.state::<commands::AppState>();
                            // Guard double-click: a fast second click before
                            // recording_active flips spawns a redundant
                            // wrapper that resets transitional text. The
                            // `state.starting` flag covers the window
                            // between launch_recording acquiring the slot
                            // (commands.rs:4576-4583) and the recording flag
                            // actually flipping (codex diff-review attack G).
                            if commands::recording_active(&recording)
                                || app_state.starting.load(Ordering::Relaxed)
                            {
                                return;
                            }
                            show_main_window(app);
                            app.emit("recording:start-requested", serde_json::json!({}))
                                .ok();
                        }
                        "quick-thought" => {
                            let app_state = app.state::<commands::AppState>();
                            if commands::recording_active(&recording)
                                || app_state.starting.load(Ordering::Relaxed)
                            {
                                return;
                            }
                            // Transitional text only; see "record" arm for full rationale.
                            quick_item.set_text("Starting Quick Thought…").ok();
                            let app_handle = app.clone();
                            let ri = rec_item.clone();
                            let qi = quick_item.clone();
                            std::thread::spawn(move || {
                                let app_for_launch = app_handle.clone();
                                let state = app_handle.state::<commands::AppState>();
                                let _ = commands::launch_recording(
                                    app_for_launch,
                                    &state,
                                    minutes_core::CaptureMode::QuickThought,
                                    Some(minutes_core::capture::RecordingIntent::Memo),
                                    false,
                                    None,
                                    None,
                                    None,
                                    None,
                                );
                                ri.set_text("Start Recording").ok();
                                qi.set_text("Quick Thought").ok();
                            });
                        }
                        "stop" => {
                            // The Stop menu item is enabled whenever ANY
                            // activity is active: recording proper, live
                            // transcript, dictation, OR Coach alone. Route to
                            // the active flow. Each has a distinct stop path:
                            //   - recording → `commands::request_stop`
                            //   - live      → `commands::cmd_stop_live_transcript`
                            //   - dictation → `commands::cmd_stop_dictation`
                            //   - voice     → `commands::cmd_stop_voice`
                            //   - copilot   → `commands::cmd_stop_copilot_surface`
                            // Priority order matches `derive_tray_activity`
                            // (Recording > Live > Dictation > Voice > Copilot)
                            // so behavior is deterministic if two flags are
                            // somehow both true.
                            //
                            // Every activity that `is_active()` must appear
                            // here. One that does not leaves Stop enabled and
                            // labelled for it while doing nothing at all.
                            let state = app.state::<commands::AppState>();
                            let recording_was_active = commands::recording_active(&recording);
                            let live_active = state.live_transcript_active.load(Ordering::Relaxed);
                            let dictation_was_active =
                                state.dictation_active.load(Ordering::Relaxed);
                            let copilot_was_active = state.copilot_active.load(Ordering::Relaxed);
                            let voice_was_active = state.voice_active.load(Ordering::Relaxed);

                            let stop_ok = if recording_was_active {
                                commands::request_stop(&recording, &stop).is_ok()
                            } else if live_active {
                                commands::cmd_stop_live_transcript(state).is_ok()
                            } else if dictation_was_active {
                                commands::cmd_stop_dictation(state).is_ok()
                            } else if voice_was_active {
                                #[cfg(feature = "voice-live")]
                                {
                                    commands::cmd_stop_voice(app.clone(), state).is_ok()
                                }
                                #[cfg(not(feature = "voice-live"))]
                                {
                                    false
                                }
                            } else if copilot_was_active {
                                commands::cmd_stop_copilot_surface(state).is_ok()
                            } else {
                                false
                            };
                            if !stop_ok {
                                // Nothing active to stop, or stop failed; bail.
                                return;
                            }

                            // Transitional text only; see comment in "record"
                            // arm. Disabling stop immediately to prevent
                            // double-click is intentional and stays here
                            // (transient UX affordance, separate from
                            // steady-state sync). The steady-state sync that
                            // re-renders the idle label fires when the
                            // active session's RAII guard drops and triggers
                            // `sync_tray_state` (Live/DictationActiveGuard).
                            rec_item.set_text("Stopping...").ok();
                            quick_item.set_text("Quick Thought").ok();
                            stp_item.set_enabled(false).ok();
                            let app_done = app.clone();
                            let ri = rec_item.clone();
                            let qi = quick_item.clone();
                            std::thread::spawn(move || {
                                if recording_was_active {
                                    if commands::wait_for_recording_shutdown(
                                        std::time::Duration::from_secs(120),
                                    ) {
                                        ri.set_text("Start Recording").ok();
                                        qi.set_text("Quick Thought").ok();
                                        sync_tray_state(&app_done);
                                    }
                                } else {
                                    // Live transcript / dictation / Coach paths:
                                    // both stop calls just flip a flag; the
                                    // session's own guard (LiveActiveGuard /
                                    // DictationActiveGuard) calls
                                    // sync_tray_state when it tears down.
                                    // Just reset transitional text here; do
                                    // NOT call sync_tray_state ourselves
                                    // (would race against the still-true
                                    // flag and re-enable Stop — codex attack
                                    // #1 generalized to all flag-based stop
                                    // paths).
                                    ri.set_text("Start Recording").ok();
                                    qi.set_text("Quick Thought").ok();
                                }
                            });
                        }
                        #[cfg(feature = "voice-live")]
                        "voice-toggle" => {
                            if let Err(error) = voice_settings::toggle(app) {
                                commands::show_user_notification(app, "Voice", &error);
                            }
                        }
                        "coach-toggle" => {
                            let state = app.state::<commands::AppState>();
                            let result = if state.copilot_active.load(Ordering::Relaxed) {
                                commands::cmd_stop_copilot_surface(state).map(|_| ())
                            } else {
                                commands::cmd_start_copilot_surface(
                                    app.clone(),
                                    state,
                                    Some(commands::DEFAULT_COPILOT_GOAL.into()),
                                )
                                .map(|_| ())
                            };
                            if let Err(error) = result {
                                commands::show_user_notification(app, "Coach", &error);
                            }
                        }
                        "mic-mute-toggle" => {
                            let new_state =
                                minutes_core::streaming::toggle_mic_mute_with_sentinel();
                            let label = if new_state {
                                "Mute My Mic (Recording Only) ✓"
                            } else {
                                "Mute My Mic (Recording Only)"
                            };
                            mic_mute_item_ref.set_text(label).ok();
                        }
                        "sensitive" => {
                            if minutes_core::sensitive::is_active() {
                                let app_handle = app.clone();
                                let state = app.state::<commands::AppState>();
                                match commands::cmd_sensitive_stop(app_handle, state) {
                                    Ok(result) => {
                                        sensitive_item_ref.set_text("Sensitive Meeting").ok();
                                        commands::show_user_notification(
                                            app,
                                            "Sensitive meeting saved",
                                            result
                                                .get("path")
                                                .and_then(|value| value.as_str())
                                                .unwrap_or("Saved."),
                                        );
                                    }
                                    Err(err) => commands::show_user_notification(
                                        app,
                                        "Sensitive meeting",
                                        &err,
                                    ),
                                }
                            } else {
                                match commands::cmd_sensitive_start(None) {
                                    Ok(result) => {
                                        sensitive_item_ref.set_text("Stop Sensitive Meeting").ok();
                                        commands::show_user_notification(
                                            app,
                                            "Sensitive meeting started",
                                            result
                                                .get("title")
                                                .and_then(|value| value.as_str())
                                                .unwrap_or("Sensitive meeting"),
                                        );
                                    }
                                    Err(err) => commands::show_user_notification(
                                        app,
                                        "Sensitive meeting",
                                        &err,
                                    ),
                                }
                            }
                        }
                        "note" => {
                            show_note_window(app);
                        }
                        "copy-last-dictation" => match commands::cmd_copy_last_dictation() {
                            Ok(result) => commands::show_user_notification(
                                app,
                                "Last dictation",
                                &result.message,
                            ),
                            Err(error) => {
                                commands::show_user_notification(app, "Last dictation", &error)
                            }
                        },
                        "paste-last-dictation" => match commands::cmd_paste_last_dictation() {
                            Ok(result) => commands::show_user_notification(
                                app,
                                "Last dictation",
                                &result.message,
                            ),
                            Err(error) => {
                                commands::show_user_notification(app, "Last dictation", &error)
                            }
                        },
                        "reprocess-last-dictation" => {
                            let app_handle = app.clone();
                            std::thread::spawn(
                                move || match commands::cmd_reprocess_last_dictation() {
                                    Ok(result) => commands::show_user_notification(
                                        &app_handle,
                                        "Recovered dictation",
                                        &result.message,
                                    ),
                                    Err(error) => commands::show_user_notification(
                                        &app_handle,
                                        "Dictation recovery",
                                        &error,
                                    ),
                                },
                            );
                        }
                        "assistant" => {
                            let pty_mgr = app.state::<commands::AppState>().pty_manager.clone();
                            let app_handle = app.clone();
                            std::thread::spawn(move || {
                                if let Err(err) = commands::spawn_terminal(
                                    &app_handle,
                                    &pty_mgr,
                                    "assistant",
                                    None,
                                    None,
                                    None,
                                    None,
                                ) {
                                    commands::show_user_notification(
                                        &app_handle,
                                        "AI Assistant",
                                        &err,
                                    );
                                }
                            });
                        }
                        "list" => {
                            let meetings_dir = minutes_core::config::Config::load().output_dir;
                            if let Err(err) =
                                commands::open_target(app, &meetings_dir.display().to_string())
                            {
                                commands::show_user_notification(app, "Meetings", &err);
                            }
                        }
                        "paste-summary" | "paste-transcript" => {
                            let target_app = commands::frontmost_application_name();
                            let kind = if event.id.as_ref() == "paste-summary" {
                                "summary"
                            } else {
                                "transcript"
                            };
                            match commands::paste_latest_artifact(
                                &latest_output,
                                kind,
                                target_app.as_deref(),
                            ) {
                                Ok(message) => {
                                    commands::show_user_notification(
                                        app,
                                        &format!("Latest {}", kind),
                                        &message,
                                    );
                                }
                                Err(err) => {
                                    commands::show_user_notification(
                                        app,
                                        &format!("Latest {}", kind),
                                        &err,
                                    );
                                }
                            }
                        }
                        "screen-share-toggle" => {
                            let currently_hidden = screen_share_hidden.load(Ordering::Relaxed);
                            let new_state = !currently_hidden;
                            screen_share_hidden.store(new_state, Ordering::Relaxed);

                            let mut config = Config::load();
                            config.privacy.hide_from_screen_share = new_state;
                            if let Err(err) = config.save() {
                                eprintln!("[privacy] failed to save screen-share setting: {}", err);
                            }

                            // Update menu label
                            if new_state {
                                screen_share_item_ref
                                    .set_text(minutes_core::i18n::tr("Hide from Screen Share ✓"))
                                    .ok();
                            } else {
                                screen_share_item_ref
                                    .set_text(minutes_core::i18n::tr("Hide from Screen Share"))
                                    .ok();
                            }

                            // Coach advice stays protected even when the global
                            // preference exposes the rest of Minutes.
                            commands::apply_screen_share_content_protection(app, new_state);
                        }
                        "check-for-updates" => {
                            let handle = app.clone();
                            tauri::async_runtime::spawn(async move {
                                check_for_update(&handle, true).await;
                            });
                        }
                        "quit" => {
                            request_clean_exit(app, 0);
                        }
                        // Calendar event items — start recording on click.
                        // Mirrors the "record" arm exactly; enabled-state flips
                        // flow through sync_tray_state, not local set_enabled
                        // calls (issue #223 / codex diff-review attack #8).
                        id if id.starts_with("cal-ev-") => {
                            let app_state = app.state::<commands::AppState>();
                            if commands::recording_active(&recording)
                                || app_state.starting.load(Ordering::Relaxed)
                            {
                                return;
                            }
                            let args =
                                id.strip_prefix("cal-ev-")
                                    .and_then(|index| index.parse::<usize>().ok())
                                    .and_then(|index| {
                                        // try_lock: the refresh thread holds this
                                        // lock while it edits the menu on the main
                                        // thread, which is where this runs. On a
                                        // collision, fall back to a plain recording.
                                        let state = cal_click.try_lock().ok()?;
                                        // Title only: the saved audio choice
                                        // decides the capture route, as for
                                        // every other start.
                                        state.events.get(index).map(
                                            |event| serde_json::json!({ "title": event.title }),
                                        )
                                    })
                                    .unwrap_or_else(|| serde_json::json!({}));
                            show_main_window(app);
                            app.emit("recording:start-requested", args).ok();
                        }
                        _ => {}
                    }
                })
                .build(app)?;

            // Register tray menu handles BEFORE the initial state sync below
            // (and before any commands.rs entry-point can fire sync_tray_state).
            // Issue #223: without these handles wired up, the record / stop
            // menu items are frozen in their construction-time enabled state.
            app.manage(TrayMenuHandles {
                record: record_item.clone(),
                quick_thought: quick_thought_item.clone(),
                stop: stop_item.clone(),
                coach: coach_item.clone(),
                #[cfg(feature = "voice-live")]
                voice: voice_item.clone(),
                open: open_item.clone(),
                sensitive: sensitive_item.clone(),
                mic_mute: mic_mute_item.clone(),
                note: note_item.clone(),
                copy_last_dictation: copy_last_dictation_item.clone(),
                paste_last_dictation: paste_last_dictation_item.clone(),
                reprocess_last_dictation: reprocess_last_dictation_item.clone(),
                assistant: assistant_item.clone(),
                list: list_item.clone(),
                paste_summary: paste_summary_item.clone(),
                paste_transcript: paste_transcript_item.clone(),
                screen_share: screen_share_item.clone(),
                check_update: check_update_item.clone(),
                quit: quit_item.clone(),
            });

            // Seed the appearance state from the main window's theme. The
            // main window is built earlier in setup() via `show_main_window`,
            // so `.theme()` returns the current system Aqua/DarkAqua choice
            // here. If the query errors, default to Light — the active-state
            // icons were originally designed for light menu bars (commit
            // 2c9d26d). After this seed the `WindowEvent::ThemeChanged`
            // listener in the run loop keeps the state updated and triggers
            // `sync_tray_appearance` so the icon variant tracks the system.
            let initial_appearance = customize_theme::tray_appearance(
                app.handle(),
                app.get_webview_window("main").and_then(|w| w.theme().ok()),
            )
            .unwrap_or(TrayAppearance::Light);
            app.manage(TrayAppearanceState::new(initial_appearance));

            // `sync_tray_state` reads the PID-aware `recording_active`
            // helper and the in-app live/dictation flags, so an external
            // CLI recording active at app launch keeps the tray rendering
            // as recording (and the menu items reflecting it).
            sync_tray_state(app.handle());

            // Start call detection background loop
            if commands::supports_call_detection() {
                let config = minutes_core::config::Config::load();
                let detector = Arc::new(call_detect::CallDetector::new(config.call_detection));
                detector.start(
                    app.handle().clone(),
                    recording_for_detector,
                    dictation_active.clone(),
                    live_transcript_active.clone(),
                    processing_clone,
                    call_detect::CallEndAutoStopHandles {
                        recording_started_by_call_detect: started_by_call_detect_for_detector,
                        countdown_cancel: countdown_cancel_for_detector,
                        countdown_active: countdown_active_for_detector,
                        countdown_terminal_state: countdown_terminal_state_for_detector,
                        stop_flag: stop_for_detector,
                    },
                );
            }

            let app_control = app.handle().clone();
            std::thread::spawn(move || loop {
                let status = minutes_core::desktop_control::DesktopAppStatus {
                    pid: std::process::id(),
                    updated_at: chrono::Local::now(),
                    platform: std::env::consts::OS.into(),
                };
                minutes_core::desktop_control::write_desktop_app_status(&status).ok();

                let pending = minutes_core::desktop_control::claim_pending_requests(
                    &std::process::id().to_string(),
                );
                if !pending.is_empty() {
                    let state = app_control.state::<commands::AppState>();
                    for claimed in pending {
                        let response = commands::handle_desktop_control_request(
                            app_control.clone(),
                            &state,
                            claimed.request.clone(),
                        );
                        minutes_core::desktop_control::write_response(&response).ok();
                        minutes_core::desktop_control::finish_claimed_request(&claimed.claim_path)
                            .ok();
                    }
                }

                std::thread::sleep(std::time::Duration::from_secs(2));
            });

            // Calendar items in tray menu — refresh every minute
            // Delay first refresh so the app window is interactive before
            // osascript Calendar queries block the main-thread menu updates.
            if commands::supports_calendar_integration() && startup_config.calendar.enabled {
                let app_cal = app.handle().clone();
                let menu_cal = menu.clone();
                let cal_timer = cal_state.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    let mut consecutive_timeouts: u32 = 0;
                    let mut backoff_secs: u64 = 300; // starts at 5 min
                    loop {
                        // Circuit breaker: back off with escalating delays.
                        // Calendar.app can hang on CalDAV sync or TCC prompts.
                        // After 2 failures, back off. Each cycle doubles the
                        // backoff (5 min → 10 min → 20 min, capped at 30 min).
                        if consecutive_timeouts >= 2 {
                            eprintln!(
                                "[calendar] {} consecutive timeouts, backing off {}s",
                                consecutive_timeouts, backoff_secs
                            );
                            std::thread::sleep(std::time::Duration::from_secs(backoff_secs));
                            backoff_secs = (backoff_secs * 2).min(1800); // cap at 30 min
                                                                         // Don't reset counter — one more failure keeps escalating
                        }

                        let elapsed = refresh_calendar_items(&app_cal, &menu_cal, &cal_timer);

                        // Subprocess timeout is 3s; anything over 2s means Calendar.app
                        // is unhealthy or hung.
                        if elapsed >= std::time::Duration::from_secs(2) {
                            consecutive_timeouts += 1;
                        } else {
                            consecutive_timeouts = 0;
                            backoff_secs = 300; // reset backoff on success
                        }

                        std::thread::sleep(std::time::Duration::from_secs(CALENDAR_REFRESH_SECS));
                    }
                });
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            match event {
                tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_)
                    if window.label() == "main" =>
                {
                    #[cfg(target_os = "macos")]
                    let skip_state_save = handle_macos_fullscreen_window_event(
                        window,
                        matches!(event, tauri::WindowEvent::Resized(_)),
                    );
                    #[cfg(not(target_os = "macos"))]
                    let skip_state_save = false;
                    if !skip_state_save {
                        schedule_window_state_save(window.app_handle());
                    }
                }
                tauri::WindowEvent::CloseRequested { api, .. } if window.label() == "main" => {
                    // Hide main window on close instead of quitting (app stays in tray)
                    // PTY session persists — user can reopen and resume where they left off
                    api.prevent_close();
                    window.hide().ok();
                }
                // Native file drops never reach the DOM: Tauri's drag handler
                // takes them first. Relay them to the page on the app-wide
                // event channel (the one every other main-window event uses)
                // so the Recall terminal can type a dropped file's path, and
                // log the edges so a drop that goes nowhere is diagnosable.
                tauri::WindowEvent::DragDrop(drag) if window.label() == "main" => {
                    let (kind, paths, position) = match drag {
                        tauri::DragDropEvent::Enter { paths, position } => {
                            ("enter", Some(paths), Some(position))
                        }
                        tauri::DragDropEvent::Over { position } => ("over", None, Some(position)),
                        tauri::DragDropEvent::Drop { paths, position } => {
                            ("drop", Some(paths), Some(position))
                        }
                        tauri::DragDropEvent::Leave => ("leave", None, None),
                        _ => return,
                    };
                    if kind != "over" {
                        let _ = minutes_core::logging::append_log(&serde_json::json!({
                            "ts": chrono::Local::now().to_rfc3339(),
                            "level": "info",
                            "step": "desktop_file_drag",
                            "file": "",
                            "extra": {
                                "event": kind,
                                "paths": paths.map(|p| p.len()),
                                "x": position.map(|p| p.x),
                                "y": position.map(|p| p.y),
                            },
                        }));
                    }
                    let _ = window.emit(
                        "recall:file-drag",
                        serde_json::json!({
                            "type": kind,
                            "paths": paths,
                            "x": position.map(|p| p.x),
                            "y": position.map(|p| p.y),
                        }),
                    );
                }
                tauri::WindowEvent::Focused(false) if window.label() == "palette" => {
                    let app_handle = window.app_handle().clone();
                    let state = app_handle.state::<commands::AppState>();
                    let is_open = match state.palette_lifecycle.lock() {
                        Ok(guard) => *guard == commands::PaletteLifecycle::Open,
                        Err(poisoned) => *poisoned.into_inner() == commands::PaletteLifecycle::Open,
                    };
                    if is_open {
                        commands::close_palette_window(&app_handle);
                    }
                }
                // Pick up hand and agent edits to customize.toml.
                tauri::WindowEvent::Focused(true) if window.label() == "main" => {
                    customize_theme::refresh(window.app_handle());
                }
                // Track macOS system appearance changes via the main
                // window's ThemeChanged event. Tao registers an
                // `AppleInterfaceThemeChangedNotification` observer on
                // the window delegate and fires this whenever the cached
                // theme flips. The event fires on hidden windows too
                // (no visibility check in the upstream observer), so
                // the menu-bar-only state still gets the update after
                // the user closes the main window. Filter to "main" so
                // we only sync once per system flip (the secondary
                // windows would otherwise re-fire the same event).
                tauri::WindowEvent::ThemeChanged(theme) if window.label() == "main" => {
                    let app_handle = window.app_handle().clone();
                    if let (Some(state), Some(appearance)) = (
                        app_handle.try_state::<TrayAppearanceState>(),
                        customize_theme::tray_appearance(&app_handle, Some(*theme)),
                    ) {
                        state.set(appearance);
                    }
                    // Re-paint the tray icon for the new appearance; do
                    // NOT emit `palette:refresh` (codex plan-review #4 —
                    // appearance changes are not lifecycle transitions).
                    sync_tray_appearance(&app_handle);
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::cmd_capture_status,
            commands::cmd_status,
            commands::cmd_processing_jobs,
            commands::cmd_list_meetings,
            commands::cmd_search,
            commands::cmd_add_note,
            commands::cmd_note_target,
            commands::cmd_sensitive_start,
            commands::cmd_sensitive_stop,
            commands::cmd_run_meeting_debrief,
            commands::cmd_toggle_palette,
            commands::cmd_start_recording,
            commands::cmd_stop_recording,
            commands::cmd_cancel_call_end_countdown,
            commands::cmd_extend_recording,
            commands::cmd_toggle_mic_mute,
            commands::cmd_mic_mute_state,
            commands::cmd_open_file,
            commands::cmd_read_text_file,
            commands::cmd_get_text_file_access,
            commands::cmd_get_text_file_review,
            commands::cmd_recent_artifacts,
            commands::cmd_list_documents,
            commands::cmd_get_recall_workspace_state,
            commands::cmd_set_recall_workspace_state,
            commands::cmd_write_text_file,
            commands::cmd_restore_text_file_snapshot,
            commands::cmd_promote_text_file_to_artifact,
            commands::cmd_create_artifact_from_meeting,
            commands::cmd_set_open_artifact,
            commands::cmd_clear_open_artifact,
            commands::cmd_recall_context_items,
            commands::cmd_recall_drop_context,
            commands::cmd_clear_latest_output,
            commands::cmd_set_completion_notifications,
            commands::cmd_global_hotkey_settings,
            commands::cmd_set_global_hotkey,
            commands::cmd_dictation_shortcut_settings,
            commands::cmd_set_dictation_shortcut,
            commands::cmd_desktop_capabilities,
            commands::cmd_permission_center,
            commands::cmd_macos_permission_rows,
            commands::cmd_permission_restart_safety,
            commands::cmd_restart_for_permission,
            commands::cmd_recovery_items,
            commands::cmd_retry_all_recovery,
            commands::cmd_retry_recovery,
            commands::cmd_retry_processing_job,
            commands::cmd_weekly_summary,
            commands::cmd_proactive_context_bundle,
            commands::cmd_list_devices,
            commands::cmd_remember_dictation_hud_position,
            commands::cmd_delete_meeting,
            commands::cmd_archive_meeting,
            parakeet_install_commands::cmd_parakeet_install_status,
            parakeet_install_commands::cmd_dismiss_parakeet_invite,
            parakeet_install_commands::cmd_install_parakeet,
            transcribe_install_commands::cmd_transcribe_install_status,
            transcribe_install_commands::cmd_install_transcribe,
            dictation_transcribe_commands::cmd_install_dictation_transcribe_model,
            semantic_commands::cmd_semantic_status,
            semantic_commands::cmd_semantic_set_enabled,
            semantic_commands::cmd_semantic_search,
            commands::cmd_set_action_item_status,
            commands::cmd_restore_archived_meeting,
            commands::cmd_reveal_path,
            commands::cmd_copy_path,
            commands::cmd_get_meeting_detail,
            commands::cmd_resummarize_meeting,
            commands::cmd_resummarize_status,
            commands::cmd_list_voices,
            voice_enroll_commands::cmd_get_voice_enrollment_status,
            voice_enroll_commands::cmd_download_diarization_models,
            voice_enroll_commands::cmd_start_voice_capture,
            voice_enroll_commands::cmd_stop_voice_capture,
            voice_enroll_commands::cmd_cancel_voice_capture,
            voice_enroll_commands::cmd_remove_voice_profile,
            commands::cmd_confirm_speaker,
            commands::cmd_remember_vocabulary_person,
            commands::cmd_needs_setup,
            commands::cmd_download_model,
            commands::cmd_mark_activation_nudge_shown,
            cmd_show_main_window,
            cmd_apply_recall_window_layout,
            cmd_scale_window,
            commands::cmd_upcoming_meetings,
            cmd_manage_calendar_access,
            commands::cmd_recall_chat_send,
            commands::cmd_recall_chat_cancel,
            commands::cmd_recall_chat_clear,
            commands::cmd_recall_chat_readiness,
            commands::cmd_prepare_recall_terminal_meeting,
            commands::cmd_spawn_terminal,
            recall_herdr::cmd_recall_herdr_available,
            recall_herdr::cmd_recall_herdr_open,
            recall_herdr::cmd_recall_herdr_take_back,
            recall_herdr::cmd_recall_herdr_palette,
            recall_herdr::live::cmd_herdr_live_view,
            recall_herdr::live::cmd_herdr_live_options,
            recall_herdr::live::cmd_herdr_live_pick,
            recall_herdr::live::cmd_herdr_live_cancel,
            recall_herdr::live::cmd_herdr_live_palette,
            recall_tabs::cmd_recall_tabs,
            recall_tabs::cmd_recall_tab_open,
            recall_tabs::cmd_recall_tab_resume,
            recall_tabs::cmd_recall_tab_select,
            recall_tabs::cmd_recall_tab_close,
            commands::cmd_pty_input,
            commands::cmd_pty_resize,
            commands::cmd_pty_kill,
            commands::cmd_list_agents,
            commands::cmd_terminal_info,
            commands::cmd_get_settings,
            commands::cmd_get_coach_settings,
            commands::cmd_set_coach_settings,
            commands::cmd_mark_coach_onboarding_seen,
            commands::cmd_setup_coach_model,
            commands::cmd_warm_parakeet,
            commands::cmd_openai_compatible_secret_status,
            commands::cmd_set_openai_compatible_api_key,
            commands::cmd_clear_openai_compatible_api_key,
            commands::cmd_set_setting,
            commands::cmd_set_screen_share_hidden,
            customize_theme::cmd_get_customization,
            customize_theme::cmd_set_theme,
            commands::cmd_get_autostart,
            commands::cmd_set_autostart,
            commands::cmd_get_storage_stats,
            commands::cmd_vault_status,
            commands::cmd_vault_setup,
            commands::cmd_vault_unlink,
            commands::cmd_get_ui_language,
            commands::cmd_set_ui_language,
            commands::cmd_open_meeting_url,
            commands::cmd_get_meeting_prompt,
            commands::cmd_close_meeting_prompt,
            commands::cmd_start_voice,
            commands::cmd_stop_voice,
            commands::cmd_voice_status,
            voice_hud::cmd_voice_hud_ready,
            voice_hud::cmd_voice_hud_resize,
            voice_hud::cmd_remember_voice_hud_position,
            voice_hud::cmd_resolve_voice_review,
            commands::cmd_voice_secret_status,
            commands::cmd_set_voice_api_key,
            commands::cmd_clear_voice_api_key,
            voice_settings::cmd_voice_settings,
            voice_settings::cmd_set_voice_enabled,
            voice_settings::cmd_set_voice_name,
            voice_settings::cmd_update_voice_preferences,
            voice_settings::cmd_test_voice,
            voice_settings::cmd_toggle_desktop_voice,
            meeting_doc_commands::cmd_meeting_doc_get,
            meeting_doc_commands::cmd_meeting_doc_init,
            meeting_doc_commands::cmd_meeting_doc_prep,
            meeting_doc_commands::cmd_meeting_doc_add_note,
            meeting_doc_commands::cmd_meeting_doc_add_agenda,
            meeting_doc_commands::cmd_meeting_doc_decide_proposal,
            meeting_doc_commands::cmd_meeting_doc_promote,
            meeting_doc_commands::cmd_meeting_doc_undo_promote,
            meeting_doc_commands::cmd_meeting_doc_get_agent_grants,
            meeting_doc_commands::cmd_meeting_doc_set_agent_grant,
            meeting_doc_commands::cmd_meeting_doc_autopilot_status,
            meeting_doc_commands::cmd_meeting_doc_autopilot_set,
            meeting_doc_commands::cmd_meeting_doc_synthesize_now,
            meeting_doc_commands::cmd_meeting_doc_live_feed,
            workspace_commands::cmd_workspace_status,
            workspace_commands::cmd_workspace_read_notes,
            workspace_commands::cmd_workspace_save_notes,
            workspace_commands::cmd_workspace_resolve_conflict,
            workspace_commands::cmd_workspace_list_corrections,
            workspace_commands::cmd_workspace_decide_correction,
            workspace_commands::cmd_workspace_list_artifacts,
            commands::cmd_start_dictation,
            commands::cmd_show_dictation_permission_help,
            commands::cmd_stop_dictation,
            commands::cmd_cancel_dictation,
            commands::cmd_dismiss_dictation_overlay,
            commands::cmd_dictation_overlay_ready,
            commands::cmd_recent_dictations,
            dictation_experience::cmd_accept_dictation_recovery,
            dictation_experience::cmd_dictation_audio,
            dictation_experience::cmd_dictation_preferences,
            dictation_experience::cmd_dictation_history_destination,
            dictation_experience::cmd_dictation_correction,
            dictation_experience::cmd_copy_dictation_text,
            dictation_experience::cmd_save_dictation_preferences,
            dictation_experience::cmd_test_dictation_microphone,
            dictation_experience::cmd_stop_dictation_mic_test,
            dictation_experience::cmd_dictation_devices,
            dictation_experience::cmd_undo_last_dictation,
            dictation_experience::cmd_show_dictation_history,
            dictation_experience::cmd_dictation_selection,
            dictation_experience::cmd_clear_dictation_history_target,
            dictation_experience::cmd_paste_dictation_from_history,
            dictation_experience::cmd_dictation_rewrite,
            commands::cmd_copy_dictation,
            commands::cmd_copy_pre_command_dictation,
            commands::cmd_copy_raw_dictation,
            commands::cmd_repaste_dictation,
            commands::cmd_copy_last_dictation,
            commands::cmd_restore_raw_last_dictation,
            commands::cmd_paste_last_dictation,
            commands::cmd_reprocess_dictation,
            commands::cmd_reprocess_last_dictation,
            commands::cmd_delete_dictation_audio,
            commands::cmd_set_shortcut,
            commands::cmd_shortcut_status,
            commands::cmd_suspend_shortcut,
            commands::cmd_probe_shortcut,
            commands::cmd_start_live_transcript,
            commands::cmd_stop_live_transcript,
            commands::cmd_live_transcript_status,
            commands::cmd_live_capture_plan,
            commands::cmd_capture_owner_pid,
            commands::cmd_start_copilot_surface,
            commands::cmd_stop_copilot_surface,
            commands::cmd_pause_copilot_surface,
            commands::cmd_resume_copilot_surface,
            commands::cmd_dismiss_copilot_nudge,
            commands::cmd_copilot_surface_status,
            commands::cmd_set_copilot_critical_notifications,
            commands::cmd_live_shortcut_settings,
            commands::cmd_set_live_shortcut,
            commands::cmd_install_update,
            commands::cmd_cancel_update_install,
            commands::cmd_debug_simulate_update,
            #[cfg(target_os = "macos")]
            cli_setup::cmd_cli_install_state,
            #[cfg(target_os = "macos")]
            cli_setup::cmd_cli_setup_run,
            #[cfg(target_os = "macos")]
            cli_setup::cmd_cli_snooze,
            #[cfg(target_os = "macos")]
            cli_setup::cmd_cli_recheck,
            #[cfg(target_os = "macos")]
            cli_setup::cmd_cli_clear_quarantine,
            commands::cmd_check_whats_new,
            commands::cmd_get_whats_new,
            commands::cmd_dismiss_whats_new,
            commands::palette_close,
            commands::palette_current_meeting,
            commands::cmd_palette_settings,
            commands::cmd_set_palette_shortcut,
            palette_dispatch::palette_list,
            palette_dispatch::palette_execute,
        ])
        .build(app_context)
        .expect("error while building minutes app")
        .run(|app, event| match event {
            tauri::RunEvent::ExitRequested { code, api, .. } => {
                if code == Some(tauri::RESTART_EXIT_CODE) {
                    cleanup_before_process_exit(app);
                } else {
                    api.prevent_exit();
                    request_clean_exit(app, code.unwrap_or(0));
                }
            }
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { .. } => {
                show_main_window(app);
            }
            tauri::RunEvent::Exit => cleanup_before_process_exit(app),
            _ => {}
        });
}

#[cfg(test)]
mod tray_activity_tests {
    use super::{
        derive_tray_activity, TrayActivity, TrayAppearance, TrayStateSnapshot,
        MAIN_WINDOW_TRANSPARENT,
    };

    fn snap(recording: bool, live: bool, dictation: bool) -> TrayStateSnapshot {
        TrayStateSnapshot {
            recording,
            live,
            dictation,
            copilot: false,
            voice: false,
        }
    }

    fn snap_with_copilot(
        recording: bool,
        live: bool,
        dictation: bool,
        copilot: bool,
    ) -> TrayStateSnapshot {
        TrayStateSnapshot {
            recording,
            live,
            dictation,
            copilot,
            voice: false,
        }
    }

    #[test]
    fn main_window_uses_opaque_webview_for_hidden_tray_lifecycle() {
        const {
            assert!(
                !MAIN_WINDOW_TRANSPARENT,
                "the long-lived main WebView is hidden/shown from the tray; keep it opaque"
            );
        }

        #[cfg(target_os = "macos")]
        const {
            assert!(
                !super::MAIN_WINDOW_APPLY_VIBRANCY,
                "macOS vibrancy on the hidden main WebView can crash WebKit during frame updates"
            );
        }
    }

    #[test]
    fn show_main_window_restores_minimized_window_before_focus() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let main_rs =
            std::fs::read_to_string(format!("{}/src/main.rs", manifest)).expect("read main.rs");
        let restore_idx = main_rs
            .find("win.unminimize().ok()")
            .expect("main-window reveal should restore minimized windows");
        let focus_idx = main_rs
            .find("win.set_focus().ok()")
            .expect("main-window reveal should focus the window");

        assert!(
            restore_idx < focus_idx,
            "main-window reveal should unminimize before requesting focus"
        );
    }

    #[test]
    fn collapsed_sidebar_always_leaves_a_reachable_expand_control() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let index_html = std::fs::read_to_string(format!("{}/../src/index.html", manifest))
            .expect("failed to read index.html");

        assert!(
            index_html
                .contains("body.sidebar-collapsed .sidebar-expand-rail {\n      position: fixed;"),
            "the expand control must live outside and remain visible beside the zero-width pane"
        );
        assert!(
            index_html.contains("id=\"btn-sidebar-expand\"")
                && index_html.contains("sidebarExpandRail.addEventListener('click'"),
            "the out-of-pane expand control must be wired to restore the sidebar"
        );
        assert!(
            !index_html.contains("body:not(.sidebar-expanded-session) .app-left"),
            "responsive CSS must not blank the initial frame before JS installs a reachable collapsed state"
        );
    }

    #[test]
    fn meeting_prompt_dismiss_uses_native_destroy_path() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let main_rs = std::fs::read_to_string(format!("{}/src/main.rs", manifest))
            .expect("failed to read main.rs");
        let prompt_html =
            std::fs::read_to_string(format!("{}/../src/meeting-prompt.html", manifest))
                .expect("failed to read meeting-prompt.html");

        assert!(
            main_rs.contains("commands::cmd_close_meeting_prompt"),
            "meeting prompt close command must be registered with Tauri"
        );
        assert!(
            main_rs.contains("win.destroy().ok()"),
            "replacing an existing meeting prompt should destroy, not close, the old WebView"
        );
        assert!(
            prompt_html.contains("cmd_close_meeting_prompt"),
            "meeting prompt dismiss must route through native destroy"
        );
        assert!(
            !prompt_html.contains("getCurrentWebviewWindow().close()"),
            "direct JS WebView close can crash WebKit during prompt frame updates"
        );
    }

    #[test]
    fn recall_layout_uses_native_guarded_command() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let main_rs = std::fs::read_to_string(format!("{}/src/main.rs", manifest))
            .expect("failed to read main.rs");
        let index_html = std::fs::read_to_string(format!("{}/../src/index.html", manifest))
            .expect("failed to read index.html");
        let capabilities =
            std::fs::read_to_string(format!("{}/capabilities/default.json", manifest))
                .expect("failed to read default capability");

        assert!(
            main_rs.contains("cmd_apply_recall_window_layout"),
            "Recall window layout changes should route through a native command"
        );
        assert!(
            main_rs.contains("FRAME_EPSILON") && main_rs.contains("win.outer_size()"),
            "Recall native layout should skip no-op frame size updates"
        );
        assert!(
            main_rs.contains("(shift_x - logical_x).abs() > FRAME_EPSILON"),
            "Recall native layout should skip no-op frame position updates"
        );
        assert!(
            index_html.contains("cmd_apply_recall_window_layout"),
            "Recall frontend should call the guarded native layout command"
        );
        assert!(
            !index_html.contains("currentWindow.setSize("),
            "direct JS setSize on the long-lived main WebView can crash WebKit during frame updates"
        );
        assert!(
            !index_html.contains("currentWindow.setPosition("),
            "direct JS setPosition on the long-lived main WebView can crash WebKit during frame updates"
        );
        for permission in [
            "core:window:allow-set-focus",
            "core:window:allow-set-size",
            "core:window:allow-set-position",
            "core:window:allow-outer-position",
            "core:window:allow-outer-size",
        ] {
            assert!(
                !capabilities.contains(permission),
                "frontend windows should not have {} while native commands own main-window frame updates",
                permission
            );
        }
    }

    #[test]
    fn dictation_overlay_lifecycle_uses_destroy_for_same_label_rebuilds() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let commands_rs = std::fs::read_to_string(format!("{}/src/commands.rs", manifest))
            .expect("failed to read commands.rs");

        assert!(
            commands_rs.contains("get_webview_window(\"dictation-overlay\")")
                && commands_rs.contains("win.destroy().ok()"),
            "replacing an existing dictation overlay should destroy, not close, the old WebView"
        );
        assert!(
            !commands_rs.contains("window.close()"),
            "dictation overlay lifecycle should not queue async WebView close during teardown"
        );
    }

    #[test]
    fn dictation_overlay_first_frame_is_truthful_and_state_is_replayable() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let commands_rs = std::fs::read_to_string(format!("{}/src/commands.rs", manifest))
            .expect("failed to read commands.rs");
        let overlay =
            std::fs::read_to_string(format!("{}/../src/dictation-overlay.html", manifest))
                .expect("failed to read dictation overlay");

        assert!(
            !overlay.contains("Loading model"),
            "routine startup must not imply a warm model is loading"
        );
        assert!(
            overlay.contains("class=\"pill compact busy\"")
                && overlay.contains("id=\"label\"></span>")
                && !overlay.contains("Preparing dictation")
                && !overlay.contains("preparationTimer"),
            "the first frame may be neutral, but routine startup must not expose internal preparation phases"
        );
        assert!(
            overlay.contains("listen('dictation:overlay'")
                && overlay.contains("cmd_dictation_overlay_ready")
                && overlay.contains("snapshot.revision <= overlayRevision"),
            "the overlay should reconcile live events with a revisioned ready-time snapshot"
        );
        assert!(
            commands_rs.contains("publish_dictation_overlay_state(app, \"starting\")")
                && commands_rs.contains("snapshot.advance(state, capture_style)")
                && commands_rs.contains("app.emit(\"dictation:overlay\", snapshot)")
                && commands_rs.contains("DictationEvent::PartialText(_) => \"\"")
                && commands_rs.contains(
                    "Start microphone initialization before constructing the overlay"
                ),
            "the backend should start capture early and own replayable overlay state before creating the WebView"
        );
    }

    #[test]
    fn dictation_gestures_silence_and_cancel_have_distinct_contracts() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let commands_rs = std::fs::read_to_string(format!("{}/src/commands.rs", manifest))
            .expect("failed to read commands.rs");
        let shortcuts_rs = std::fs::read_to_string(format!("{}/src/shortcut_manager.rs", manifest))
            .expect("failed to read shortcut_manager.rs");
        let overlay =
            std::fs::read_to_string(format!("{}/../src/dictation-overlay.html", manifest))
                .expect("failed to read dictation overlay");

        assert!(
            shortcuts_rs.contains("StateMachineAction::Lock")
                && commands_rs.contains("lock_active_dictation_capture")
                && overlay.contains("Release to finish")
                && overlay.contains("Tap again to finish"),
            "a quick release must visibly latch the running hold capture into locked mode"
        );
        assert!(
            commands_rs.contains("auto_stop_on_silence: capture_style.is_none()"),
            "shortcut-owned hold and locked sessions must end by gesture, not ordinary silence"
        );
        assert!(
            commands_rs.contains("config.dictation.accumulate = true")
                && overlay.contains("cmd_cancel_dictation")
                && !overlay.contains("mic silent, check input device"),
            "desktop results must remain buffered for Escape discard, while low audio stays neutral"
        );
        assert!(
            shortcuts_rs.contains("HotkeyEvent::Cancel")
                && shortcuts_rs.contains("dictation_cancel_flag.store(true"),
            "the native macOS event tap should route cross-app Escape into true cancellation"
        );
    }

    #[test]
    fn routine_audio_capture_is_calm_and_error_red_stays_exceptional() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let index_html = std::fs::read_to_string(format!("{}/../src/index.html", manifest))
            .expect("failed to read desktop frontend");
        let overlay =
            std::fs::read_to_string(format!("{}/../src/dictation-overlay.html", manifest))
                .expect("failed to read dictation overlay");
        let recording_css = index_html
            .split("/* ── Recording bar ── */")
            .nth(1)
            .and_then(|tail| tail.split("/* ── Processing bar ── */").next())
            .expect("recording CSS should be extractable");
        let overlay_dot_css = overlay
            .split("/* Status dot */")
            .nth(1)
            .and_then(|tail| tail.split("/* Spinner */").next())
            .expect("dictation status-dot CSS should be extractable");

        assert!(
            recording_css.contains("var(--capture)")
                && recording_css.contains("var(--capture-tint-soft)")
                && recording_css.contains("var(--capture-border)"),
            "routine meeting capture should use the dedicated calm capture tokens"
        );
        assert!(
            !recording_css.contains("var(--red)") && !recording_css.contains("recording-breathe"),
            "routine meeting capture should not borrow error red or redundant breathing motion"
        );
        assert!(
            index_html.contains(
                ".recall-phase-dot.listening {\n      background: var(--capture);",
            ) && index_html.contains(
                ".recall-phase-label.listening {\n      color: var(--capture);",
            ) && index_html.contains(
                "background: var(--capture-tint);\n      color: var(--capture);",
            ) && index_html.contains(
                "html[data-platform=\"macos\"] .header .status-pill.recording {\n      background: var(--capture);",
            ),
            "compact recorder states should share the same capture semantics"
        );
        assert!(
            overlay_dot_css.contains(".dot.capture")
                && overlay_dot_css.contains("var(--capture)")
                && !overlay_dot_css.contains("var(--red)"),
            "routine dictation activity should use capture blue, not error red"
        );
        assert!(
            overlay.contains("class=\"pill compact busy\"")
                && overlay.contains("class=\"busy-mark\" aria-hidden=\"true\"")
                && overlay.contains("indicator.className = 'dot capture blink'")
                && overlay.contains("indicator.className = 'dot capture'"),
            "dictation startup should remain neutral until active capture is confirmed"
        );
    }

    #[test]
    fn dictation_insertion_fallback_is_calm_truthful_and_actionable() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let overlay =
            std::fs::read_to_string(format!("{}/../src/dictation-overlay.html", manifest))
                .expect("failed to read dictation overlay");
        let commands_rs = std::fs::read_to_string(format!("{}/src/commands.rs", manifest))
            .expect("failed to read desktop commands");
        let insertion_rs = std::fs::read_to_string(format!("{}/src/text_insertion.rs", manifest))
            .expect("failed to read text insertion");
        let permissions_rs = std::fs::read_to_string(format!(
            "{}/../../crates/core/src/macos_permissions.rs",
            manifest
        ))
        .expect("failed to read macOS permission contract");

        assert!(commands_rs.contains("\"activeLabel\": \"copy only\""));
        assert!(
            overlay.contains("return earlyInsertionFallback ? 'Copy only' : ''")
                && overlay.contains("pill.classList.add('capture-warning')")
                && overlay.contains("'Copied · typing needs setup'")
                && overlay.contains("permissionButton.classList.remove('hidden')")
                && overlay.contains("cmd_show_dictation_permission_help"),
            "the overlay should present a calm preserved-copy outcome and return to scoped recovery"
        );
        assert!(
            overlay.contains("if (earlyInsertionFallback && insertionSettingsUrl)")
                && overlay.contains("pill.classList.add('error');"),
            "only the known safe-copy fallback should avoid true error styling"
        );
        assert!(
            insertion_rs.contains("The attempted operation is the")
                && !insertion_rs.contains(
                    "if !minutes_core::hotkey_macos::is_accessibility_trusted()"
                )
                && insertion_rs.contains("Type at cursor is not supported on Windows yet")
                && !permissions_rs.contains("Typing dictation at the cursor requires Accessibility")
                && permissions_rs.contains("meeting recording and dictation still work"),
            "insertion should attempt macOS automation without a mismatched AX preflight and keep platform claims honest"
        );
        assert!(
            commands_rs.contains("window.__minutesDictationFocusTarget = document.activeElement")
                && commands_rs.contains("target.focus({ preventScroll: true })"),
            "self-app dictation must restore the exact focused DOM control, not only the Minutes process"
        );
        assert!(
            insertion_rs.contains("dictation pasted but clipboard restore failed")
                && insertion_rs.contains("log_error(\"dictation_paste\""),
            "clipboard cleanup must be secondary to delivered paste and real paste failures must be durable"
        );

        let index_html = std::fs::read_to_string(format!("{}/../src/index.html", manifest))
            .expect("failed to read desktop UI");
        assert!(
            index_html.contains("Set up Type at cursor")
                && index_html.contains("Only needed for fn or Caps Lock")
                && index_html.contains("Optional for dictation")
                && index_html.contains("macOS asks when Minutes first sends the paste shortcut")
                && index_html.contains("recheckButton.textContent = 'Recheck'")
                && index_html.contains("minutes.dictationPermissionNudgeVersion"),
            "dictation permission setup must remain contextual, capability-specific, recheckable, and deduplicated"
        );
    }

    #[test]
    fn dev_installer_cannot_validate_a_stale_running_app() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let installer =
            std::fs::read_to_string(format!("{}/../../scripts/install-dev-app.sh", manifest))
                .expect("failed to read dev installer");
        let diagnostic = std::fs::read_to_string(format!(
            "{}/../../scripts/diagnose-desktop-hotkey.sh",
            manifest
        ))
        .expect("failed to read desktop hotkey diagnostic");
        let main_rs = std::fs::read_to_string(format!("{}/src/main.rs", manifest))
            .expect("failed to read desktop main source");

        assert!(
            installer.contains("stop_idle_installed_dev_app\n  rm -rf \"$INSTALL_APP\""),
            "the old process must stop immediately before replacement"
        );
        assert!(
            installer.contains("open -a \"$INSTALL_APP\"\n  verify_fresh_installed_dev_process"),
            "fresh-process verification must immediately follow launch"
        );
        assert!(
            installer.contains("installed_dev_work_is_active")
                && installer.contains("\"$installed_cli\" status 2>/dev/null")
                && installer.contains("recording or processing"),
            "installer must refuse to interrupt active work"
        );
        assert!(
            !installer.contains("\"$installed_cli\" status --json"),
            "the bundled CLI status command emits JSON without a trailing --json flag"
        );
        assert!(
            diagnostic.contains("APP_EXECUTABLE=\"$APP_PATH/Contents/MacOS/minutes-app\"")
                && diagnostic.contains("\"$APP_EXECUTABLE\" \"${DIAGNOSTIC_ARGS[@]}\"")
                && !diagnostic.contains("open -n"),
            "the diagnostic must execute the installed signed binary directly instead of creating a misleading LaunchServices process"
        );
        assert!(
            diagnostic.contains("KEYCODE=\"${2:-}\"")
                && diagnostic.contains("if [[ -n \"$KEYCODE\" ]]")
                && main_rs.contains("config.dictation.hotkey_keycode"),
            "the installed diagnostic must probe the configured native shortcut instead of silently defaulting to Caps Lock"
        );
    }

    #[test]
    fn dictation_overlay_success_is_not_terminal_dismiss() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let overlay =
            std::fs::read_to_string(format!("{}/../src/dictation-overlay.html", manifest))
                .expect("failed to read dictation overlay");
        let checkpoint_guard = overlay
            .split("function renderOverlaySnapshot(snapshot) {")
            .nth(1)
            .and_then(|tail| {
                tail.split("const stateChanged = state !== lastState;")
                    .next()
            })
            .expect("snapshot checkpoint guard should be extractable");

        assert!(
            checkpoint_guard.contains("if (state === 'success') return;"),
            "per-utterance success must preserve the current listening presentation"
        );
        assert!(
            !checkpoint_guard.contains("scheduleDismiss")
                && !checkpoint_guard.contains("dismiss()")
                && !checkpoint_guard.contains("playCue("),
            "per-utterance success must not dismiss or play completion feedback"
        );
        assert!(
            overlay.contains("if (!isTerminalState(state))")
                && overlay.contains("cancelDismissTimer();"),
            "non-terminal state changes should cancel any pending terminal dismiss timer"
        );
    }

    #[test]
    fn dictation_overlay_model_missing_recovery_is_reachable() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let commands_rs = std::fs::read_to_string(format!("{}/src/commands.rs", manifest))
            .expect("failed to read commands.rs");
        let overlay =
            std::fs::read_to_string(format!("{}/../src/dictation-overlay.html", manifest))
                .expect("failed to read dictation overlay");

        assert!(
            commands_rs.contains("DictationEvent::ModelMissing { .. } => \"model-missing\"")
                && commands_rs.contains("\"dictation:model-missing\""),
            "core model-missing events should reach the overlay as state and detail payloads"
        );
        assert!(
            overlay.contains("case 'model-missing':")
                && overlay.contains("Dictation model not installed")
                && overlay.contains("cmd_download_model")
                && overlay.contains("listen('download-model'"),
            "the recovery UI should expose one-click download and progress handling"
        );
    }

    #[test]
    fn dictation_overlay_interrupted_audio_recovery_is_reachable() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let commands_rs = std::fs::read_to_string(format!("{}/src/commands.rs", manifest))
            .expect("failed to read commands.rs");
        let overlay =
            std::fs::read_to_string(format!("{}/../src/dictation-overlay.html", manifest))
                .expect("failed to read dictation overlay");

        assert!(
            commands_rs.contains("publish_dictation_overlay_state(&app_clone, \"recoverable\")")
                && commands_rs.contains("emit(\"dictation:recovery\"")
                && commands_rs.contains("adopt_orphaned_dictation_audio"),
            "interrupted and crash-left audio should become a visible recovery record"
        );
        assert!(
            overlay.contains("case 'recoverable':")
                && overlay.contains("Your words are safe")
                && overlay.contains("cmd_reprocess_dictation")
                && overlay.contains("Audio is still safe"),
            "the overlay should offer a calm retry without implying the saved audio was lost"
        );
    }

    #[test]
    fn dictation_overlay_reduced_motion_disables_animations() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let overlay =
            std::fs::read_to_string(format!("{}/../src/dictation-overlay.html", manifest))
                .expect("failed to read dictation overlay");

        assert!(
            overlay.contains("@media (prefers-reduced-motion: reduce)"),
            "dictation overlay must honor reduced motion"
        );
        for selector in [
            ".pill.dismissing",
            ".dot.blink",
            ".spinner",
            ".waveform.processing .bar",
            ".silence-bar",
            ".soft-swap",
        ] {
            assert!(
                overlay.contains(selector),
                "reduced-motion block should cover {selector}"
            );
        }
        assert!(
            overlay.contains("animation: none !important")
                && overlay.contains("transition: none !important"),
            "reduced-motion block should effectively disable animation and transition effects"
        );
    }

    #[test]
    fn dictation_hud_is_movable_quiet_and_respects_sound_preference() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let commands_rs = std::fs::read_to_string(format!("{}/src/commands.rs", manifest))
            .expect("failed to read commands.rs");
        let overlay =
            std::fs::read_to_string(format!("{}/../src/dictation-overlay.html", manifest))
                .expect("failed to read dictation overlay");

        for contract in [
            ".focusable(false)",
            "dictation_hud_anchor_position",
            "cmd_remember_dictation_hud_position",
            "startDragging()",
        ] {
            assert!(
                commands_rs.contains(contract) || overlay.contains(contract),
                "dictation HUD must preserve movable non-activating contract: {contract}"
            );
        }
        assert!(overlay.contains("role=\"group\"") && overlay.contains("id=\"announcement\""));
        assert!(overlay.contains("function announceState(state)"));
        assert!(
            !overlay.contains("id=\"pill\" role=\"status\""),
            "rapid visual updates must not all be exposed as live announcements"
        );
        assert!(
            overlay.contains("minutes.playCaptureCues")
                && overlay.contains("if (!cuesEnabled) return"),
            "the overlay must honor the shared sound-cue preference"
        );
    }

    #[test]
    fn dictation_settings_keep_routine_choices_out_of_advanced() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let index = std::fs::read_to_string(format!("{}/../src/index.html", manifest))
            .expect("failed to read index.html");
        let dictation = index
            .split("<!-- Dictation -->")
            .nth(1)
            .and_then(|tail| tail.split("id=\"panel-ai\"").next())
            .expect("dictation settings section should be extractable");
        let (before_advanced, rest) = dictation
            .split_once("<details class=\"settings-advanced\">")
            .expect("dictation settings should have an Advanced disclosure");
        let (advanced, after_advanced) = rest
            .split_once("</details>")
            .expect("Advanced disclosure should be bounded");
        let routine = format!("{before_advanced}{after_advanced}");

        for id in [
            "settings-dictation-destination",
            "settings-dictation-writing-style",
            "settings-dictation-microphone",
            "settings-dictation-history-policy",
            "settings-dictation-recents",
        ] {
            assert!(routine.contains(id), "routine settings should contain {id}");
            assert!(
                !advanced.contains(id),
                "routine settings must stay outside Advanced: {id}"
            );
        }
        for id in [
            "settings-dictation-model",
            "settings-dictation-voice-commands",
            "settings-dictation-daily-note",
            "settings-dictation-silence",
        ] {
            assert!(
                advanced.contains(id),
                "Advanced settings should contain {id}"
            );
        }
    }

    #[test]
    fn copilot_hud_reuses_the_non_activating_overlay_contract() {
        let manifest = env!("CARGO_MANIFEST_DIR");
        let commands_rs = std::fs::read_to_string(format!("{}/src/commands.rs", manifest))
            .expect("failed to read commands.rs");
        let hud = std::fs::read_to_string(format!("{}/../src/copilot-hud.html", manifest))
            .expect("failed to read Coach HUD");

        for contract in [
            "get_webview_window(\"copilot-hud\")",
            "WebviewUrl::App(\"copilot-hud.html\".into())",
            ".decorations(false)",
            ".transparent(true)",
            ".content_protected(true)",
            ".always_on_top(true)",
            ".focused(false)",
            ".focusable(false)",
            ".skip_taskbar(true)",
        ] {
            assert!(
                commands_rs.contains(contract),
                "Coach HUD must preserve overlay contract: {contract}"
            );
        }
        for state in [
            "Arming",
            "Listening",
            "Thinking",
            "Nudge",
            "Paused",
            "Degraded",
        ] {
            assert!(hud.contains(state), "HUD must name the {state} state");
        }
        assert!(hud.contains("id=\"nudge-text\""));
        assert!(hud.contains("@media (prefers-reduced-motion: reduce)"));
    }

    #[test]
    fn voice_hud_stays_protected_when_screen_sharing_is_enabled() {
        for hidden in [false, true] {
            assert!(crate::commands::content_protection_for_window(
                crate::voice_hud::LABEL,
                hidden
            ));
        }
    }

    #[test]
    fn copilot_hud_privacy_is_independent_of_the_global_toggle() {
        assert!(crate::commands::content_protection_for_window(
            "copilot-hud",
            false
        ));
        assert!(crate::commands::content_protection_for_window(
            "copilot-hud",
            true
        ));
        assert!(!crate::commands::content_protection_for_window(
            "main", false
        ));
        assert!(crate::commands::content_protection_for_window("main", true));
    }

    #[test]
    fn idle_when_all_flags_false() {
        assert_eq!(
            derive_tray_activity(snap(false, false, false)),
            TrayActivity::Idle
        );
    }

    #[test]
    fn recording_takes_priority_over_live_and_dictation() {
        // Recording > Live > Dictation. The acquisition gates are
        // check-then-CAS across separate atomics, so concurrent starts
        // can land in a transient double-true state until the loser's
        // session fails at the PID/flock layer in core and its RAII
        // guard re-syncs the tray. `recording_active` can also be true
        // from an external CLI PID independent of the in-app flags. In
        // any drift scenario the tray must render deterministically.
        assert_eq!(
            derive_tray_activity(snap(true, true, true)),
            TrayActivity::Recording
        );
        assert_eq!(
            derive_tray_activity(snap(true, false, true)),
            TrayActivity::Recording
        );
        assert_eq!(
            derive_tray_activity(snap(true, true, false)),
            TrayActivity::Recording
        );
    }

    #[test]
    fn live_beats_dictation_when_recording_is_false() {
        assert_eq!(
            derive_tray_activity(snap(false, true, true)),
            TrayActivity::Live
        );
        assert_eq!(
            derive_tray_activity(snap(false, true, false)),
            TrayActivity::Live
        );
    }

    #[test]
    fn dictation_when_only_dictation_set() {
        assert_eq!(
            derive_tray_activity(snap(false, false, true)),
            TrayActivity::Dictation
        );
    }

    #[test]
    fn copilot_is_the_activity_only_when_no_capture_mode_is_active() {
        assert_eq!(
            derive_tray_activity(snap_with_copilot(false, false, false, true)),
            TrayActivity::Copilot
        );
        assert_eq!(
            derive_tray_activity(snap_with_copilot(true, false, false, true)),
            TrayActivity::Recording
        );
        assert_eq!(
            derive_tray_activity(snap_with_copilot(false, true, false, true)),
            TrayActivity::Live
        );
        assert_eq!(
            derive_tray_activity(snap_with_copilot(false, false, true, true)),
            TrayActivity::Dictation
        );
    }

    #[test]
    fn voice_reports_itself_and_outranks_coach() {
        let snap = |voice: bool, copilot: bool| TrayStateSnapshot {
            recording: false,
            live: false,
            dictation: false,
            copilot,
            voice,
        };
        assert_eq!(derive_tray_activity(snap(true, false)), TrayActivity::Voice);
        // Voice owns the microphone for a live conversation, so it is the more
        // specific thing to report if both are somehow on.
        assert_eq!(derive_tray_activity(snap(true, true)), TrayActivity::Voice);
        assert_eq!(
            derive_tray_activity(snap(false, true)),
            TrayActivity::Copilot
        );
        // Voice grays out the capture controls, unlike Coach. Not because it
        // owns capture, but because starting a recording during a voice session
        // is refused, and an enabled menu item that is going to be refused lies
        // about what clicking it does.
        assert!(TrayActivity::Voice.blocks_capture_controls());
        assert!(!TrayActivity::Copilot.blocks_capture_controls());
        assert!(TrayActivity::Voice.is_active());
    }

    #[test]
    fn every_active_tray_activity_has_a_tray_stop_path() {
        // An activity that `is_active()` enables the tray Stop item and gives
        // it that activity's label. If the "stop" arm does not also route it,
        // Stop reads "Close Voice" and does nothing at all when clicked, which
        // is exactly what shipped in the first draft of this change.
        //
        // The match below is exhaustive on purpose: a new TrayActivity variant
        // will not compile until someone answers "how does Stop stop it?".
        let manifest = env!("CARGO_MANIFEST_DIR");
        let main_rs = std::fs::read_to_string(format!("{}/src/main.rs", manifest))
            .expect("failed to read main.rs");
        let start = main_rs
            .find("\"stop\" => {")
            .expect("tray stop handler not found");
        let end = main_rs[start..]
            .find("\"mic-mute-toggle\" => {")
            .expect("tray handler arms not found in the expected order")
            + start;
        let stop_arm = &main_rs[start..end];

        for activity in [
            TrayActivity::Idle,
            TrayActivity::Recording,
            TrayActivity::Live,
            TrayActivity::Dictation,
            TrayActivity::Copilot,
            TrayActivity::Voice,
        ] {
            let routed_by = match activity {
                TrayActivity::Idle => None,
                TrayActivity::Recording => Some("recording_was_active"),
                TrayActivity::Live => Some("live_active"),
                TrayActivity::Dictation => Some("dictation_was_active"),
                TrayActivity::Copilot => Some("copilot_was_active"),
                TrayActivity::Voice => Some("voice_was_active"),
            };
            assert_eq!(
                routed_by.is_some(),
                activity.is_active(),
                "{:?} claims to be active but names no stop route (or vice versa)",
                activity
            );
            if let Some(flag) = routed_by {
                assert!(
                    stop_arm.contains(flag),
                    "the tray Stop handler never checks {}, so {:?} would leave Stop \
                     enabled and labelled while doing nothing",
                    flag,
                    activity
                );
            }
        }
    }

    #[test]
    fn is_active_only_for_non_idle() {
        assert!(!TrayActivity::Idle.is_active());
        assert!(TrayActivity::Recording.is_active());
        assert!(TrayActivity::Live.is_active());
        assert!(TrayActivity::Dictation.is_active());
        assert!(TrayActivity::Copilot.is_active());
        assert!(!TrayActivity::Copilot.blocks_capture_controls());
    }

    #[test]
    fn stop_label_per_activity() {
        // Idle keeps the construction-time label so the menu reads "Stop
        // Recording" before any session starts; the active states each
        // disambiguate which flow Stop will target.
        assert_eq!(TrayActivity::Idle.stop_label(), "Stop Recording");
        assert_eq!(TrayActivity::Recording.stop_label(), "Stop Recording");
        assert_eq!(TrayActivity::Live.stop_label(), "Stop Live Transcript");
        assert_eq!(TrayActivity::Dictation.stop_label(), "Stop Dictation");
        assert_eq!(TrayActivity::Copilot.stop_label(), "Stop Coach");
    }

    #[test]
    fn palette_source_per_activity() {
        assert_eq!(TrayActivity::Idle.palette_source(), "idle");
        assert_eq!(TrayActivity::Recording.palette_source(), "recording");
        assert_eq!(TrayActivity::Live.palette_source(), "live-transcript");
        assert_eq!(TrayActivity::Dictation.palette_source(), "dictation");
        assert_eq!(TrayActivity::Copilot.palette_source(), "copilot");
    }

    #[test]
    fn icon_bytes_pick_appearance_variant() {
        // Idle uses the templated tray icon regardless of appearance.
        let idle_light = TrayActivity::Idle.icon_bytes(TrayAppearance::Light);
        let idle_dark = TrayActivity::Idle.icon_bytes(TrayAppearance::Dark);
        assert_eq!(idle_light, idle_dark);

        // Active states must pick distinct bytes per appearance so the
        // M is legible on both light and dark menu bars. Compare slice
        // contents (not pointer identity) so the test fails if a future
        // refactor inadvertently routes both arms to the same PNG.
        let rec_light = TrayActivity::Recording.icon_bytes(TrayAppearance::Light);
        let rec_dark = TrayActivity::Recording.icon_bytes(TrayAppearance::Dark);
        assert_ne!(rec_light, rec_dark);

        let live_light = TrayActivity::Live.icon_bytes(TrayAppearance::Light);
        let live_dark = TrayActivity::Live.icon_bytes(TrayAppearance::Dark);
        assert_ne!(live_light, live_dark);

        // Coach reuses the live-listening asset while still participating as
        // its own centrally-derived activity.
        let copilot_light = TrayActivity::Copilot.icon_bytes(TrayAppearance::Light);
        let copilot_dark = TrayActivity::Copilot.icon_bytes(TrayAppearance::Dark);
        assert_eq!(copilot_light, live_light);
        assert_eq!(copilot_dark, live_dark);

        // Dictation reuses the recording asset (no dedicated dictation
        // icon — out of scope for this commit). Same bytes per appearance
        // as recording, distinct across appearance variants.
        let dict_light = TrayActivity::Dictation.icon_bytes(TrayAppearance::Light);
        let dict_dark = TrayActivity::Dictation.icon_bytes(TrayAppearance::Dark);
        assert_eq!(dict_light, rec_light);
        assert_eq!(dict_dark, rec_dark);
        assert_ne!(dict_light, dict_dark);

        // All assets are valid PNGs (magic bytes 89 50 4E 47 0D 0A 1A 0A).
        // If a future asset substitution swaps in the wrong format this
        // catches it before runtime.
        for bytes in [
            idle_light,
            rec_light,
            rec_dark,
            live_light,
            live_dark,
            copilot_light,
            copilot_dark,
            dict_light,
            dict_dark,
        ] {
            assert!(
                bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                "tray icon asset is not a valid PNG"
            );
        }
    }

    #[test]
    fn appearance_from_theme_maps_dark_only_to_dark() {
        // Tauri Theme is non-exhaustive (Light / Dark / future). Anything
        // other than Dark resolves to Light — the active-state assets
        // were originally designed for light menu bars (commit 2c9d26d),
        // so a future variant defaults to the lower-risk choice.
        assert_eq!(
            TrayAppearance::from_theme(tauri::Theme::Light),
            TrayAppearance::Light
        );
        assert_eq!(
            TrayAppearance::from_theme(tauri::Theme::Dark),
            TrayAppearance::Dark
        );
    }
}

#[cfg(test)]
mod window_state_save_tests {
    use super::{on_event_loop_thread, EVENT_LOOP_THREAD};

    /// #1358: a background thread called `save_window_state`, which holds the
    /// plugin's cache lock while it waits on the event loop for window
    /// geometry, while the event loop waited on that lock in the plugin's
    /// close/move handler. Every save must go through the event-loop helper.
    #[test]
    fn window_state_is_only_saved_through_the_event_loop_helper() {
        let source = include_str!("main.rs");
        let production = source
            .split_once("\n#[cfg(test)]\nmod ")
            .expect("tests follow production code")
            .0;
        let helper = production
            .split_once("fn persist_window_state_on_event_loop(")
            .expect("event-loop save helper exists")
            .1
            .split_once("\n}\n")
            .expect("helper body ends")
            .0;
        let direct_calls = production
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .filter(|line| {
                line.contains("persist_window_state(") && !line.contains("fn persist_window_state(")
            })
            .count();
        let helper_calls = helper.matches("persist_window_state(").count();
        assert_eq!(
            direct_calls, helper_calls,
            "persist_window_state may only be called inside persist_window_state_on_event_loop"
        );
        assert_eq!(helper_calls, 2, "direct path and queued path");
        assert_eq!(
            production.matches("save_window_state(").count(),
            1,
            "only persist_window_state may call the plugin's save_window_state"
        );
    }

    #[test]
    fn only_the_recorded_event_loop_thread_counts() {
        let _ = EVENT_LOOP_THREAD.set(std::thread::current().id());
        let recorded = *EVENT_LOOP_THREAD.get().unwrap();
        assert_eq!(
            on_event_loop_thread(),
            recorded == std::thread::current().id()
        );
        let other = std::thread::spawn(on_event_loop_thread).join().unwrap();
        assert!(!other, "a spawned thread is never the event loop");
    }

    #[test]
    fn fullscreen_exit_tracker_arms_only_on_fullscreen_to_windowed_and_ignores_synthetic_nudges() {
        use super::{
            compute_redraw_nudge_width, should_restore_after_nudge, FullscreenExitAction,
            FullscreenExitRedrawTracker,
        };

        let mut tracker = FullscreenExitRedrawTracker::default();
        // Normal windowed resizes must never arm a redraw nudge.
        assert_eq!(tracker.observe(false, true), FullscreenExitAction::None);
        assert!(!tracker.is_exit_pending());
        assert!(!tracker.begin_nudge_if_pending());

        // Entering fullscreen records state without scheduling an exit nudge.
        assert_eq!(tracker.observe(true, true), FullscreenExitAction::None);
        assert!(!tracker.is_exit_pending());

        // Exiting fullscreen schedules the settle timer; follow-up animation
        // resizes refresh it, while Moves do not re-arm after exit settled.
        assert_eq!(
            tracker.observe(false, true),
            FullscreenExitAction::ScheduleRedraw
        );
        assert!(tracker.is_exit_pending());
        assert_eq!(
            tracker.observe(false, true),
            FullscreenExitAction::ScheduleRedraw
        );

        // Re-entering fullscreen before settle cancels the pending exit nudge.
        assert_eq!(tracker.observe(true, true), FullscreenExitAction::None);
        assert!(!tracker.is_exit_pending());
        assert!(!tracker.begin_nudge_if_pending());

        // Exit via Moved (e.g. if final post-Space event is Moved) still arms.
        assert_eq!(
            tracker.observe(false, false),
            FullscreenExitAction::ScheduleRedraw
        );
        assert!(tracker.begin_nudge_if_pending());
        assert!(!tracker.begin_nudge_if_pending());

        // Synthetic nudge resizes are ignored so they never loop or dirty state.
        assert_eq!(
            tracker.observe(false, true),
            FullscreenExitAction::IgnoreSynthetic
        );
        tracker.finish_nudge();
        assert_eq!(tracker.observe(false, true), FullscreenExitAction::None);

        // Width nudge stays inside bounds and respects manual user drags.
        assert_eq!(compute_redraw_nudge_width(1120.0, 460.0), 1119.0);
        assert_eq!(compute_redraw_nudge_width(460.0, 460.0), 461.0);
        assert!(should_restore_after_nudge(1119.0, 720.0, 1119.0, 720.0));
        assert!(!should_restore_after_nudge(1050.0, 720.0, 1119.0, 720.0));
    }
}

#[cfg(test)]
mod relaunch_tests {
    use super::enclosing_app_bundle;
    use std::path::{Path, PathBuf};

    /// On 2026-11-09, a real 0.32.1 -> 0.33.0 update erased the preferred
    /// position, while normal quit/reopen retained it (#1299 follow-up).
    /// Restart must use the same process-only cleanup as normal quit: removing
    /// the live NSStatusItem explicitly makes AppKit delete its position.
    #[test]
    fn macos_restart_does_not_remove_the_status_item_before_exit() {
        let source = include_str!("main.rs");
        let restart = source
            .split_once("fn restart_macos_without_destructors(")
            .expect("macOS restart entry exists")
            .1
            .split_once("/// The `.app` bundle")
            .expect("bundle helper follows macOS restart")
            .0;
        let active_lines = restart
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !active_lines.contains(".cleanup_before_exit("),
            "macOS restart must not explicitly remove the status item and erase its position"
        );
        assert!(active_lines.contains("cleanup_before_process_exit(app)"));
        assert!(active_lines.contains("relaunch_and_exit(&env, binary)"));
    }

    #[test]
    fn finds_the_app_bundle_around_the_binary() {
        assert_eq!(
            enclosing_app_bundle(Path::new(
                "/Applications/Minutes.app/Contents/MacOS/minutes-app"
            )),
            Some(PathBuf::from("/Applications/Minutes.app"))
        );
        assert_eq!(
            enclosing_app_bundle(Path::new("/Users/x/target/release/minutes-app")),
            None
        );
    }
}

#[cfg(test)]
mod app_menu_accelerator_tests {
    /// Menus outside the macOS-only app menu build on Windows and Linux too.
    /// A bare `Cmd` modifier there fails menu construction, so the app never
    /// starts (#1322). Those menus must spell it `CmdOrCtrl`.
    #[test]
    fn cross_platform_menus_do_not_use_a_mac_only_modifier() {
        let source = include_str!("main.rs");
        let start = source
            .find("fn build_app_menu(")
            .expect("build_app_menu exists");
        let body_len = source[start + 1..]
            .find("\nfn ")
            .expect("a function follows build_app_menu");
        let body = &source[start..start + 1 + body_len];
        let mac_menu_start = body
            .find("let app_menu = {")
            .expect("macOS app menu block exists");
        let mac_menu_end = body
            .find("let file_menu = {")
            .expect("File menu follows the macOS app menu");
        let cross_platform = format!("{}{}", &body[..mac_menu_start], &body[mac_menu_end..]);
        let bare_cmd = concat!("\"", "Cmd+");
        assert!(
            !cross_platform.contains(bare_cmd),
            "a menu that also builds on Windows/Linux uses a bare Cmd accelerator; use CmdOrCtrl"
        );
    }
}

#[cfg(test)]
mod recall_menu_tests {
    #[test]
    fn close_shortcut_routes_through_recall_without_a_competing_predefined_accelerator() {
        let source = include_str!("main.rs");
        let menu = source
            .split("fn build_app_menu(")
            .nth(1)
            .unwrap()
            .split("fn notify_update_available(")
            .next()
            .unwrap();
        assert!(menu.contains("CmdOrCtrl+W"));
        assert!(!menu.contains(".close_window()"));
        let panel = include_str!("../../src/index.html");
        assert!(panel.contains("minutes://close-context"));
        assert!(panel.contains("await recallTabsController.closeFromShortcut()"));
    }
}
