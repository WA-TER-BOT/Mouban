// Modified for Mouban (2026): independent branding, desktop companion, reminder interaction and startup reliability.
use chrono::Timelike;
use log::{error, info};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

use crate::config::PetData;

static PAUSED: AtomicBool = AtomicBool::new(false);
static PAUSE_ACTIVATION_REVISION: AtomicU64 = AtomicU64::new(0);
static IS_RUNNING: AtomicBool = AtomicBool::new(false);
static SKIP_COUNT_TODAY: AtomicU32 = AtomicU32::new(0);
static BREAK_COUNT_TODAY: AtomicU32 = AtomicU32::new(0);
static NOTIFIED: AtomicBool = AtomicBool::new(false);
static SCHEDULE_REVISION: AtomicU64 = AtomicU64::new(0);

/// Call while still holding the configuration lock after changing scheduling.
pub fn scheduling_changed() {
    SCHEDULE_REVISION.fetch_add(1, Ordering::SeqCst);
}

// A single session owns notification, AI preparation and the rest window. Every
// cancellation changes its ID, so delayed frontend/AI/main-thread work is stale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BreakPhase {
    Idle,
    Notified(Instant),
    Preparing,
    Showing,
}

struct ReminderSession {
    id: u64,
    phase: BreakPhase,
    snoozed_until: Option<Instant>,
}

impl ReminderSession {
    const fn new() -> Self {
        Self {
            id: 0,
            phase: BreakPhase::Idle,
            snoozed_until: None,
        }
    }

    fn cancel(&mut self, clear_snooze: bool) {
        self.id = self.id.wrapping_add(1);
        self.phase = BreakPhase::Idle;
        if clear_snooze {
            self.snoozed_until = None;
        }
    }

    fn remaining(&self, now: Instant) -> Option<u64> {
        self.snoozed_until.and_then(|until| {
            let duration = until.saturating_duration_since(now);
            if duration.is_zero() {
                None
            } else {
                Some(duration.as_secs() + u64::from(duration.subsec_nanos() > 0))
            }
        })
    }

    fn snooze_due(&self, now: Instant) -> bool {
        self.snoozed_until.is_some_and(|until| now >= until)
    }

    fn notify(&mut self, now: Instant) -> Option<u64> {
        if self.remaining(now).is_some() || self.phase != BreakPhase::Idle {
            return None;
        }
        self.snoozed_until = None;
        self.id = self.id.wrapping_add(1);
        self.phase = BreakPhase::Notified(now);
        Some(self.id)
    }

    fn prepare(&mut self, now: Instant, delay: Duration) -> Option<u64> {
        if let BreakPhase::Notified(started) = self.phase {
            if now.saturating_duration_since(started) >= delay {
                self.phase = BreakPhase::Preparing;
                return Some(self.id);
            }
        }
        None
    }

    fn snooze(
        &mut self,
        minutes: u32,
        session_id: Option<u64>,
        now: Instant,
    ) -> Result<(), String> {
        if !matches!(minutes, 5 | 10 | 15) {
            return Err("请选择延迟 5、10 或 15 分钟".into());
        }
        if let Some(id) = session_id {
            if id != self.id || self.phase == BreakPhase::Idle {
                return Err("这次休息提醒已结束".into());
            }
        }
        self.cancel(false);
        self.snoozed_until = Some(now + Duration::from_secs(u64::from(minutes) * 60));
        Ok(())
    }

    fn finish(&mut self, session_id: Option<u64>) -> bool {
        if self.phase != BreakPhase::Showing || session_id.is_some_and(|id| id != self.id) {
            return false;
        }
        self.cancel(true);
        true
    }

    fn begin_show(&mut self, id: u64) -> bool {
        if self.id != id || self.phase != BreakPhase::Preparing {
            return false;
        }
        self.phase = BreakPhase::Showing;
        true
    }

    fn finish_show(&mut self, id: u64, shown: bool) -> bool {
        if self.id != id || self.phase != BreakPhase::Showing {
            return false;
        }
        if !shown {
            self.cancel(false);
        }
        shown
    }
}

static REMINDER_SESSION: Mutex<ReminderSession> = Mutex::new(ReminderSession::new());

pub fn cancel_reminder(clear_snooze: bool) {
    if let Ok(mut session) = REMINDER_SESSION.lock() {
        session.cancel(clear_snooze);
    }
    NOTIFIED.store(false, Ordering::SeqCst);
}

pub fn snooze_break(minutes: u32, session_id: Option<u64>) -> Result<(), String> {
    REMINDER_SESSION
        .lock()
        .map_err(|_| "休息状态暂时不可用".to_string())?
        .snooze(minutes, session_id, Instant::now())?;
    NOTIFIED.store(false, Ordering::SeqCst);
    Ok(())
}

pub fn get_snooze_remaining_seconds() -> Option<u64> {
    REMINDER_SESSION
        .lock()
        .ok()
        .and_then(|session| session.remaining(Instant::now()))
}

pub fn is_snooze_due() -> bool {
    REMINDER_SESSION
        .lock()
        .map(|session| session.snooze_due(Instant::now()))
        .unwrap_or(false)
}

pub fn start_manual_break() -> u64 {
    let mut session = REMINDER_SESSION.lock().unwrap();
    if matches!(session.phase, BreakPhase::Preparing | BreakPhase::Showing) {
        return session.id;
    }
    session.cancel(true);
    session.phase = BreakPhase::Preparing;
    session.id
}

pub fn is_current_break(session_id: u64) -> bool {
    if is_display_paused() {
        return false;
    }
    REMINDER_SESSION
        .lock()
        .map(|session| {
            session.id == session_id
                && matches!(session.phase, BreakPhase::Preparing | BreakPhase::Showing)
        })
        .unwrap_or(false)
}

/// Window creation may pump native messages. Keep both session checks short,
/// and dispose only the window created by this attempt if it became stale.
pub fn with_break_session<T>(
    session_id: u64,
    show: impl FnOnce() -> Option<T>,
    discard: impl FnOnce(T),
) -> bool {
    render_break_session(
        &REMINDER_SESSION,
        session_id,
        || !is_display_paused(),
        show,
        discard,
    )
}

fn render_break_session<T>(
    current: &Mutex<ReminderSession>,
    session_id: u64,
    active: impl Fn() -> bool,
    show: impl FnOnce() -> Option<T>,
    discard: impl FnOnce(T),
) -> bool {
    if !active() {
        return false;
    }
    let reserved = current
        .lock()
        .map(|mut session| session.begin_show(session_id))
        .unwrap_or(false);
    if !reserved {
        return false;
    }

    let window = show();
    let accepted = current
        .lock()
        .map(|mut session| {
            if !active() {
                session.finish_show(session_id, false);
                false
            } else {
                session.finish_show(session_id, window.is_some())
            }
        })
        .unwrap_or(false);
    if !accepted {
        if let Some(window) = window {
            discard(window);
        }
    }
    accepted
}

pub fn finish_break(session_id: Option<u64>) -> bool {
    if is_display_paused() {
        return false;
    }
    REMINDER_SESSION
        .lock()
        .map(|mut session| session.finish(session_id))
        .unwrap_or(false)
}

/// Eye health value: 0..100. Decays while user works, recovers during breaks.
static EYE_HEALTH: AtomicU32 = AtomicU32::new(100);

/// Continuous work time in seconds (resets when user takes natural break)
static CONTINUOUS_WORK_SECONDS: AtomicU64 = AtomicU64::new(0);

/// Accumulated work seconds for eye health decay (resets every 60 seconds)
static DECAY_ACCUMULATOR: AtomicU64 = AtomicU64::new(0);

/// Track if user was on natural break in previous check
static WAS_ON_NATURAL_BREAK: AtomicBool = AtomicBool::new(false);

/// The current idle value resets as soon as a user returns, so retain when a
/// natural break began in order to measure its full duration.
static NATURAL_BREAK_STARTED_AT: Mutex<Option<Instant>> = Mutex::new(None);

/// Track if currently in whitelist app (no reminder when true)
static IN_WHITELIST_APP: AtomicBool = AtomicBool::new(false);

/// Cached pet data for Status emission (updated periodically)
static PET_CACHE: Mutex<Option<PetData>> = Mutex::new(None);

#[derive(Clone, Serialize, Deserialize)]
pub struct Status {
    pub paused: bool,
    pub display_paused: bool,
    pub idle_seconds: u64,
    pub next_reminder_seconds: Option<u64>,
    pub is_monitoring: bool,
    pub skip_count_today: u32,
    pub break_count_today: u32,
    pub eye_health: u32,
    pub severity: u32,
    pub continuous_work_seconds: u64,
    pub snooze_remaining_seconds: Option<u64>,
    pub pet: Option<PetData>,
}

/// Payload emitted when fullscreen break should be triggered
#[derive(Clone, Serialize)]
pub struct FullscreenTrigger {
    pub session_id: u64,
    pub forced: bool,
    pub severity: u32,
    pub eye_health: u32,
    pub skip_history: Vec<SkipRecord>,
    pub total_skipped_seconds: u64,
    pub ai_title: Option<String>,
    pub ai_main_text: Option<String>,
    pub ai_sub_text: Option<String>,
    pub ai_interaction: Option<String>,
}

/// Record of a single skip event
#[derive(Clone, Serialize, Deserialize)]
pub struct SkipRecord {
    pub time: String,
    pub skipped_after: u32,
}

/// Global skip history (today only, cleared on day rollover)
static SKIP_HISTORY: Mutex<Vec<SkipRecord>> = Mutex::new(Vec::new());

/// Total skipped rest seconds accumulated today
static TOTAL_SKIPPED_SECONDS: AtomicU32 = AtomicU32::new(0);

// ==================== Severity Calculation ====================

/// Calculate message severity (1-5) based on skip count and eye health.
/// 1 = gentle, 5 = dark humor / dramatic
pub fn calculate_severity(skip_count: u32, eye_health: u32) -> u32 {
    let skip_severity = if skip_count >= 8 {
        5
    } else if skip_count >= 6 {
        4
    } else if skip_count >= 4 {
        3
    } else if skip_count >= 2 {
        2
    } else {
        1
    };

    let health_severity = if eye_health <= 10 {
        5
    } else if eye_health <= 25 {
        4
    } else if eye_health <= 45 {
        3
    } else if eye_health <= 65 {
        2
    } else {
        1
    };

    skip_severity.max(health_severity).min(5)
}

// ==================== Platform Idle Detection ====================

/// Cross-platform idle time detection (returns seconds)
pub fn get_idle_time() -> u64 {
    #[cfg(target_os = "windows")]
    {
        get_idle_time_windows()
    }

    #[cfg(target_os = "macos")]
    {
        get_idle_time_macos()
    }

    #[cfg(target_os = "linux")]
    {
        get_idle_time_linux()
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        0
    }
}

#[cfg(target_os = "windows")]
fn get_idle_time_windows() -> u64 {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    unsafe {
        let mut last_input = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };

        if GetLastInputInfo(&mut last_input).as_bool() {
            let tick_count = GetTickCount();
            let idle_ms = tick_count - last_input.dwTime;
            idle_ms as u64 / 1000
        } else {
            error!("GetLastInputInfo failed");
            0
        }
    }
}

#[cfg(target_os = "macos")]
fn get_idle_time_macos() -> u64 {
    use cocoa::appkit::NSEvent;
    use cocoa::base::nil;

    unsafe { NSEvent::eventSecondsSinceLastInput(nil) as u64 }
}

/// Linux idle detection via XScreenSaver extension.
/// Requires: libx11-dev, libxss-dev at build time.
#[cfg(target_os = "linux")]
fn get_idle_time_linux() -> u64 {
    use std::ptr;

    unsafe {
        let display = x11::xlib::XOpenDisplay(ptr::null());
        if display.is_null() {
            error!("Failed to open X display for idle detection (is DISPLAY set?)");
            return 0;
        }

        let root = x11::xlib::XDefaultRootWindow(display);
        let info_ptr = x11::xss::XScreenSaverAllocInfo();

        if info_ptr.is_null() {
            error!("XScreenSaverAllocInfo returned null");
            x11::xlib::XCloseDisplay(display);
            return 0;
        }

        let result = x11::xss::XScreenSaverQueryInfo(display, root, info_ptr);
        let idle_ms = if result != 0 { (*info_ptr).idle } else { 0 };

        x11::xlib::XFree(info_ptr as *mut std::ffi::c_void);
        x11::xlib::XCloseDisplay(display);
        idle_ms as u64 / 1000
    }
}

// ==================== State Management ====================

// PAUSE_CORE_START
fn pause_expired(active: bool, activation_revision: u64, pause_revision: u64) -> bool {
    active && activation_revision > pause_revision
}
// PAUSE_CORE_END

#[cfg(test)]
mod pause_tests {
    use super::pause_expired;

    #[test]
    fn a_real_activation_expires_only_the_previous_sessions_pause() {
        assert!(!pause_expired(false, 4, 4));
        assert!(pause_expired(true, 5, 4));
        assert!(!pause_expired(true, 5, 5));
    }

    #[test]
    fn an_old_queued_callback_preserves_pause_pressed_after_waking() {
        let revision_after_waking = 8;
        let new_manual_pause_revision = revision_after_waking;
        assert!(!pause_expired(
            true,
            revision_after_waking,
            new_manual_pause_revision
        ));
        assert!(pause_expired(true, 9, new_manual_pause_revision));
    }

    #[test]
    fn display_off_or_duplicate_unlock_never_resumes_manual_pause() {
        assert!(!pause_expired(false, 6, 5));
        assert!(!pause_expired(true, 5, 5));
        assert!(!pause_expired(true, 4, 5));
    }
}

/// Startup never restores a previous process's manual pause.
pub fn resume_on_startup() {
    PAUSE_ACTIVATION_REVISION.store(0, Ordering::SeqCst);
    PAUSED.store(false, Ordering::SeqCst);
}

/// Call only under the configuration lock (except process initialization).
fn set_paused(paused: bool, activation_revision: u64) {
    PAUSE_ACTIVATION_REVISION.store(activation_revision, Ordering::SeqCst);
    if PAUSED.swap(paused, Ordering::SeqCst) != paused {
        cancel_reminder(false);
    }
    info!("Mouban monitoring paused: {}", paused);
}

/// UI, tray and shortcut pause commands share one serialized state change.
pub fn toggle_pause(app: &AppHandle) -> Result<bool, String> {
    let state = app
        .try_state::<crate::AppState>()
        .ok_or("监控状态暂时不可用")?;
    let paused = {
        let mut config = state.config.lock().map_err(|_| "监控配置暂时不可用")?;
        let paused = !is_paused();
        let (_, revision) = crate::display::activation_state();
        config.run_in_tray = !paused;
        set_paused(paused, revision);
        if let Err(error) = config.save() {
            log::warn!("Failed to save the current monitoring state: {}", error);
        }
        paused
    };
    if paused {
        crate::tray::close_fullscreen_windows(app);
    }
    crate::publish_status(app);
    let tooltip = if paused {
        "Mouban - 当前亮屏期间已暂停".to_string()
    } else if is_display_paused() {
        "Mouban - 屏幕关闭或锁屏，自动暂停".to_string()
    } else {
        format!("Mouban - 监控中 | 眼睛生命值: {}%", get_eye_health())
    };
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_tooltip(Some(tooltip.as_str()));
    }
    Ok(paused)
}

pub fn increment_skip_count() {
    let count = SKIP_COUNT_TODAY.fetch_add(1, Ordering::SeqCst) + 1;
    info!("Skip count today: {}", count);
}

/// Record a skip event with timestamp and context + update pet
pub fn record_skip(skipped_after_seconds: u32) {
    record_skip_internal(skipped_after_seconds);
}

/// Record skip without pet (for internal use)
fn record_skip_internal(skipped_after_seconds: u32) {
    increment_skip_count();
    let now = chrono::Local::now().format("%H:%M").to_string();
    if let Ok(mut history) = SKIP_HISTORY.lock() {
        history.push(SkipRecord {
            time: now,
            skipped_after: skipped_after_seconds,
        });
        // Keep last 20 records
        let len = history.len();
        if len > 20 {
            history.drain(0..len - 20);
        }
    }
    TOTAL_SKIPPED_SECONDS.fetch_add(skipped_after_seconds, Ordering::SeqCst);
}

/// Record a skip event + update pet mood via app_handle
pub fn record_skip_with_pet(skipped_after_seconds: u32, app_handle: &AppHandle) {
    record_skip_internal(skipped_after_seconds);
    let should_save = if let Some(state) = app_handle.try_state::<crate::AppState>() {
        if let Ok(mut config) = state.config.lock() {
            config.pet.on_break_skipped();
            true
        } else {
            false
        }
    } else {
        false
    };
    if should_save {
        if let Some(state) = app_handle.try_state::<crate::AppState>() {
            if let Ok(mut config) = state.config.lock() {
                let _ = config.save();
            }
        }
    }
}

/// Called when a break is completed — recovers eye health + updates pet
pub fn record_break_completed(break_seconds: u32) {
    let current = EYE_HEALTH.load(Ordering::SeqCst);
    let recovery = (break_seconds as u32 * 3).min(100 - current);
    EYE_HEALTH.store(current + recovery, Ordering::SeqCst);
    info!(
        "Break completed ({}s), eye health +{} -> {}",
        break_seconds,
        recovery,
        EYE_HEALTH.load(Ordering::SeqCst)
    );
}

/// Called when a break is completed — updates pet via app_handle
pub fn record_break_completed_with_pet(break_seconds: u32, app_handle: &AppHandle) {
    record_break_completed(break_seconds);
    let (should_save, old_level, new_level) =
        if let Some(state) = app_handle.try_state::<crate::AppState>() {
            if let Ok(mut config) = state.config.lock() {
                let old_level = config.pet.level;
                config.pet.on_break_completed();
                (true, old_level, config.pet.level)
            } else {
                (false, 0, 0)
            }
        } else {
            (false, 0, 0)
        };
    if should_save {
        if let Some(state) = app_handle.try_state::<crate::AppState>() {
            if let Ok(mut config) = state.config.lock() {
                let _ = config.save();
            }
        }
        if new_level > old_level {
            info!("Pet leveled up! Lv.{} -> Lv.{}", old_level, new_level);
        }
    }
}

pub fn get_skip_count() -> u32 {
    SKIP_COUNT_TODAY.load(Ordering::SeqCst)
}

pub fn set_skip_count(count: u32) {
    SKIP_COUNT_TODAY.store(count, Ordering::SeqCst);
}

pub fn set_break_count(count: u32) {
    BREAK_COUNT_TODAY.store(count, Ordering::SeqCst);
}

pub fn get_eye_health() -> u32 {
    EYE_HEALTH.load(Ordering::SeqCst)
}

/// Decay eye health by one tick (called every check_interval seconds while user is active)
fn decay_eye_health(amount: u32) {
    let current = EYE_HEALTH.load(Ordering::SeqCst);
    let new_health = current.saturating_sub(amount);
    EYE_HEALTH.store(new_health, Ordering::SeqCst);
}

/// Pet mood decay counter (decay 1 mood every ~5 minutes of work)
static MOOD_DECAY_ACCUMULATOR: AtomicU64 = AtomicU64::new(0);

pub fn reset_daily_counts() {
    cancel_reminder(true);
    BREAK_COUNT_TODAY.store(0, Ordering::SeqCst);
    SKIP_COUNT_TODAY.store(0, Ordering::SeqCst);
    TOTAL_SKIPPED_SECONDS.store(0, Ordering::SeqCst);
    EYE_HEALTH.store(100, Ordering::SeqCst);
    CONTINUOUS_WORK_SECONDS.store(0, Ordering::SeqCst);
    DECAY_ACCUMULATOR.store(0, Ordering::SeqCst);
    MOOD_DECAY_ACCUMULATOR.store(0, Ordering::SeqCst);
    if let Ok(mut history) = SKIP_HISTORY.lock() {
        history.clear();
    }
    info!("Daily counts reset (eye health restored to 100)");
}

/// Decay pet mood by 1 via AppState
fn decay_pet_mood(app_handle: &AppHandle) {
    let should_save = if let Some(state) = app_handle.try_state::<crate::AppState>() {
        if let Ok(mut config) = state.config.lock() {
            if config.pet.mood > 0 {
                config.pet.mood -= 1;
                true
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };

    if should_save {
        if let Some(state) = app_handle.try_state::<crate::AppState>() {
            if let Ok(mut config) = state.config.lock() {
                let _ = config.save();
            }
        }
    }
}

pub fn get_status() -> Status {
    let idle = get_idle_time();
    let skip_count = SKIP_COUNT_TODAY.load(Ordering::SeqCst);
    let eye_health = EYE_HEALTH.load(Ordering::SeqCst);
    let continuous_work = CONTINUOUS_WORK_SECONDS.load(Ordering::SeqCst);
    let pet = PET_CACHE.lock().ok().and_then(|g| g.clone());
    Status {
        paused: PAUSED.load(Ordering::SeqCst),
        display_paused: is_display_paused(),
        idle_seconds: idle,
        next_reminder_seconds: None,
        is_monitoring: IS_RUNNING.load(Ordering::SeqCst),
        skip_count_today: skip_count,
        break_count_today: BREAK_COUNT_TODAY.load(Ordering::SeqCst),
        eye_health,
        severity: calculate_severity(skip_count, eye_health),
        continuous_work_seconds: continuous_work,
        snooze_remaining_seconds: get_snooze_remaining_seconds(),
        pet,
    }
}

/// 从配置加载连续工作时长（程序启动时调用）
pub fn load_continuous_work(seconds: u64) {
    CONTINUOUS_WORK_SECONDS.store(seconds, Ordering::SeqCst);
    info!("Loaded continuous work seconds: {}", seconds);
}

/// 获取当前连续工作时长（用于保存到配置）
pub fn get_continuous_work_seconds() -> u64 {
    CONTINUOUS_WORK_SECONDS.load(Ordering::SeqCst)
}

fn save_continuous_work(app_handle: &AppHandle, seconds: u64) {
    if let Some(state) = app_handle.try_state::<crate::AppState>() {
        if let Ok(mut config) = state.config.lock() {
            if config.continuous_work_seconds != seconds {
                config.continuous_work_seconds = seconds;
                let _ = config.save();
            }
        }
    }
}

fn save_day_rollover(app_handle: &AppHandle, today: &str) {
    if let Some(state) = app_handle.try_state::<crate::AppState>() {
        if let Ok(mut config) = state.config.lock() {
            config.last_date = today.to_string();
            config.break_count_today = 0;
            config.skip_count_today = 0;
            config.continuous_work_seconds = 0;
            config.water.check_and_reset_daily();
            let _ = config.save();
        }
    }
}

pub fn get_skip_history() -> Vec<SkipRecord> {
    SKIP_HISTORY.lock().map(|h| h.clone()).unwrap_or_default()
}

pub fn get_total_skipped_seconds() -> u64 {
    TOTAL_SKIPPED_SECONDS.load(Ordering::SeqCst) as u64
}

pub fn is_in_whitelist_app() -> bool {
    IN_WHITELIST_APP.load(Ordering::SeqCst)
}

pub fn is_paused() -> bool {
    PAUSED.load(Ordering::SeqCst)
}

pub fn is_display_paused() -> bool {
    !crate::display::screen_is_active()
}

/// Manual pause lasts only through the current lit/unlocked session. The config
/// lock serializes recovery with manual toggles and settings saves.
pub fn display_state_changed(app: &AppHandle) {
    if let Some(state) = app.try_state::<crate::AppState>() {
        if let Ok(mut config) = state.config.lock() {
            let (active, revision) = crate::display::activation_state();
            if is_paused()
                && pause_expired(
                    active,
                    revision,
                    PAUSE_ACTIVATION_REVISION.load(Ordering::SeqCst),
                )
            {
                config.run_in_tray = true;
                set_paused(false, revision);
                if let Err(error) = config.save() {
                    log::warn!("Failed to save resumed monitoring state: {}", error);
                }
                info!("Monitoring resumed after a new lit/unlocked session");
            }
        }
    }
    cancel_reminder(false);
    // A rapid off/on transition can be queued while the main thread is busy.
    // Every invalidated session needs cleanup even if the display is already on.
    crate::tray::close_fullscreen_windows(app);
    save_continuous_work(app, get_continuous_work_seconds());
}

/// Get work threshold for display
pub fn get_work_threshold() -> u64 {
    30 * 60 // default, will be overridden by config
}

/// Check if whitelist apps are running (Windows)
#[cfg(target_os = "windows")]
fn check_whitelist_apps(app_handle: &AppHandle) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    unsafe {
        let hwnd: HWND = GetForegroundWindow();
        if hwnd.0.is_null() {
            return false;
        }

        let mut process_id: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut process_id));

        // Get whitelist from config
        if let Some(state) = app_handle.try_state::<crate::AppState>() {
            if let Ok(config) = state.config.lock() {
                let whitelist = &config.whitelist_apps;
                if whitelist.is_empty() {
                    return false;
                }

                // Get process name by PID (simplified - in production would use PSAPI)
                // For now, we'll check against known meeting app window titles
                let mut title_buf = [0u16; 260];
                let len =
                    windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(hwnd, &mut title_buf);

                if len > 0 {
                    let title = String::from_utf16_lossy(&title_buf[..len as usize]);
                    let title_lower = title.to_lowercase();

                    for app in whitelist {
                        let app_lower = app.to_lowercase();
                        // Check if window title contains the whitelist app name
                        if title_lower.contains(&app_lower) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

#[cfg(not(target_os = "windows"))]
fn check_whitelist_apps(_app_handle: &AppHandle) -> bool {
    false
}

/// Update tray tooltip with countdown
fn update_tray_tooltip(app_handle: &AppHandle, continuous_work: u64, threshold: u64) {
    let in_whitelist = check_whitelist_apps(app_handle);
    IN_WHITELIST_APP.store(in_whitelist, Ordering::SeqCst);

    let eye_health = EYE_HEALTH.load(Ordering::SeqCst);

    let tooltip = if PAUSED.load(Ordering::SeqCst) {
        "Mouban - 已暂停".to_string()
    } else if is_display_paused() {
        "Mouban - 屏幕关闭或锁屏，自动暂停".to_string()
    } else if let Some(remaining) = get_snooze_remaining_seconds() {
        format!(
            "Mouban - 已延迟，{:02}:{:02} 后提醒",
            remaining / 60,
            remaining % 60
        )
    } else if in_whitelist {
        "Mouban - 白名单中 (暂停计时)".to_string()
    } else if continuous_work >= threshold {
        format!("Mouban - 该休息了! | 👁️ {}%", eye_health)
    } else {
        let remaining = threshold.saturating_sub(continuous_work);
        let mins = remaining / 60;
        let secs = remaining % 60;
        format!(
            "Mouban - 再工作 {:02}:{:02} | 👁️ {}%",
            mins, secs, eye_health
        )
    };

    if let Some(tray) = app_handle.tray_by_id("main-tray") {
        let _ = tray.set_tooltip(Some(&tooltip));
    }
}

// ==================== Monitoring Loop ====================

/// Core monitoring loop implementing the full reminder flow.
///
/// 关键设计（参考 Stretchly）：
/// 1. 连续工作时长达到阈值时触发提醒（而非空闲达到阈值）
/// 2. 用户空闲时暂停计时器（自然休息检测）
/// 3. 用户恢复活动时继续计时
/// 4. 眼睛生命值按实际工作时间衰减
pub fn start_monitoring(app_handle: AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    if IS_RUNNING.load(Ordering::SeqCst) {
        return Ok(());
    }

    IS_RUNNING.store(true, Ordering::SeqCst);

    std::thread::spawn(move || {
        let mut last_check_date = String::new();
        let mut last_check = Instant::now();
        let mut last_active_elapsed = crate::display::active_elapsed();
        let mut work_fraction = Duration::ZERO;
        let mut last_work_save = Instant::now();
        let mut emit_counter: u32 = 0;

        loop {
            let now = Instant::now();
            let gap = now.duration_since(last_check);
            last_check = now;
            let active_elapsed = crate::display::active_elapsed();
            let active_gap = active_elapsed.saturating_sub(last_active_elapsed);
            last_active_elapsed = active_elapsed;

            // Read config with minimal lock time
            let (work_threshold_secs, check_interval, notify_delay, max_skips, schedule_revision) = {
                match app_handle.try_state::<crate::AppState>() {
                    Some(state) => {
                        match state.config.lock() {
                            Ok(cfg) => (
                                cfg.idle_threshold as u64 * 60, // 连续工作阈值（分钟转秒）
                                u64::from(cfg.check_interval.max(1)),
                                cfg.notify_before_fullscreen as u64,
                                cfg.max_skips_per_day as u32,
                                SCHEDULE_REVISION.load(Ordering::SeqCst),
                            ),
                            Err(e) => {
                                error!("Failed to lock config: {}", e);
                                (30 * 60, 2, 5, 3, SCHEDULE_REVISION.load(Ordering::SeqCst))
                            }
                        }
                    }
                    None => (30 * 60, 2, 5, 3, SCHEDULE_REVISION.load(Ordering::SeqCst)),
                }
            };

            // ---- System sleep/wake detection ----
            if gap.as_secs() > check_interval * 3 {
                info!(
                    "System sleep/wake detected ({}s gap, expected {}s)",
                    gap.as_secs(),
                    check_interval
                );
                let _ = app_handle.emit("system-resumed", gap.as_secs());
                cancel_reminder(false);
                crate::tray::close_fullscreen_windows(&app_handle);
                WAS_ON_NATURAL_BREAK.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_secs(check_interval));
                continue;
            }

            // ---- Day rollover check ----
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            if last_check_date.is_empty() {
                last_check_date = today;
            } else if today != last_check_date {
                reset_daily_counts();
                crate::tray::close_fullscreen_windows(&app_handle);
                save_day_rollover(&app_handle, &today);
                last_check_date = today;
            }

            // ---- Pause check ----
            if PAUSED.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(check_interval));
                continue;
            }

            let idle = get_idle_time();

            // ---- 自然休息检测（参考 Stretchly NaturalBreaksManager）----
            // Input idle time is shown in status only; it must not be treated as a break.
            let is_on_natural_break = false;
            let was_on_break = false;

            if is_on_natural_break && !was_on_break {
                // 用户开始休息
                info!("Natural break started (idle: {}s)", idle);
                if let Ok(mut started_at) = NATURAL_BREAK_STARTED_AT.lock() {
                    *started_at = Some(Instant::now() - Duration::from_secs(idle));
                }
            } else if !is_on_natural_break && was_on_break {
                // 用户从休息中恢复
                // 检查休息时长是否足够（空闲超过60秒视为有效休息）
                let break_seconds = NATURAL_BREAK_STARTED_AT
                    .lock()
                    .ok()
                    .and_then(|mut started_at| started_at.take())
                    .map(|started_at| started_at.elapsed().as_secs())
                    .unwrap_or(0);

                if break_seconds >= 60 {
                    info!(
                        "Natural break completed ({}s), resetting work timer",
                        break_seconds
                    );
                    // 有效休息，重置连续工作计时器
                    CONTINUOUS_WORK_SECONDS.store(0, Ordering::SeqCst);
                    // 眼睛生命值恢复
                    let recovery = ((break_seconds / 60) * 5)
                        .min((100 - EYE_HEALTH.load(Ordering::SeqCst)) as u64)
                        as u32;
                    if recovery > 0 {
                        let current = EYE_HEALTH.load(Ordering::SeqCst);
                        EYE_HEALTH.store(current + recovery, Ordering::SeqCst);
                        info!("Eye health recovered {} from natural break", recovery);
                    }
                    save_continuous_work(&app_handle, 0);
                } else {
                    info!(
                        "Natural break ended but too short ({}s), continuing work timer",
                        break_seconds
                    );
                }
                // 重置全屏等待状态
                cancel_reminder(break_seconds >= 60);
                crate::tray::close_fullscreen_windows(&app_handle);
            }

            // Only elapsed lit/unlocked display time is counted, even if no
            // keyboard/mouse input occurs. Off/sleep time is never backfilled.
            let total_work_gap = work_fraction + active_gap;
            let worked_seconds = total_work_gap.as_secs();
            work_fraction = total_work_gap - Duration::from_secs(worked_seconds);

            if worked_seconds > 0 && !is_on_natural_break {
                // 用户正在工作，累计工作时间
                let prev = CONTINUOUS_WORK_SECONDS.fetch_add(worked_seconds, Ordering::SeqCst);
                let continuous_work = prev + worked_seconds;

                // 眼睛生命值衰减（按实际工作时间）
                // 每60秒工作衰减约1点生命值
                let acc =
                    DECAY_ACCUMULATOR.fetch_add(worked_seconds, Ordering::SeqCst) + worked_seconds;
                if acc >= 60 {
                    // 每累计60秒衰减1点
                    DECAY_ACCUMULATOR.store(acc - 60, Ordering::SeqCst);
                    decay_eye_health(1);
                }

                // 宠物心情衰减（每5分钟衰减1点）
                let mood_acc = MOOD_DECAY_ACCUMULATOR.fetch_add(worked_seconds, Ordering::SeqCst)
                    + worked_seconds;
                if mood_acc >= 300 {
                    MOOD_DECAY_ACCUMULATOR.store(mood_acc - 300, Ordering::SeqCst);
                    decay_pet_mood(&app_handle);
                }

                // 记录日志（每分钟记录一次）
                if continuous_work % 60 < check_interval {
                    info!(
                        "Continuous work: {}min, eye health: {}%",
                        continuous_work / 60,
                        EYE_HEALTH.load(Ordering::SeqCst)
                    );
                }
            }

            if last_work_save.elapsed().as_secs() >= 30 {
                save_continuous_work(&app_handle, CONTINUOUS_WORK_SECONDS.load(Ordering::SeqCst));
                last_work_save = Instant::now();
            }

            let skip_count = SKIP_COUNT_TODAY.load(Ordering::SeqCst);
            let eye_health = EYE_HEALTH.load(Ordering::SeqCst);
            let severity = calculate_severity(skip_count, eye_health);
            let continuous_work = CONTINUOUS_WORK_SECONDS.load(Ordering::SeqCst);

            // Emit status for frontend (reduce frequency to avoid UI flood)
            emit_counter += 1;
            if emit_counter >= 5 {
                // Emit every 5th iteration (10 seconds with 2s interval)
                emit_counter = 0;
                let snooze_remaining = get_snooze_remaining_seconds();
                let next_reminder = if snooze_remaining.is_some() {
                    snooze_remaining
                } else if continuous_work < work_threshold_secs {
                    Some(work_threshold_secs - continuous_work)
                } else {
                    None
                };

                // Refresh pet cache from config
                if let Some(state) = app_handle.try_state::<crate::AppState>() {
                    if let Ok(cfg) = state.config.lock() {
                        if let Ok(mut cache) = PET_CACHE.lock() {
                            *cache = Some(cfg.pet.clone());
                        }
                    }
                }

                let pet_data = PET_CACHE.lock().ok().and_then(|g| g.clone());
                let _ = app_handle.emit(
                    "idle-status",
                    Status {
                        paused: false,
                        display_paused: is_display_paused(),
                        idle_seconds: idle,
                        next_reminder_seconds: next_reminder,
                        is_monitoring: true,
                        skip_count_today: skip_count,
                        break_count_today: BREAK_COUNT_TODAY.load(Ordering::SeqCst),
                        eye_health,
                        severity,
                        continuous_work_seconds: continuous_work,
                        snooze_remaining_seconds: snooze_remaining,
                        pet: pet_data,
                    },
                );

                // Update tray tooltip with countdown
                update_tray_tooltip(&app_handle, continuous_work, work_threshold_secs);
            }

            // ---- 白名单检测 ----
            let in_whitelist = check_whitelist_apps(&app_handle);
            IN_WHITELIST_APP.store(in_whitelist, Ordering::SeqCst);
            if in_whitelist {
                if let Ok(mut session) = REMINDER_SESSION.lock() {
                    if matches!(
                        session.phase,
                        BreakPhase::Notified(_) | BreakPhase::Preparing
                    ) {
                        session.cancel(false);
                    }
                }
            }

            // ---- Step 1: 连续工作达到阈值 -> send notification ----
            if (continuous_work >= work_threshold_secs || is_snooze_due())
                && !is_on_natural_break // 用户不在休息中才触发
                && !in_whitelist
                && !is_paused()
                && !is_display_paused()
            // 用户在白名单应用中不触发
            {
                let session_id = REMINDER_SESSION.lock().ok().and_then(|mut session| {
                    if is_paused()
                        || is_display_paused()
                        || SCHEDULE_REVISION.load(Ordering::SeqCst) != schedule_revision
                    {
                        return None;
                    }
                    session.notify(Instant::now())
                });
                if session_id.is_some() {
                    info!(
                        "Work threshold reached ({}min), severity={}, eye_health={}",
                        continuous_work / 60,
                        severity,
                        eye_health
                    );
                    let _ = app_handle.emit("trigger-notification", ());
                    NOTIFIED.store(true, Ordering::SeqCst);
                }
            }

            // ---- Step 2: After notification, wait then show fullscreen ----
            if !is_on_natural_break && !in_whitelist && !is_paused() && !is_display_paused() {
                let session_id = REMINDER_SESSION.lock().ok().and_then(|mut session| {
                    if is_paused()
                        || is_display_paused()
                        || SCHEDULE_REVISION.load(Ordering::SeqCst) != schedule_revision
                    {
                        return None;
                    }
                    session.prepare(Instant::now(), Duration::from_secs(notify_delay))
                });
                if let Some(session_id) = session_id {
                    let forced = skip_count >= max_skips;
                    let skip_history = get_skip_history();
                    let total_skipped = get_total_skipped_seconds();
                    info!(
                        "Showing fullscreen (forced: {}, severity: {}, eye_health: {})",
                        forced, severity, eye_health
                    );

                    // AI preparation must not stop the work/snooze clock.
                    let ai_app = app_handle.clone();
                    std::thread::spawn(move || {
                        let (ai_title, ai_main_text, ai_sub_text, ai_interaction) =
                            generate_ai_content(
                                &ai_app,
                                severity,
                                eye_health,
                                skip_count,
                                continuous_work / 60,
                            );

                        if !is_current_break(session_id) {
                            return;
                        }
                        let _ = ai_app.emit(
                            "trigger-fullscreen",
                            FullscreenTrigger {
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
                    });
                }
            }

            std::thread::sleep(Duration::from_secs(check_interval));
        }
    });

    Ok(())
}

/// 重置连续工作计时器（休息完成后调用）
pub fn reset_continuous_work_timer() {
    cancel_reminder(true);
    CONTINUOUS_WORK_SECONDS.store(0, Ordering::SeqCst);
    info!("Continuous work timer reset");
}

/// Generate AI content for the fullscreen break
pub fn generate_ai_content(
    app_handle: &AppHandle,
    severity: u32,
    eye_health: u32,
    skip_count: u32,
    work_minutes: u64,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    // Get AI config first
    let ai_config = match app_handle.try_state::<crate::AppState>() {
        Some(state) => match state.config.lock() {
            Ok(config) => {
                if config.ai.enabled && !config.ai.api_key.is_empty() {
                    Some(config.ai.clone())
                } else {
                    info!(
                        "AI disabled or no API key configured (enabled={}, key_empty={})",
                        config.ai.enabled,
                        config.ai.api_key.is_empty()
                    );
                    None
                }
            }
            Err(_) => {
                info!("AI skipped: config lock busy");
                None
            }
        },
        None => {
            info!("AI skipped: AppState not available");
            None
        }
    };

    let Some(ai_config) = ai_config else {
        return (None, None, None, None);
    };

    info!(
        "AI generating content (severity={}, eye_health={}, work_min={})",
        severity, eye_health, work_minutes
    );

    // Build context
    let break_duration = match app_handle.try_state::<crate::AppState>() {
        Some(state) => state.config.lock().map(|c| c.break_duration).unwrap_or(60),
        None => 60,
    };
    let breaks_today = match app_handle.try_state::<crate::AppState>() {
        Some(state) => state
            .config
            .lock()
            .map(|c| c.break_count_today)
            .unwrap_or(0),
        None => 0,
    };
    let context = crate::ai::GenerateContext {
        idle_minutes: work_minutes as u32,
        breaks_today,
        total_breaks: breaks_today,
        skip_count,
        hour: chrono::Local::now().hour(),
        day_of_week: chrono::Local::now().format("%A").to_string(),
        consecutive_work_minutes: work_minutes as u32,
        preferred_style: ai_config.preferred_style.clone(),
        user_name: ai_config.user_name.clone(),
        last_break_type: String::new(),
        break_duration,
        time_period: get_time_period(),
        user_type: if !ai_config.user_profession.is_empty() {
            ai_config.user_profession.clone()
        } else {
            "developer".to_string()
        },
        severity,
        eye_health,
        total_skipped_seconds: get_total_skipped_seconds() as u64,
    };

    // Use blocking call in a spawned thread to avoid blocking the monitor thread
    let result = std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().ok()?;
        rt.block_on(async {
            crate::ai::generate("fullscreen", context, &ai_config)
                .await
                .ok()
        })
    })
    .join()
    .ok()
    .flatten();

    if let Some(content) = result {
        let parts: Vec<&str> = content.split('|').collect();
        let main_text = parts.get(0).map(|s| s.to_string());
        let sub_text = parts.get(1).map(|s| s.to_string());
        let interaction = parts.get(2).map(|s| s.to_string());
        info!(
            "AI content generated successfully: main={:?}, sub={:?}, inter={:?}",
            main_text, sub_text, interaction
        );
        (
            Some("AI 温馨提示".to_string()),
            main_text,
            sub_text,
            interaction,
        )
    } else {
        info!("AI content generation failed, falling back to local messages");
        (None, None, None, None)
    }
}

/// Get time period string
fn get_time_period() -> String {
    let hour = chrono::Local::now().hour();
    if hour < 6 {
        "深夜".to_string()
    } else if hour < 9 {
        "早晨".to_string()
    } else if hour < 12 {
        "上午".to_string()
    } else if hour < 14 {
        "中午".to_string()
    } else if hour < 18 {
        "下午".to_string()
    } else if hour < 22 {
        "晚上".to_string()
    } else {
        "深夜".to_string()
    }
}

#[cfg(test)]
mod reminder_tests {
    use super::{BreakPhase, ReminderSession};
    use std::time::{Duration, Instant};

    fn showing_session(now: Instant) -> ReminderSession {
        let mut session = ReminderSession::new();
        session.notify(now).unwrap();
        session.prepare(now, Duration::ZERO).unwrap();
        session.phase = BreakPhase::Showing;
        session
    }

    #[test]
    fn snooze_cancels_pending_preparation_and_waits_until_deadline() {
        let now = Instant::now();
        let mut session = ReminderSession::new();
        let old_id = session.notify(now).unwrap();
        session.snooze(5, Some(old_id), now).unwrap();
        assert_ne!(session.id, old_id);
        assert_eq!(session.phase, BreakPhase::Idle);
        assert_eq!(
            session.prepare(now + Duration::from_secs(5), Duration::from_secs(5)),
            None
        );
        assert_eq!(session.notify(now + Duration::from_secs(299)), None);
        assert!(session.notify(now + Duration::from_secs(300)).is_some());
        assert_eq!(session.notify(now + Duration::from_secs(301)), None);
    }

    #[test]
    fn snooze_can_repeat_without_a_limit_and_replaces_the_deadline() {
        let now = Instant::now();
        let mut session = showing_session(now);
        for n in 0..100 {
            let at = now + Duration::from_secs(n);
            session.snooze(15, None, at).unwrap();
            assert_eq!(session.remaining(at), Some(900));
        }
    }

    #[test]
    fn invalid_minutes_leave_the_active_session_untouched() {
        let now = Instant::now();
        let mut session = showing_session(now);
        let id = session.id;
        for minutes in [0, 1, 6, 60, u32::MAX] {
            assert!(session.snooze(minutes, Some(id), now).is_err());
            assert_eq!(session.id, id);
            assert_eq!(session.phase, BreakPhase::Showing);
            assert_eq!(session.remaining(now), None);
        }
    }

    #[test]
    fn late_window_commands_cannot_modify_a_new_reminder() {
        let now = Instant::now();
        let mut session = showing_session(now);
        let old_id = session.id;
        session.snooze(5, Some(old_id), now).unwrap();
        let due = now + Duration::from_secs(300);
        let new_id = session.notify(due).unwrap();
        session.prepare(due, Duration::ZERO).unwrap();
        session.phase = BreakPhase::Showing;
        assert!(session.snooze(10, Some(old_id), due).is_err());
        assert!(!session.finish(Some(old_id)));
        assert_eq!(session.id, new_id);
        assert_eq!(session.phase, BreakPhase::Showing);
    }

    #[test]
    fn a_build_is_reserved_once_without_holding_a_session_guard() {
        let now = Instant::now();
        let mut session = ReminderSession::new();
        let id = session.notify(now).unwrap();
        session.prepare(now, Duration::ZERO).unwrap();
        assert!(session.begin_show(id));
        assert!(!session.begin_show(id));
        assert!(session.finish_show(id, true));
    }

    #[test]
    fn snooze_during_build_rejects_its_late_commit() {
        let now = Instant::now();
        let mut session = ReminderSession::new();
        let old = session.notify(now).unwrap();
        session.prepare(now, Duration::ZERO).unwrap();
        assert!(session.begin_show(old));
        session.snooze(5, Some(old), now).unwrap();
        let id = session.id;
        assert!(!session.finish_show(old, true));
        assert_eq!(session.id, id);
        assert_eq!(session.remaining(now), Some(300));
    }

    #[test]
    fn failed_old_build_cannot_cancel_a_newer_session() {
        let now = Instant::now();
        let mut session = ReminderSession::new();
        let old = session.notify(now).unwrap();
        session.prepare(now, Duration::ZERO).unwrap();
        assert!(session.begin_show(old));
        session.cancel(true);
        let current = session.notify(now).unwrap();
        session.prepare(now, Duration::ZERO).unwrap();
        assert!(!session.finish_show(old, false));
        assert_eq!(session.id, current);
        assert_eq!(session.phase, BreakPhase::Preparing);
    }

    #[test]
    fn creation_and_stale_cleanup_allow_reentrant_session_access() {
        use std::cell::Cell;

        let mut prepared = ReminderSession::new();
        prepared.id = 12345;
        prepared.phase = BreakPhase::Preparing;
        let session = std::sync::Mutex::new(prepared);
        let discarded = Cell::new(false);
        assert!(!super::render_break_session(
            &session,
            12345,
            || true,
            || {
                // A native callback may invalidate a build while it is running.
                session.try_lock().unwrap().cancel(false);
                Some(())
            },
            |_| {
                assert!(session.try_lock().is_ok());
                discarded.set(true);
            },
        ));
        assert!(discarded.get());
    }

    #[test]
    fn completion_is_consumed_once() {
        let mut session = showing_session(Instant::now());
        let id = session.id;
        assert!(session.finish(Some(id)));
        assert!(!session.finish(Some(id)));
        assert!(!session.finish(None));
    }

    #[test]
    fn a_snoozed_window_cannot_record_completion() {
        let now = Instant::now();
        let mut session = showing_session(now);
        let id = session.id;
        session.snooze(10, Some(id), now).unwrap();
        assert!(!session.finish(Some(id)));
        assert_eq!(session.remaining(now), Some(600));
    }

    #[test]
    fn pause_or_config_change_preserves_the_deadline_but_daily_reset_clears_it() {
        let now = Instant::now();
        let mut session = ReminderSession::new();
        session.snooze(5, None, now).unwrap();
        session.cancel(false);
        assert_eq!(session.remaining(now + Duration::from_secs(10)), Some(290));
        session.cancel(true);
        assert_eq!(session.remaining(now), None);
        assert!(session.notify(now).is_some());
    }

    #[test]
    fn countdown_rounds_up_and_expiry_is_not_negative() {
        let now = Instant::now();
        let mut session = ReminderSession::new();
        session.snooze(5, None, now).unwrap();
        assert_eq!(session.remaining(now + Duration::from_millis(1)), Some(300));
        assert_eq!(
            session.remaining(now + Duration::from_millis(299_999)),
            Some(1)
        );
        assert_eq!(session.remaining(now + Duration::from_secs(300)), None);
        assert_eq!(session.remaining(now + Duration::from_secs(999)), None);
        assert!(!session.snooze_due(now + Duration::from_secs(299)));
        assert!(session.snooze_due(now + Duration::from_secs(300)));
        assert!(session.notify(now + Duration::from_secs(300)).is_some());
        assert!(!session.snooze_due(now + Duration::from_secs(301)));
    }

    #[test]
    fn notification_prepares_once_after_the_configured_delay() {
        let now = Instant::now();
        let mut session = ReminderSession::new();
        let id = session.notify(now).unwrap();
        assert_eq!(
            session.prepare(now + Duration::from_secs(4), Duration::from_secs(5)),
            None
        );
        assert_eq!(
            session.prepare(now + Duration::from_secs(5), Duration::from_secs(5)),
            Some(id)
        );
        assert_eq!(
            session.prepare(now + Duration::from_secs(6), Duration::from_secs(5)),
            None
        );
        assert_eq!(session.notify(now + Duration::from_secs(6)), None);
    }
}
