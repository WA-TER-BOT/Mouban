// Modified for Mouban (2026): independent branding, desktop companion, reminder interaction and startup reliability.
use log::{error, info};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};

use crate::idle::{FullscreenTrigger, SkipRecord};

enum BreakWindowRequest {
    Manual,
    Prepared(FullscreenTrigger),
}

static BREAK_WINDOW_REQUEST: Mutex<Option<(AppHandle, BreakWindowRequest)>> = Mutex::new(None);
static BREAK_WINDOW_WORKER: AtomicBool = AtomicBool::new(false);
static BREAK_WINDOW: Mutex<Option<(u64, WebviewWindow)>> = Mutex::new(None);

/// Native callbacks only enqueue. One worker owns AI preparation and window
/// creation, so a second request never builds the same label concurrently.
pub fn request_manual_break(app: &AppHandle) {
    queue_break_window(app, BreakWindowRequest::Manual);
}

pub fn request_prepared_break(app: &AppHandle, request: FullscreenTrigger) {
    queue_break_window(app, BreakWindowRequest::Prepared(request));
}

fn queue_break_window(app: &AppHandle, request: BreakWindowRequest) {
    let mut pending = BREAK_WINDOW_REQUEST
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    // A late automatic reminder must not overwrite an explicit rest request.
    if !matches!(pending.as_ref(), Some((_, BreakWindowRequest::Manual)))
        || matches!(request, BreakWindowRequest::Manual)
    {
        *pending = Some((app.clone(), request));
    }
    if BREAK_WINDOW_WORKER.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Err(error) = std::thread::Builder::new()
        .name("mouban-rest-window".into())
        .spawn(run_break_window_worker)
    {
        BREAK_WINDOW_WORKER.store(false, Ordering::Release);
        error!("Cannot start rest window worker: {}", error);
    }
}

fn run_break_window_worker() {
    loop {
        let next = {
            let mut pending = BREAK_WINDOW_REQUEST
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match pending.take() {
                Some(request) => request,
                None => {
                    BREAK_WINDOW_WORKER.store(false, Ordering::Release);
                    return;
                }
            }
        };
        let (app, request) = next;
        let request = match request {
            BreakWindowRequest::Prepared(request) => request,
            BreakWindowRequest::Manual => {
                let session_id = crate::idle::start_manual_break();
                let eye_health = crate::idle::get_eye_health();
                let skip_count = crate::idle::get_skip_count();
                let severity = crate::idle::calculate_severity(skip_count, eye_health);
                let (ai_title, ai_main_text, ai_sub_text, ai_interaction) =
                    crate::idle::generate_ai_content(
                        &app,
                        severity,
                        eye_health,
                        skip_count,
                        crate::idle::get_continuous_work_seconds() / 60,
                    );
                FullscreenTrigger {
                    session_id,
                    forced: false,
                    severity,
                    eye_health,
                    skip_history: crate::idle::get_skip_history(),
                    total_skipped_seconds: crate::idle::get_total_skipped_seconds(),
                    ai_title,
                    ai_main_text,
                    ai_sub_text,
                    ai_interaction,
                }
            }
        };
        crate::idle::with_break_session(
            request.session_id,
            || {
                show_fullscreen_window(
                    &app,
                    request.session_id,
                    request.forced,
                    request.severity,
                    request.eye_health,
                    &request.skip_history,
                    request.total_skipped_seconds,
                    request.ai_title.as_deref(),
                    request.ai_main_text.as_deref(),
                    request.ai_sub_text.as_deref(),
                    request.ai_interaction.as_deref(),
                )
            },
            |window| discard_break_window(request.session_id, window),
        );
    }
}

fn discard_break_window(session_id: u64, window: WebviewWindow) {
    {
        let mut current = BREAK_WINDOW
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if current.as_ref().is_some_and(|(id, _)| *id == session_id) {
            current.take();
        }
    }
    let _ = window.destroy();
}

/// Simple base64url encode (no padding, URL-safe)
fn base64_encode(input: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(input.as_bytes())
}

pub fn setup_tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let quit = MenuItem::with_id(app, "quit", "退出程序", true, None::<&str>)?;
    let show = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "设置", true, None::<&str>)?;
    let pause = MenuItem::with_id(app, "pause", "暂停监控", true, None::<&str>)?;
    let rest = MenuItem::with_id(app, "rest", "给眼睛放个假", true, None::<&str>)?;
    let drink_water = MenuItem::with_id(app, "drink_water", "💧 已喝一杯水", true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;

    let menu = Menu::with_items(
        app,
        &[
            &pause,
            &rest,
            &drink_water,
            &sep1,
            &settings,
            &show,
            &sep2,
            &quit,
        ],
    )?;

    let _tray = TrayIconBuilder::with_id("main-tray")
        .tooltip("Mouban - 监控中 | 眼睛生命值: 100%")
        .icon(app.default_window_icon().unwrap().clone())
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id.as_ref() {
            "quit" => {
                info!("Quit requested from tray");
                app.exit(0);
            }
            "show" => {
                crate::main_window::request_show_from_callback(app);
            }
            "settings" => {
                crate::main_window::request_show_from_callback(app);
                let _ = app.emit("show-settings", ());
            }
            "pause" => {
                let app = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    match crate::idle::toggle_pause(&app) {
                        Ok(paused) => info!("Tray menu toggle pause: {}", paused),
                        Err(error) => error!("Failed to toggle pause: {}", error),
                    }
                });
            }
            "rest" => {
                request_manual_break(app);
            }
            "drink_water" => {
                let app = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    match crate::water::drink_one_cup(&app) {
                        Ok(status) => {
                            info!("Water recorded from tray: {}ml total", status.total_ml)
                        }
                        Err(error) => {
                            log::error!("Could not save water record from tray: {}", error)
                        }
                    }
                });
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                crate::main_window::request_show_from_callback(app);
            }
        })
        .build(app)?;

    info!("Tray icon created");
    Ok(())
}

/// Show the fullscreen break page with severity and eye health context.
pub fn show_fullscreen_window(
    app: &AppHandle,
    session_id: u64,
    forced: bool,
    severity: u32,
    eye_health: u32,
    skip_history: &[SkipRecord],
    total_skipped_seconds: u64,
    ai_title: Option<&str>,
    ai_main_text: Option<&str>,
    ai_sub_text: Option<&str>,
    ai_interaction: Option<&str>,
) -> Option<WebviewWindow> {
    let previous = BREAK_WINDOW
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    if let Some((previous_id, window)) = previous {
        if previous_id == session_id {
            let _ = window.show();
            let _ = window.set_focus();
            *BREAK_WINDOW
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some((session_id, window.clone()));
            return Some(window);
        }
        let _ = window.destroy();
    }
    // Destroy is queued. Wait on the worker until the old fixed label is gone.
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.get_webview_window("fullscreen").is_some() {
        if Instant::now() >= deadline || !crate::idle::is_current_break(session_id) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    let (theme_color, break_duration) = if let Some(state) = app.try_state::<crate::AppState>() {
        match state.config.try_lock() {
            Ok(config) => (config.theme_color.clone(), config.break_duration),
            Err(_) => {
                info!("Config lock busy, using defaults");
                ("#E8F4F8".to_string(), 30)
            }
        }
    } else {
        ("#E8F4F8".to_string(), 30)
    };

    // Serialize skip history for URL parameter
    let history_json = serde_json::to_string(skip_history).unwrap_or_else(|_| "[]".to_string());
    let history_encoded = base64_encode(&history_json);

    // Choose background color based on eye health
    let effective_theme = if eye_health <= 20 && !forced {
        "#FFF3E0".to_string()
    } else {
        theme_color.clone()
    };

    // Build URL with AI params
    let mut url = format!(
        "fullscreen.html?duration={}&theme={}&forced={}&severity={}&eye_health={}&skip_history={}&total_skipped={}&session_id={}",
        break_duration, urlencoding::encode(&effective_theme), forced, severity, eye_health,
        history_encoded,
        total_skipped_seconds, session_id
    );

    // Add AI parameters if available
    if let Some(title) = ai_title {
        url.push_str(&format!("&ai_title={}", urlencoding::encode(title)));
    }
    if let Some(main_text) = ai_main_text {
        url.push_str(&format!("&ai_main_text={}", urlencoding::encode(main_text)));
    }
    if let Some(sub_text) = ai_sub_text {
        url.push_str(&format!("&ai_sub_text={}", urlencoding::encode(sub_text)));
    }
    if let Some(interaction) = ai_interaction {
        url.push_str(&format!(
            "&ai_interaction={}",
            urlencoding::encode(interaction)
        ));
    }

    let url = WebviewUrl::App(url.into());

    match WebviewWindowBuilder::new(app, "fullscreen", url)
        .title("Mouban - 休息一下")
        .fullscreen(true)
        .always_on_top(true)
        .focused(true)
        .build()
    {
        Ok(window) => {
            let close_app = app.clone();
            window.on_window_event(move |event| {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    // Native X / Alt+F4 follows the same postponement semantics.
                    let app = close_app.clone();
                    tauri::async_runtime::spawn_blocking(move || {
                        let _ = crate::snooze_break_internal(&app, 5, Some(session_id));
                    });
                }
            });
            info!(
                "Fullscreen window created (forced: {}, severity: {}, eye_health: {}, ai: {})",
                forced,
                severity,
                eye_health,
                ai_main_text.is_some()
            );
            let _ = window.set_focus();
            *BREAK_WINDOW
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some((session_id, window.clone()));
            Some(window)
        }
        Err(e) => {
            error!("Failed to create fullscreen window: {}", e);
            None
        }
    }
}

/// Destroy bypasses CloseRequested. Capture only an invalidated registered
/// window; a delayed cleanup must not close a newer valid session.
pub fn close_fullscreen_windows(_app: &AppHandle) {
    let stale = {
        let mut current = BREAK_WINDOW
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if current
            .as_ref()
            .is_some_and(|(id, _)| !crate::idle::is_current_break(*id))
        {
            current.take()
        } else {
            None
        }
    };
    if let Some((_, window)) = stale {
        let _ = window.destroy();
    }
    // An in-flight build is not in the registry above yet. Its final session
    // check destroys its own handle; a newer valid reminder is left intact.
}
