// Modified for Mouban (2026): independent branding, desktop companion, reminder interaction and startup reliability.
use log::{error, info};
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Manager, WebviewWindowBuilder};

static CREATION_STARTED: AtomicBool = AtomicBool::new(false);
static READY: AtomicBool = AtomicBool::new(false);
static SHOW_REQUESTED: AtomicBool = AtomicBool::new(false);

/// A shortcut or tray action can arrive while WebView2 is being initialized.
/// Remember that intent without entering any window APIs from its callback.
pub fn request_show() {
    SHOW_REQUESTED.store(true, Ordering::Release);
}

/// Native messages and IPC callbacks do not always wake MainEventsCleared.
/// Activate on a worker, outside the callback and any initialization lock.
pub fn request_show_from_callback(app: &AppHandle) {
    request_show();
    let app = app.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("mouban-show-window".into())
        .spawn(move || show_if_requested(&app))
    {
        error!("Cannot dispatch main window activation: {}", error);
    }
}

/// Start after the event loop is ready. On Windows, synchronous webview
/// construction inside an event handler can deadlock the WebView2 message pump.
pub fn create(app: AppHandle) {
    if CREATION_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }

    if let Err(error) = std::thread::Builder::new()
        .name("mouban-main-window".into())
        .spawn(move || {
            let Some(config) = app
                .config()
                .app
                .windows
                .iter()
                .find(|config| config.label == "main")
                .cloned()
            else {
                error!("Cannot create Mouban main window: main window configuration is missing");
                return;
            };

            info!("Creating Mouban main window on a worker thread");
            let window = match WebviewWindowBuilder::from_config(&app, &config)
                .and_then(|builder| builder.build())
            {
                Ok(window) => window,
                Err(error) => {
                    error!("Cannot create Mouban main window: {}", error);
                    return;
                }
            };

            let app_for_close = app.clone();
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    if let Some(window) = app_for_close.get_webview_window("main") {
                        if let Err(error) = window.hide() {
                            error!("Cannot hide Mouban main window: {}", error);
                        }
                    }
                }
            });

            // The registry can expose the window before build returns. Only
            // allow showing it after its close-to-tray handler is registered.
            READY.store(true, Ordering::Release);
            info!("Mouban main window is ready");
            // Construction can finish after this cycle's MainEventsCleared.
            // Wake a fresh cycle without showing the window from this callback.
            if let Err(error) = app.run_on_main_thread(|| {}) {
                error!("Cannot wake Mouban main window event loop: {}", error);
            }
        })
    {
        error!("Cannot start Mouban main window creation thread: {}", error);
    }
}

/// Called from MainEventsCleared or an activation worker, never from a native
/// window callback. Early requests stay pending until construction is complete.
pub fn show_if_requested(app: &AppHandle) {
    if !READY.load(Ordering::Acquire) || !SHOW_REQUESTED.load(Ordering::Acquire) {
        return;
    }
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if !SHOW_REQUESTED.swap(false, Ordering::AcqRel) {
        return;
    }

    if let Err(error) = window
        .show()
        .and_then(|_| window.unminimize())
        .and_then(|_| window.set_focus())
    {
        error!("Cannot show Mouban main window: {}", error);
    }
}
