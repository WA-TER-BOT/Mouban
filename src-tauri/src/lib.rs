// Modified for Mouban (2026): independent branding, desktop companion, reminder interaction and startup reliability.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use log::info;
use std::sync::Mutex;
use tauri::{Emitter, Manager, State};
#[cfg(not(target_os = "windows"))]
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_global_shortcut::GlobalShortcutExt;
use tauri_plugin_notification::NotificationExt;

mod ai;
mod config;
mod crypto;
mod desktop_pet;
mod desktop_pet_caption;
mod display;
mod idle;
mod main_window;
mod tray;
mod water;
mod water_popup;
mod water_sync;

pub struct AppState {
    pub config: Mutex<config::AppConfig>,
}

/// A synchronous command runs inside WebView2's native IPC callback. Business
/// locks, disk I/O and window getters must execute outside that callback.
async fn on_worker<T: Send + 'static>(
    operation: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(operation)
        .await
        .map_err(|error| format!("后台操作未完成：{error}"))
}

#[tauri::command]
async fn get_config(app: tauri::AppHandle) -> Result<config::AppConfig, String> {
    on_worker(move || {
        let state = app.state::<AppState>();
        let result = state.config.lock().unwrap().clone();
        result
    })
    .await
}

#[tauri::command]
async fn enable_autostart(app: tauri::AppHandle) -> Result<(), String> {
    on_worker(move || enable_autostart_blocking(&app)).await?
}

fn enable_autostart_blocking(app: &tauri::AppHandle) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        let executable = std::env::current_exe().map_err(|error| error.to_string())?;
        let path = executable
            .to_str()
            .ok_or("无法读取程序路径，自启动未开启。")?;
        // auto-launch 0.5 concatenates its path and arguments without quoting.
        // Keep its existing Run/StartupApproved registration, but pass a quoted
        // executable so directories such as "New project" and "Program Files"
        // remain a single Windows command-line argument.
        auto_launch::AutoLaunch::new(
            &app.package_info().name,
            &format!("\"{path}\""),
            &["--minimized"],
        )
        .enable()
        .map_err(|error| error.to_string())
    }
    #[cfg(not(target_os = "windows"))]
    {
        app.autolaunch().enable().map_err(|error| error.to_string())
    }
}

#[tauri::command]
async fn save_config(app: tauri::AppHandle, new_config: config::AppConfig) -> Result<(), String> {
    on_worker(move || save_config_blocking(app.state::<AppState>(), app.clone(), new_config))
        .await?
}

fn save_config_blocking(
    state: State<AppState>,
    app: tauri::AppHandle,
    mut new_config: config::AppConfig,
) -> Result<(), String> {
    let schedule_changed = {
        let mut config = state.config.lock().unwrap();
        let schedule_changed = config.idle_threshold != new_config.idle_threshold
            || config.notify_before_fullscreen != new_config.notify_before_fullscreen
            || config.break_duration != new_config.break_duration
            || config.max_skips_per_day != new_config.max_skips_per_day
            || config.check_interval != new_config.check_interval
            || config.whitelist_apps != new_config.whitelist_apps;
        // Settings forms may contain older counters. Runtime state is authoritative.
        new_config.continuous_work_seconds = idle::get_continuous_work_seconds();
        new_config.break_count_today = config.break_count_today;
        new_config.skip_count_today = idle::get_skip_count();
        new_config.last_date = config.last_date.clone();
        new_config.pet = config.pet.clone();
        new_config.desktop_pet = config.desktop_pet.clone();
        new_config.water = config.water.clone();
        new_config.run_in_tray = config.run_in_tray;
        new_config.save().map_err(|e| e.to_string())?;
        *config = new_config;
        if schedule_changed {
            idle::scheduling_changed();
        }
        schedule_changed
    };
    if schedule_changed {
        idle::cancel_reminder(false);
        tray::close_fullscreen_windows(&app);
    }
    publish_status(&app);
    Ok(())
}

#[tauri::command]
async fn get_ai_config(app: tauri::AppHandle) -> Result<config::AiConfig, String> {
    on_worker(move || {
        let state = app.state::<AppState>();
        let result = state.config.lock().unwrap().ai.clone();
        result
    })
    .await
}

#[tauri::command]
async fn save_ai_config(
    app: tauri::AppHandle,
    new_ai_config: config::AiConfig,
) -> Result<(), String> {
    on_worker(move || {
        let state = app.state::<AppState>();
        let mut config = state.config.lock().unwrap();
        config.ai = new_ai_config;
        config.save().map_err(|e| e.to_string())
    })
    .await?
}

#[tauri::command]
async fn test_api_connection(app: tauri::AppHandle) -> Result<String, String> {
    let ai_config = on_worker(move || {
        let state = app.state::<AppState>();
        let result = state.config.lock().unwrap().ai.clone();
        result
    })
    .await?;
    ai::test_connection(&ai_config).await
}

#[tauri::command]
async fn generate_message(
    context_type: String,
    context: ai::GenerateContext,
    ai_config: config::AiConfig,
) -> Result<String, String> {
    ai::generate(&context_type, context, &ai_config).await
}

#[tauri::command]
fn get_idle_time() -> u64 {
    idle::get_idle_time()
}

#[tauri::command]
async fn toggle_pause(app: tauri::AppHandle) -> Result<(), String> {
    on_worker(move || idle::toggle_pause(&app).map(|_| ())).await?
}

#[tauri::command]
async fn get_status(app: tauri::AppHandle) -> Result<idle::Status, String> {
    on_worker(move || get_status_blocking(app.state::<AppState>())).await
}

fn get_status_blocking(state: State<AppState>) -> idle::Status {
    let mut status = idle::get_status();
    // 计算下次提醒时间
    if let Ok(config) = state.config.lock() {
        status.break_count_today = config.break_count_today;
        status.pet = Some(config.pet.clone());
        let work_threshold_secs = config.idle_threshold as u64 * 60;
        let continuous_work = status.continuous_work_seconds;
        if status.snooze_remaining_seconds.is_some() {
            status.next_reminder_seconds = status.snooze_remaining_seconds;
        } else if idle::is_snooze_due() {
            status.next_reminder_seconds = Some(0);
        } else if continuous_work < work_threshold_secs {
            status.next_reminder_seconds = Some(work_threshold_secs - continuous_work);
        } else {
            status.next_reminder_seconds = None;
        }
    }
    status
}

#[tauri::command]
async fn reset_work_timer(app: tauri::AppHandle) -> Result<(), String> {
    on_worker(move || reset_work_timer_blocking(app.state::<AppState>(), app.clone())).await
}

fn reset_work_timer_blocking(state: State<AppState>, app: tauri::AppHandle) {
    idle::reset_continuous_work_timer();
    if let Ok(mut config) = state.config.lock() {
        config.continuous_work_seconds = 0;
        let _ = config.save();
    }
    tray::close_fullscreen_windows(&app);
    publish_status(&app);
}

pub fn publish_status(app: &tauri::AppHandle) -> idle::Status {
    let mut status = idle::get_status();
    if let Some(state) = app.try_state::<AppState>() {
        if let Ok(config) = state.config.lock() {
            status.next_reminder_seconds = status.snooze_remaining_seconds.or_else(|| {
                if idle::is_snooze_due() {
                    return Some(0);
                }
                let threshold = u64::from(config.idle_threshold) * 60;
                (status.continuous_work_seconds < threshold)
                    .then(|| threshold - status.continuous_work_seconds)
            });
            status.pet = Some(config.pet.clone());
            status.break_count_today = config.break_count_today;
        }
    }
    let _ = app.emit("idle-status", status.clone());
    status
}

pub fn snooze_break_internal(
    app: &tauri::AppHandle,
    minutes: u32,
    session_id: Option<u64>,
) -> Result<idle::Status, String> {
    idle::snooze_break(minutes, session_id)?;
    tray::close_fullscreen_windows(app);
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_tooltip(Some(&format!("Mouban - 已延迟 {} 分钟", minutes)));
    }
    Ok(publish_status(app))
}

#[tauri::command]
async fn snooze_break(
    app: tauri::AppHandle,
    minutes: u32,
    session_id: Option<u64>,
) -> Result<idle::Status, String> {
    on_worker(move || snooze_break_internal(&app, minutes, session_id)).await?
}

#[tauri::command]
async fn show_fullscreen(
    app: tauri::AppHandle,
    session_id: Option<u64>,
    forced: Option<bool>,
    severity: Option<u32>,
    eye_health: Option<u32>,
    skip_history_json: Option<String>,
    total_skipped_seconds: Option<u64>,
    ai_title: Option<String>,
    ai_main_text: Option<String>,
    ai_sub_text: Option<String>,
    ai_interaction: Option<String>,
) {
    let manual = session_id.is_none();
    if manual {
        tray::request_manual_break(&app);
        return;
    }
    let session_id = session_id.unwrap();
    let forced = forced.unwrap_or(false);
    let severity = severity.unwrap_or(1);
    let eye_health = eye_health.unwrap_or(100);
    let skip_history: Vec<idle::SkipRecord> = skip_history_json
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let total_skipped = total_skipped_seconds.unwrap_or(0);

    tray::request_prepared_break(
        &app,
        idle::FullscreenTrigger {
            session_id,
            forced,
            severity,
            eye_health,
            skip_history,
            total_skipped_seconds: total_skipped,
            ai_title,
            ai_main_text,
            ai_sub_text,
            ai_interaction,
        },
    );
}

#[tauri::command]
fn send_notification(app: tauri::AppHandle, title: String, body: String) -> Result<(), String> {
    app.notification()
        .builder()
        .title(&title)
        .body(&body)
        .show()
        .map_err(|e| e.to_string())
}

/// Called from fullscreen page when the user closes the break page.
#[tauri::command]
async fn on_fullscreen_closed(
    app: tauri::AppHandle,
    early: bool,
    remaining: u32,
    break_duration: u32,
    session_id: Option<u64>,
) -> Result<(), String> {
    on_worker(move || {
        finish_fullscreen_break(
            app.state::<AppState>(),
            app.clone(),
            early,
            remaining,
            break_duration,
            session_id,
        )
    })
    .await
}

/// Close fullscreen window and handle break completion
#[tauri::command]
async fn close_fullscreen_window(
    app: tauri::AppHandle,
    early: bool,
    remaining: u32,
    break_duration: u32,
    session_id: Option<u64>,
) -> Result<(), String> {
    on_worker(move || {
        finish_fullscreen_break(
            app.state::<AppState>(),
            app.clone(),
            early,
            remaining,
            break_duration,
            session_id,
        )
    })
    .await
}

fn finish_fullscreen_break(
    state: State<AppState>,
    app: tauri::AppHandle,
    early: bool,
    remaining: u32,
    break_duration: u32,
    session_id: Option<u64>,
) {
    // A rest window can finish only once, and a snoozed/dismissed old window
    // cannot award completion or skip penalties to the following reminder.
    if !idle::finish_break(session_id) {
        return;
    }
    // Handle break completion logic - update eye health and skip records
    if early {
        let skipped = break_duration.saturating_sub(remaining);
        idle::record_skip(skipped);
        info!("Break skipped ({}s remaining)", remaining);
    } else {
        idle::record_break_completed(break_duration);
        idle::reset_continuous_work_timer();
        info!("Break completed successfully ({}s)", break_duration);
    }

    // Update config with minimal lock time
    {
        let mut config = state.config.lock().unwrap();
        config.skip_count_today = idle::get_skip_count();
        config.continuous_work_seconds = idle::get_continuous_work_seconds();
        if !early {
            config.break_count_today += 1;
            idle::set_break_count(config.break_count_today);
            config.pet.on_break_completed();
        } else {
            config.pet.on_break_skipped();
        }
        let _ = config.save();
    }

    // Update tray tooltip
    let eye_health = idle::get_eye_health();
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_tooltip(Some(&format!(
            "Mouban - 监控中 | 眼睛生命值: {}%",
            eye_health
        )));
    }

    tray::close_fullscreen_windows(&app);
    publish_status(&app);
}

#[tauri::command]
async fn get_pet_state(app: tauri::AppHandle) -> Result<config::PetData, String> {
    on_worker(move || {
        let state = app.state::<AppState>();
        let result = state.config.lock().unwrap().pet.clone();
        result
    })
    .await
}

#[tauri::command]
async fn pet_interact(app: tauri::AppHandle) -> Result<config::PetData, String> {
    on_worker(move || pet_interact_blocking(app.state::<AppState>(), app.clone())).await?
}

fn pet_interact_blocking(
    state: State<AppState>,
    app: tauri::AppHandle,
) -> Result<config::PetData, String> {
    // Petting the pet gives a small mood boost
    let pet = {
        let mut config = state.config.lock().map_err(|e| e.to_string())?;
        let previous = config.pet.clone();
        config.pet.mood = (config.pet.mood + 3).min(100);
        if let Err(error) = config.save() {
            config.pet = previous;
            return Err(error.to_string());
        }
        config.pet.clone()
    };
    let _ = app.emit("pet-updated", pet.clone());
    Ok(pet)
}

#[tauri::command]
async fn get_desktop_pet_state(
    app: tauri::AppHandle,
) -> Result<desktop_pet::DesktopPetState, String> {
    tauri::async_runtime::spawn_blocking(move || desktop_pet::state(&app))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn set_desktop_pet_enabled(
    app: tauri::AppHandle,
    enabled: bool,
) -> Result<desktop_pet::DesktopPetState, String> {
    tauri::async_runtime::spawn_blocking(move || desktop_pet::set_enabled(&app, enabled))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
fn show_main_window(app: tauri::AppHandle) {
    main_window::request_show_from_callback(&app);
}

#[tauri::command]
fn set_desktop_pet_hit_regions(
    window: tauri::WebviewWindow,
    regions: Vec<desktop_pet::HitRegion>,
) -> Result<(), String> {
    if window.label() != desktop_pet::WINDOW_LABEL {
        return Err("Only the desktop companion may update its mouse targets".into());
    }
    desktop_pet::set_hit_regions(regions)
}

#[tauri::command]
fn get_desktop_pet_pointer_state(
    window: tauri::WebviewWindow,
) -> Result<desktop_pet::PointerState, String> {
    if window.label() != desktop_pet::WINDOW_LABEL {
        return Err("Only the desktop companion may read its native drag state".into());
    }
    desktop_pet::pointer_state()
}

#[tauri::command]
fn set_desktop_pet_caption(
    app: tauri::AppHandle,
    window: tauri::WebviewWindow,
    text: String,
) -> Result<(), String> {
    if window.label() != desktop_pet::WINDOW_LABEL {
        return Err("Only the desktop companion may update its caption".into());
    }
    desktop_pet_caption::set_text(&app, text)
}

#[tauri::command]
fn get_desktop_pet_caption(window: tauri::WebviewWindow) -> Result<String, String> {
    if window.label() != desktop_pet_caption::WINDOW_LABEL {
        return Err("Only the desktop companion caption may read its text".into());
    }
    desktop_pet_caption::text()
}

#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    app.exit(0);
}

#[tauri::command]
async fn rename_pet(app: tauri::AppHandle, new_name: String) -> Result<(), String> {
    on_worker(move || rename_pet_blocking(app.state::<AppState>(), new_name)).await?
}

fn rename_pet_blocking(state: State<AppState>, new_name: String) -> Result<(), String> {
    if new_name.trim().is_empty() {
        return Err("Name cannot be empty".to_string());
    }
    if new_name.len() > 12 {
        return Err("Name too long (max 12 chars)".to_string());
    }
    let mut config = state.config.lock().unwrap();
    config.pet.name = new_name.trim().to_string();
    config.save().map_err(|e| e.to_string())
}

// ==================== 喝水提醒命令 ====================

#[tauri::command]
async fn get_water_config(app: tauri::AppHandle) -> Result<config::WaterConfig, String> {
    on_worker(move || {
        let state = app.state::<AppState>();
        let result = state.config.lock().unwrap().water.clone();
        result
    })
    .await
}

#[tauri::command]
async fn set_water_goal(
    app: tauri::AppHandle,
    goal_ml: u32,
    expected_goal_ml: u32,
) -> Result<config::WaterConfig, String> {
    on_worker(move || water::set_goal(&app, goal_ml, expected_goal_ml)).await?
}

#[tauri::command]
async fn save_water_config(
    app: tauri::AppHandle,
    new_config: config::WaterConfig,
) -> Result<(), String> {
    on_worker(move || save_water_config_blocking(app.state::<AppState>(), app.clone(), new_config))
        .await?
}

fn save_water_config_blocking(
    state: State<AppState>,
    app: tauri::AppHandle,
    mut new_config: config::WaterConfig,
) -> Result<(), String> {
    let previous_id = {
        let mut config = state.config.lock().unwrap();
        let old_water = config.water.clone();
        new_config.workbench_path = old_water.workbench_path.clone();
        // Goal edits have their own guarded transaction; unrelated settings
        // must not reapply a value captured before that transaction.
        new_config.daily_goal_ml = old_water.daily_goal_ml;
        config.water = new_config;
        config.water.stats = old_water.stats.clone();
        if let Err(error) = config.save() {
            config.water = old_water;
            return Err(error.to_string());
        }
        water::config_changed()
    };
    water::publish_config_change(&app, previous_id);
    Ok(())
}

#[tauri::command]
async fn get_water_status(app: tauri::AppHandle) -> Result<water::WaterStatus, String> {
    on_worker(move || get_water_status_blocking(app.state::<AppState>())).await
}

fn get_water_status_blocking(state: State<AppState>) -> water::WaterStatus {
    let config = state.config.lock().unwrap();
    water::get_water_status(&config.water)
}

#[tauri::command]
async fn record_water_intake(app: tauri::AppHandle, ml: u32) -> Result<water::WaterStatus, String> {
    on_worker(move || water::record_drink(&app, ml)).await?
}

#[tauri::command]
async fn drink_one_cup(app: tauri::AppHandle) -> Result<water::WaterStatus, String> {
    on_worker(move || water::drink_one_cup(&app)).await?
}

#[tauri::command]
async fn get_water_reminder(app: tauri::AppHandle) -> Result<Option<water::WaterReminder>, String> {
    on_worker(move || water::get_reminder(&app)).await
}

#[tauri::command]
async fn show_water_reminder(app: tauri::AppHandle) -> Result<water::WaterReminder, String> {
    on_worker(move || water::show_reminder(&app)).await?
}

#[tauri::command]
async fn confirm_water_reminder(
    app: tauri::AppHandle,
    reminder_id: u64,
) -> Result<water::WaterStatus, String> {
    on_worker(move || water::confirm_reminder(&app, reminder_id)).await?
}

#[tauri::command]
async fn snooze_water_reminder(
    app: tauri::AppHandle,
    minutes: u32,
    reminder_id: u64,
) -> Result<water::WaterStatus, String> {
    on_worker(move || water::snooze_reminder(&app, minutes, reminder_id)).await?
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    info!("Mouban starting...");

    let mut app_config = config::AppConfig::load().unwrap_or_default();
    let normalize_previous_pause = !app_config.run_in_tray;
    app_config.run_in_tray = true;

    // 从配置加载连续工作时长
    idle::load_continuous_work(app_config.continuous_work_seconds);
    idle::set_skip_count(app_config.skip_count_today);
    idle::set_break_count(app_config.break_count_today);
    idle::resume_on_startup();

    let app_state = AppState {
        config: Mutex::new(app_config),
    };
    if !std::env::args().any(|argument| argument == "--minimized") {
        main_window::request_show();
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // WM_COPYDATA can arrive inside WebView2's initialization message
            // pump. Only enqueue here; touching windows can reenter setup locks.
            if !args.iter().any(|argument| argument == "--minimized") {
                main_window::request_show_from_callback(app);
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_store::Builder::default().build())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--minimized"]),
        ))
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .manage(app_state)
        .setup(move |app| {
            info!("Mouban setup started...");

            // Only the primary instance may persist startup normalization.
            // A second shortcut launch must not overwrite the running instance.
            if normalize_previous_pause {
                let state = app.state::<AppState>();
                let config = state.config.lock().unwrap();
                if let Err(error) = config.save() {
                    log::warn!(
                        "Failed to normalize previous process's pause state: {}",
                        error
                    );
                }
            }

            // Refresh the executable path for the user's existing autostart choice.
            // Isolated tests with autostart off never change the OS setting.
            if app.state::<AppState>().config.lock().unwrap().auto_start {
                if let Err(error) = enable_autostart_blocking(app.handle()) {
                    log::error!("Could not enable autostart: {}", error);
                }
            }

            tray::setup_tray(app)?;

            // Register global shortcuts
            use tauri_plugin_global_shortcut::{ShortcutEvent, ShortcutState};

            let rest_shortcut: tauri_plugin_global_shortcut::Shortcut =
                "ctrl+shift+r".parse().expect("Invalid shortcut");
            app.global_shortcut().on_shortcuts(
                vec![rest_shortcut],
                |app_handle, _shortcut, event: ShortcutEvent| {
                    if event.state == ShortcutState::Pressed {
                        tray::request_manual_break(app_handle);
                    }
                },
            )?;

            let pause_shortcut: tauri_plugin_global_shortcut::Shortcut =
                "ctrl+shift+p".parse().expect("Invalid shortcut");
            app.global_shortcut().on_shortcuts(
                vec![pause_shortcut],
                |app_handle, _shortcut, event: ShortcutEvent| {
                    if event.state == ShortcutState::Pressed {
                        let app = app_handle.clone();
                        tauri::async_runtime::spawn_blocking(move || {
                            match idle::toggle_pause(&app) {
                                Ok(paused) => info!("Global shortcut toggle pause: {}", paused),
                                Err(error) => log::error!("Failed to toggle pause: {}", error),
                            }
                        });
                    }
                },
            )?;

            // Start idle monitoring
            display::start(app.handle().clone())?;
            idle::start_monitoring(app.handle().clone())?;

            // Start water reminder timer
            water::start_water_timer(app.handle().clone());

            info!("Mouban setup completed");
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            enable_autostart,
            get_config,
            save_config,
            get_ai_config,
            save_ai_config,
            test_api_connection,
            generate_message,
            get_idle_time,
            toggle_pause,
            get_status,
            reset_work_timer,
            snooze_break,
            show_fullscreen,
            send_notification,
            on_fullscreen_closed,
            close_fullscreen_window,
            get_pet_state,
            pet_interact,
            rename_pet,
            set_desktop_pet_enabled,
            get_desktop_pet_state,
            set_desktop_pet_hit_regions,
            get_desktop_pet_pointer_state,
            set_desktop_pet_caption,
            get_desktop_pet_caption,
            show_main_window,
            quit_app,
            get_water_config,
            set_water_goal,
            save_water_config,
            get_water_status,
            record_water_intake,
            drink_one_cup,
            get_water_reminder,
            show_water_reminder,
            confirm_water_reminder,
            snooze_water_reminder,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(move |app, event| match event {
            tauri::RunEvent::Ready => {
                main_window::create(app.clone());
                desktop_pet::sync(app);
            }
            tauri::RunEvent::MainEventsCleared => main_window::show_if_requested(app),
            tauri::RunEvent::Exit => desktop_pet_caption::shutdown(),
            _ => {}
        });
}
