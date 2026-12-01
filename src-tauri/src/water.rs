// Modified for Mouban (2026): display-aware water reminders, Workbench sync and nonblocking popup lifecycle.
use chrono::Timelike;
use log::info;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

use crate::config::WaterConfig;

static WATER_TIMER_RUNNING: AtomicBool = AtomicBool::new(false);
static WATER_SESSION: Mutex<WaterSession> = Mutex::new(WaterSession::new());
static WORKBENCH_SYNC_ERROR: Mutex<Option<String>> = Mutex::new(None);
static POPUP_SENDER: Mutex<Option<mpsc::Sender<(AppHandle, WaterReminder)>>> = Mutex::new(None);

// WATER_CORE_START: the timer/session rules have no dependency on a window or app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReminderPhase {
    Pending,
    Queued,
    Showing,
    Snoozed(Instant),
}

#[derive(Clone, Copy, Debug)]
struct ReminderTicket {
    id: u64,
    phase: ReminderPhase,
    slot: Option<usize>,
    explicit: bool,
}

struct WaterSession {
    next_id: u64,
    ticket: Option<ReminderTicket>,
    last_drink_at: Option<Instant>,
    date: String,
}

impl WaterSession {
    const fn new() -> Self {
        Self {
            next_id: 0,
            ticket: None,
            last_drink_at: None,
            date: String::new(),
        }
    }

    fn request(&mut self, slot: Option<usize>, explicit: bool) -> ReminderTicket {
        if let Some(ticket) = self.ticket {
            return ticket;
        }
        self.next_id = self.next_id.wrapping_add(1);
        let ticket = ReminderTicket {
            id: self.next_id,
            phase: ReminderPhase::Pending,
            slot,
            explicit,
        };
        self.ticket = Some(ticket);
        ticket
    }

    fn cancel(&mut self) {
        self.next_id = self.next_id.wrapping_add(1);
        self.ticket = None;
    }

    fn begin_day(&mut self, date: &str, anchor: Instant) -> bool {
        if self.date == date {
            return false;
        }
        self.cancel();
        self.date = date.to_string();
        self.last_drink_at = Some(anchor);
        true
    }

    fn interval_remaining(&self, interval: Duration, now: Instant) -> u64 {
        let elapsed = self
            .last_drink_at
            .map(|at| now.saturating_duration_since(at))
            .unwrap_or(Duration::ZERO);
        rounded_seconds(interval.saturating_sub(elapsed))
    }

    fn next_seconds(&self, interval: Duration, now: Instant) -> u64 {
        match self.ticket.map(|ticket| ticket.phase) {
            Some(ReminderPhase::Snoozed(until)) => {
                rounded_seconds(until.saturating_duration_since(now))
            }
            Some(_) => 0,
            None => self.interval_remaining(interval, now),
        }
    }

    fn queue(&mut self, now: Instant) -> Option<ReminderTicket> {
        let ticket = self.ticket.as_mut()?;
        if let ReminderPhase::Snoozed(until) = ticket.phase {
            if now < until {
                return None;
            }
            ticket.phase = ReminderPhase::Pending;
        }
        if ticket.phase != ReminderPhase::Pending {
            return None;
        }
        ticket.phase = ReminderPhase::Queued;
        Some(*ticket)
    }

    fn require_showing(&self, id: u64) -> Result<ReminderTicket, String> {
        self.ticket
            .filter(|ticket| ticket.id == id && ticket.phase == ReminderPhase::Showing)
            .ok_or_else(|| "这条喝水提醒已处理或已更新".into())
    }

    fn begin_show(&mut self, id: u64) -> bool {
        let Some(ticket) = self.ticket.as_mut() else {
            return false;
        };
        if ticket.id != id || ticket.phase != ReminderPhase::Queued {
            return false;
        }
        ticket.phase = ReminderPhase::Showing;
        true
    }

    fn finish_show(&mut self, id: u64, rendered: bool) -> bool {
        let Some(ticket) = self.ticket.as_mut() else {
            return false;
        };
        if ticket.id != id || ticket.phase != ReminderPhase::Showing {
            return false;
        }
        if rendered {
            true
        } else {
            ticket.phase = ReminderPhase::Pending;
            false
        }
    }

    fn snooze(&mut self, id: u64, minutes: u32, now: Instant) -> Result<(), String> {
        if !matches!(minutes, 5 | 10) {
            return Err("请选择延迟 5 或 10 分钟".into());
        }
        let mut ticket = self.require_showing(id)?;
        self.next_id = self.next_id.wrapping_add(1);
        ticket.id = self.next_id;
        ticket.phase = ReminderPhase::Snoozed(now + Duration::from_secs(u64::from(minutes) * 60));
        self.ticket = Some(ticket);
        Ok(())
    }

    fn drank(&mut self, now: Instant) {
        self.cancel();
        self.last_drink_at = Some(now);
    }

    fn suspend(&mut self) -> bool {
        if let Some(ticket) = self.ticket.as_mut() {
            if matches!(ticket.phase, ReminderPhase::Queued | ReminderPhase::Showing) {
                self.next_id = self.next_id.wrapping_add(1);
                ticket.id = self.next_id;
                ticket.phase = ReminderPhase::Pending;
                return true;
            }
        }
        false
    }
}

fn rounded_seconds(duration: Duration) -> u64 {
    duration.as_secs() + u64::from(duration.subsec_nanos() > 0)
}

fn in_active_hours(hour: u32, start: u32, end: u32) -> bool {
    if start <= end {
        hour >= start && hour < end
    } else {
        hour >= start || hour < end
    }
}

fn reached_goal(total: u32, goal: u32) -> bool {
    goal > 0 && total >= goal
}
// WATER_CORE_END

#[derive(Clone, serde::Serialize)]
pub struct WaterReminder {
    pub reminder_id: u64,
    pub title: String,
    pub message: String,
    pub cup_size_ml: u32,
    pub total_ml: u32,
    pub daily_goal_ml: u32,
    pub progress_percent: u32,
    pub next_after_minutes: u32,
    pub test: bool,
}

fn reminder_payload(ticket: ReminderTicket, config: &WaterConfig) -> WaterReminder {
    WaterReminder {
        reminder_id: ticket.id,
        title: "该喝水了".into(),
        message: "现在去接一杯水，喝完回来点确认。".into(),
        cup_size_ml: config.cup_size_ml,
        total_ml: config.stats.total_ml,
        daily_goal_ml: config.daily_goal_ml,
        progress_percent: config.progress_percent(),
        next_after_minutes: config.interval_minutes,
        test: ticket.explicit,
    }
}

// ==================== 上班模式排班定义 ====================

/// 上班时段喝水排班（9:00-17:30 六个时段）
pub struct WaterScheduleSlot {
    pub start_minutes: u32, // 距午夜分钟数
    pub end_minutes: u32,
    pub amount_ml: u32,
    pub label: &'static str,
    pub message: &'static str,
    pub icon: &'static str,
    pub time_display: &'static str,
}

pub const WATER_SCHEDULE: [WaterScheduleSlot; 6] = [
    WaterScheduleSlot {
        start_minutes: 540, // 9:00
        end_minutes: 570,   // 9:30
        amount_ml: 250,
        label: "到岗补水",
        message: "到岗后接一杯水，喝完再确认。",
        icon: "🌅",
        time_display: "9:00-9:30",
    },
    WaterScheduleSlot {
        start_minutes: 630, // 10:30
        end_minutes: 660,   // 11:00
        amount_ml: 200,
        label: "工作间隙",
        message: "工作间隙接一杯水，喝完再确认。",
        icon: "💻",
        time_display: "10:30-11:00",
    },
    WaterScheduleSlot {
        start_minutes: 690, // 11:30
        end_minutes: 720,   // 12:00
        amount_ml: 150,
        label: "午餐前",
        message: "午餐前接一杯水，喝完再确认。",
        icon: "🍽️",
        time_display: "11:30-12:00",
    },
    WaterScheduleSlot {
        start_minutes: 810, // 13:30
        end_minutes: 840,   // 14:00
        amount_ml: 200,
        label: "午休后",
        message: "午休后接一杯水，喝完再确认。",
        icon: "😴",
        time_display: "13:30-14:00",
    },
    WaterScheduleSlot {
        start_minutes: 900, // 15:00
        end_minutes: 930,   // 15:30
        amount_ml: 200,
        label: "下午茶时间",
        message: "下午接一杯水，喝完再确认。",
        icon: "🍵",
        time_display: "15:00-15:30",
    },
    WaterScheduleSlot {
        start_minutes: 1020, // 17:00
        end_minutes: 1050,   // 17:30
        amount_ml: 150,
        label: "下班前",
        message: "下班前接一杯水，喝完再确认。",
        icon: "🚶",
        time_display: "17:00-17:30",
    },
];

/// 排班时段信息（供前端展示）
#[derive(Clone, serde::Serialize)]
pub struct ScheduleSlotInfo {
    pub index: u32,
    pub time_range: String,
    pub amount_ml: u32,
    pub label: String,
    pub icon: String,
    pub completed: bool,
    pub is_current: bool,
}

#[derive(Clone, serde::Serialize)]
pub struct WaterStatus {
    pub enabled: bool,
    pub workbench_sync_enabled: bool,
    pub workbench_sync_error: Option<String>,
    pub total_ml: u32,
    pub drink_count: u32,
    pub daily_goal_ml: u32,
    pub progress_percent: u32,
    pub next_reminder_seconds: u64,
    pub is_in_active_hours: bool,
    /// 上班排班模式
    pub schedule_enabled: bool,
    /// 当前时段索引（0-5）
    pub current_slot_index: Option<u32>,
    /// 距下一时段分钟数
    pub next_slot_minutes: Option<u64>,
    /// 下一时段名称
    pub next_slot_label: Option<String>,
    /// 当前时段建议喝水量
    pub current_slot_amount: Option<u32>,
    /// 当前时段提醒文案
    pub current_slot_message: Option<String>,
    /// 已完成时段数
    pub schedule_completed_count: u32,
    /// 排班总时段数
    pub schedule_total_slots: u32,
    /// 排班详情列表
    pub schedule_slots: Vec<ScheduleSlotInfo>,
}

/// 获取当前分钟数（距午夜）
fn current_minutes_of_day() -> u32 {
    let now = chrono::Local::now();
    now.hour() as u32 * 60 + now.minute() as u32
}

/// 查找当前所在排班时段
fn find_current_slot(minutes: u32) -> Option<usize> {
    WATER_SCHEDULE
        .iter()
        .position(|slot| minutes >= slot.start_minutes && minutes <= slot.end_minutes)
}

/// 查找下一个排班时段
fn find_next_slot(minutes: u32) -> Option<usize> {
    WATER_SCHEDULE
        .iter()
        .position(|slot| minutes < slot.start_minutes)
}

pub fn get_water_status(config: &WaterConfig) -> WaterStatus {
    let next = next_reminder_seconds(config);
    let now = chrono::Local::now();
    let current_hour = now.hour() as u32;
    let is_in_active_hours = in_active_hours(current_hour, config.start_hour, config.end_hour);

    if !config.schedule_enabled {
        // 间隔模式（原有逻辑）
        return WaterStatus {
            enabled: config.enabled,
            workbench_sync_enabled: config.workbench_path.is_some(),
            workbench_sync_error: workbench_sync_error(),
            total_ml: config.stats.total_ml,
            drink_count: config.stats.drink_count,
            daily_goal_ml: config.daily_goal_ml,
            progress_percent: config.progress_percent(),
            next_reminder_seconds: if is_in_active_hours { next } else { 0 },
            is_in_active_hours,
            schedule_enabled: false,
            current_slot_index: None,
            next_slot_minutes: None,
            next_slot_label: None,
            current_slot_amount: None,
            current_slot_message: None,
            schedule_completed_count: 0,
            schedule_total_slots: 6,
            schedule_slots: Vec::new(),
        };
    }

    // 排班模式
    let minutes = current_minutes_of_day();
    let current_idx = find_current_slot(minutes);
    let next_idx = find_next_slot(minutes);
    let completed_count = config
        .stats
        .schedule_completed
        .iter()
        .filter(|&&c| c)
        .count() as u32;

    let (
        current_slot_index,
        next_slot_minutes,
        next_slot_label,
        current_slot_amount,
        current_slot_message,
    ) = if let Some(idx) = current_idx {
        let slot = &WATER_SCHEDULE[idx];
        let completed = config
            .stats
            .schedule_completed
            .get(idx)
            .copied()
            .unwrap_or(false);
        if completed {
            // 当前时段已完成，找下一个
            let remaining = if let Some(ni) = next_idx {
                (WATER_SCHEDULE[ni].start_minutes - minutes) as u64 * 60
            } else {
                0
            };
            let label = next_idx.map(|ni| WATER_SCHEDULE[ni].label.to_string());
            (Some(idx as u32), Some(remaining / 60), label, None, None)
        } else {
            // 当前时段未完成
            (
                Some(idx as u32),
                None,
                None,
                Some(slot.amount_ml),
                Some(slot.message.to_string()),
            )
        }
    } else if let Some(ni) = next_idx {
        let slot = &WATER_SCHEDULE[ni];
        let remaining = (slot.start_minutes - minutes) as u64;
        (
            None,
            Some(remaining),
            Some(slot.label.to_string()),
            None,
            None,
        )
    } else {
        (None, None, None, None, None)
    };

    // 构建排班列表
    let schedule_slots: Vec<ScheduleSlotInfo> = WATER_SCHEDULE
        .iter()
        .enumerate()
        .map(|(i, slot)| {
            let completed = config
                .stats
                .schedule_completed
                .get(i)
                .copied()
                .unwrap_or(false);
            ScheduleSlotInfo {
                index: i as u32,
                time_range: slot.time_display.to_string(),
                amount_ml: slot.amount_ml,
                label: slot.label.to_string(),
                icon: slot.icon.to_string(),
                completed,
                is_current: current_idx == Some(i),
            }
        })
        .collect();

    WaterStatus {
        enabled: config.enabled,
        workbench_sync_enabled: config.workbench_path.is_some(),
        workbench_sync_error: workbench_sync_error(),
        total_ml: config.stats.total_ml,
        drink_count: config.stats.drink_count,
        daily_goal_ml: config.daily_goal_ml,
        progress_percent: config.progress_percent(),
        next_reminder_seconds: if is_in_active_hours { next } else { 0 },
        is_in_active_hours,
        schedule_enabled: true,
        current_slot_index,
        next_slot_minutes,
        next_slot_label,
        current_slot_amount,
        current_slot_message,
        schedule_completed_count: completed_count,
        schedule_total_slots: 6,
        schedule_slots,
    }
}

fn next_reminder_seconds(config: &WaterConfig) -> u64 {
    if !config.enabled
        || reached_goal(config.stats.total_ml, config.daily_goal_ml)
        || !in_active_hours(
            chrono::Local::now().hour(),
            config.start_hour,
            config.end_hour,
        )
    {
        return 0;
    }
    let Ok(session) = WATER_SESSION.lock() else {
        return 0;
    };
    if session.ticket.is_some() || !config.schedule_enabled {
        return session.next_seconds(
            Duration::from_secs(u64::from(config.interval_minutes.max(1)) * 60),
            Instant::now(),
        );
    }
    let minutes = current_minutes_of_day();
    if find_current_slot(minutes).is_some_and(|idx| {
        !config
            .stats
            .schedule_completed
            .get(idx)
            .copied()
            .unwrap_or(false)
    }) {
        return 0;
    }
    find_next_slot(minutes)
        .map(|idx| u64::from(WATER_SCHEDULE[idx].start_minutes - minutes) * 60)
        .unwrap_or(0)
}

/// Restore the interval from today's most recent confirmed drink after restart.
fn synchronize_day(config: &mut WaterConfig, session: &mut WaterSession) -> bool {
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    let changed = config.stats.today_date != today;
    config.check_and_reset_daily();
    if session.date != today {
        let elapsed = config
            .stats
            .last_drink_time
            .as_deref()
            .and_then(|time| chrono::NaiveTime::parse_from_str(time, "%H:%M:%S").ok())
            .map(|time| {
                chrono::Local::now()
                    .time()
                    .signed_duration_since(time)
                    .num_seconds()
                    .max(0) as u64
            })
            .unwrap_or(0);
        let now = Instant::now();
        let anchor = now.checked_sub(Duration::from_secs(elapsed)).unwrap_or(now);
        session.begin_day(&today, anchor);
    }
    changed
}

fn reminders_blocked(app: &AppHandle) -> bool {
    // The cached whitelist flag can be stale when eye monitoring is paused.
    !crate::display::screen_is_active()
        || (!crate::idle::is_paused()
            && !crate::idle::is_display_paused()
            && crate::idle::is_in_whitelist_app())
        || app
            .webview_windows()
            .keys()
            .any(|label| label == "fullscreen" || label.starts_with("fullscreen_"))
}

pub fn start_water_timer(app_handle: AppHandle) {
    if WATER_TIMER_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    info!("Water reminder timer started");
    std::thread::spawn(move || loop {
        tick(&app_handle);
        std::thread::sleep(Duration::from_secs(2));
    });
}

pub fn display_state_changed(app: &AppHandle) {
    tick(app);
}

fn tick(app: &AppHandle) {
    refresh_workbench(app);
    let blocked = reminders_blocked(app);
    let mut close_popup = false;
    let mut dismiss_id = None;
    let mut payload = None;
    let mut snapshot = None;
    if let Some(state) = app.try_state::<crate::AppState>() {
        if let Ok(mut config) = state.config.lock() {
            if let Ok(mut session) = WATER_SESSION.lock() {
                let previous_date = session.date.clone();
                let previous_id = session.ticket.map(|ticket| ticket.id);
                let changed_day = synchronize_day(&mut config.water, &mut session);
                close_popup = !previous_date.is_empty() && previous_date != session.date;
                if changed_day {
                    let _ = config.save();
                }
                let ordinary_allowed = config.water.enabled
                    && (config.water.workbench_path.is_none() || workbench_sync_error().is_none())
                    && in_active_hours(
                        chrono::Local::now().hour(),
                        config.water.start_hour,
                        config.water.end_hour,
                    )
                    && !reached_goal(config.water.stats.total_ml, config.water.daily_goal_ml);
                if !ordinary_allowed && session.ticket.is_some_and(|ticket| !ticket.explicit) {
                    close_popup |= session.suspend();
                }
                if ordinary_allowed && session.ticket.is_none() {
                    let minutes = current_minutes_of_day();
                    if config.water.schedule_enabled {
                        if let Some(idx) = find_current_slot(minutes) {
                            if !config
                                .water
                                .stats
                                .schedule_completed
                                .get(idx)
                                .copied()
                                .unwrap_or(false)
                            {
                                session.request(Some(idx), false);
                            }
                        }
                    } else if session.interval_remaining(
                        Duration::from_secs(u64::from(config.water.interval_minutes.max(1)) * 60),
                        Instant::now(),
                    ) == 0
                    {
                        session.request(None, false);
                    }
                }
                let explicit = session.ticket.is_some_and(|ticket| ticket.explicit);
                if !crate::display::screen_is_active() || (blocked && !explicit) {
                    close_popup |= session.suspend();
                } else if ordinary_allowed || explicit {
                    if let Some(ticket) = session.queue(Instant::now()) {
                        payload = Some(reminder_payload(ticket, &config.water));
                    }
                }
                if changed_day || previous_date != session.date {
                    snapshot = Some(config.water.clone());
                }
                if close_popup {
                    dismiss_id = previous_id;
                }
            }
        }
    }
    if close_popup {
        if let Some(id) = dismiss_id {
            crate::water_popup::close(app, id);
        }
    }
    if let Some(config) = snapshot {
        emit_updated(app, &config);
    }
    if let Some(payload) = payload {
        queue_popup(app, payload);
    }
}

fn queue_popup(app: &AppHandle, payload: WaterReminder) {
    let id = payload.reminder_id;
    let queued = enqueue_popup(app.clone(), payload);
    if let Err(error) = queued {
        log::error!("Cannot queue water reminder window: {}", error);
        if let Ok(mut session) = WATER_SESSION.lock() {
            if let Some(ticket) = session.ticket.as_mut() {
                if ticket.id == id && ticket.phase == ReminderPhase::Queued {
                    ticket.phase = ReminderPhase::Pending;
                }
            }
        }
    }
}

fn enqueue_popup(app: AppHandle, payload: WaterReminder) -> Result<(), String> {
    let mut sender = POPUP_SENDER.lock().map_err(|error| error.to_string())?;
    if sender.is_none() {
        let (tx, rx) = mpsc::channel::<(AppHandle, WaterReminder)>();
        std::thread::Builder::new()
            .name("mouban-water-popup".into())
            .spawn(move || {
                for (app, payload) in rx {
                    let shown = with_current_reminder(payload.reminder_id, || {
                        crate::water_popup::show(&app, &payload)
                    });
                    if shown && is_current_reminder(payload.reminder_id) {
                        let _ = app.emit("water-reminder", payload);
                    } else {
                        crate::water_popup::close(&app, payload.reminder_id);
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        *sender = Some(tx);
    }
    let queued = sender
        .as_ref()
        .expect("popup sender was initialized")
        .send((app, payload))
        .map_err(|error| error.to_string());
    if queued.is_err() {
        *sender = None;
    }
    queued
}

/// Keep the session lock out of rendering, including WebView2 construction and
/// callbacks. A concurrent snooze, cancel or day change invalidates completion.
fn render_current_reminder(
    session: &Mutex<WaterSession>,
    id: u64,
    active: impl Fn() -> bool,
    show: impl FnOnce() -> bool,
) -> bool {
    {
        let Ok(mut session) = session.lock() else {
            return false;
        };
        if !active() {
            session.suspend();
            return false;
        }
        if !session.begin_show(id) {
            return false;
        }
    }
    let rendered = show();
    let Ok(mut session) = session.lock() else {
        return false;
    };
    if !active() {
        session.suspend();
        return false;
    }
    session.finish_show(id, rendered)
}

pub fn with_current_reminder(id: u64, show: impl FnOnce() -> bool) -> bool {
    render_current_reminder(&WATER_SESSION, id, crate::display::screen_is_active, show)
}

pub fn is_current_reminder(id: u64) -> bool {
    crate::display::screen_is_active()
        && WATER_SESSION
            .lock()
            .is_ok_and(|session| session.require_showing(id).is_ok())
}

pub fn get_reminder(app: &AppHandle) -> Option<WaterReminder> {
    let state = app.try_state::<crate::AppState>()?;
    let config = state.config.lock().ok()?;
    let session = WATER_SESSION.lock().ok()?;
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    if session.date != today || config.water.stats.today_date != today {
        return None;
    }
    session
        .ticket
        .filter(|ticket| matches!(ticket.phase, ReminderPhase::Queued | ReminderPhase::Showing))
        .map(|ticket| reminder_payload(ticket, &config.water))
}

pub fn show_reminder(app: &AppHandle) -> Result<WaterReminder, String> {
    let state = app.try_state::<crate::AppState>().ok_or("喝水配置不可用")?;
    let (payload, previous_id) = {
        let mut config = state.config.lock().map_err(|_| "喝水配置暂时不可用")?;
        let mut session = WATER_SESSION.lock().map_err(|_| "喝水提醒暂时不可用")?;
        let previous_id = session.ticket.map(|ticket| ticket.id);
        if synchronize_day(&mut config.water, &mut session) {
            let _ = config.save();
        }
        // An unanswered card is reused. Explicitly testing again during snooze
        // creates a new ticket and invalidates commands from the previous card.
        if let Some(ticket) = session
            .ticket
            .filter(|ticket| matches!(ticket.phase, ReminderPhase::Queued | ReminderPhase::Showing))
        {
            return Ok(reminder_payload(ticket, &config.water));
        }
        session.cancel();
        let requested = session.request(None, true);
        let ticket = if crate::display::screen_is_active() {
            session
                .queue(Instant::now())
                .ok_or("暂时无法显示喝水提醒")?
        } else {
            requested
        };
        (reminder_payload(ticket, &config.water), previous_id)
    };
    if let Some(id) = previous_id {
        crate::water_popup::close(app, id);
    }
    queue_popup(app, payload.clone());
    Ok(payload)
}

pub fn snooze_reminder(app: &AppHandle, minutes: u32, id: u64) -> Result<WaterStatus, String> {
    let state = app.try_state::<crate::AppState>().ok_or("喝水配置不可用")?;
    let mut expired_id = None;
    let snapshot_result = (|| -> Result<WaterConfig, String> {
        let mut config = state.config.lock().map_err(|_| "喝水配置暂时不可用")?;
        let mut session = WATER_SESSION.lock().map_err(|_| "喝水提醒暂时不可用")?;
        let previous_id = session.ticket.map(|ticket| ticket.id);
        let previous_date = session.date.clone();
        if synchronize_day(&mut config.water, &mut session) {
            let _ = config.save();
        }
        if previous_date != session.date {
            expired_id = previous_id;
        }
        session.snooze(id, minutes, Instant::now())?;
        Ok(config.water.clone())
    })();
    if let Some(expired_id) = expired_id {
        crate::water_popup::close(app, expired_id);
    }
    let snapshot = snapshot_result?;
    crate::water_popup::close(app, id);
    Ok(emit_updated(app, &snapshot))
}

pub fn confirm_reminder(app: &AppHandle, id: u64) -> Result<WaterStatus, String> {
    record_drink_checked(app, None, Some(id))
}

/// Called with the config lock still held, so no old scheduling snapshot can
/// acquire a new ticket after a setting is changed.
pub fn config_changed() -> Option<u64> {
    if let Ok(mut session) = WATER_SESSION.lock() {
        let previous_id = session.ticket.map(|ticket| ticket.id);
        session.cancel();
        return previous_id;
    }
    None
}

pub fn publish_config_change(app: &AppHandle, previous_id: Option<u64>) {
    if let Some(id) = previous_id {
        crate::water_popup::close(app, id);
    }
    let snapshot = app
        .try_state::<crate::AppState>()
        .and_then(|state| state.config.lock().ok().map(|config| config.water.clone()));
    if let Some(config) = snapshot {
        emit_updated(app, &config);
    }
}

fn emit_updated(app: &AppHandle, config: &WaterConfig) -> WaterStatus {
    let status = get_water_status(config);
    let _ = app.emit("water-updated", status.clone());
    status
}

fn workbench_sync_error() -> Option<String> {
    WORKBENCH_SYNC_ERROR
        .lock()
        .ok()
        .and_then(|error| error.clone())
}

fn set_workbench_sync_error(error: Option<String>) -> bool {
    let Ok(mut current) = WORKBENCH_SYNC_ERROR.lock() else {
        return false;
    };
    if *current == error {
        return false;
    }
    *current = error;
    true
}

fn workbench_drink_time(updated: Option<&str>) -> Option<String> {
    updated
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .map(|time| {
            time.with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string()
        })
}

pub fn set_goal(
    app: &AppHandle,
    goal_ml: u32,
    expected_goal_ml: u32,
) -> Result<WaterConfig, String> {
    if goal_ml == 0 {
        return Err("每日目标须大于 0 ml。".into());
    }
    let state = app.state::<crate::AppState>();
    let (water, previous_id) = {
        let mut config = state.config.lock().map_err(|_| "喝水设置暂时不可用。")?;
        let committed_to_shared_file = if let Some(path) = config.water.workbench_path.as_deref() {
            let date = chrono::Local::now().format("%Y-%m-%d").to_string();
            crate::water_sync::set_goal_ml(
                std::path::Path::new(path),
                &date,
                goal_ml,
                expected_goal_ml,
            )?;
            true
        } else {
            if config.water.daily_goal_ml != expected_goal_ml
                && config.water.daily_goal_ml != goal_ml
            {
                return Err("喝水目标刚刚变化，请查看新目标后重新调整。".into());
            }
            false
        };
        let old_goal = config.water.daily_goal_ml;
        config.water.daily_goal_ml = goal_ml;
        if let Err(error) = config.save() {
            if !committed_to_shared_file {
                config.water.daily_goal_ml = old_goal;
                return Err(error.to_string());
            }
            // The shared definition has committed. Report success and let polling
            // repair the local cache instead of encouraging a duplicate write.
            log::warn!(
                "Shared water goal saved; local cache save failed: {}",
                error
            );
        }
        (config.water.clone(), config_changed())
    };
    publish_config_change(app, previous_id);
    Ok(water)
}

/// The shared phone record is authoritative, including reductions and tombstones.
/// Polling never creates an empty daily record or adds cached desktop totals.
fn refresh_workbench(app: &AppHandle) {
    let Some(state) = app.try_state::<crate::AppState>() else {
        return;
    };
    let mut dismiss_id = None;
    let mut publish = None;
    if let Ok(mut config) = state.config.lock() {
        let Some(path) = config.water.workbench_path.clone() else {
            return;
        };
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        match crate::water_sync::read_snapshot(std::path::Path::new(&path), &today) {
            Ok(remote) => {
                let error_changed = set_workbench_sync_error(None);
                let last_time = workbench_drink_time(remote.updated.as_deref());
                let changed = config.water.stats.today_date != today
                    || config.water.stats.total_ml != remote.total_ml
                    || config.water.daily_goal_ml != remote.goal_ml
                    || config.water.stats.last_drink_time != last_time;
                if changed {
                    let Ok(mut session) = WATER_SESSION.lock() else {
                        return;
                    };
                    dismiss_id = session.ticket.map(|ticket| ticket.id);
                    session.cancel();
                    config.water.check_and_reset_daily();
                    config.water.stats.total_ml = remote.total_ml;
                    config.water.stats.drink_count = remote.cups.ceil() as u32;
                    config.water.stats.last_drink_time = last_time;
                    config.water.daily_goal_ml = remote.goal_ml;
                    let elapsed = config
                        .water
                        .stats
                        .last_drink_time
                        .as_deref()
                        .and_then(|time| chrono::NaiveTime::parse_from_str(time, "%H:%M:%S").ok())
                        .map(|time| {
                            chrono::Local::now()
                                .time()
                                .signed_duration_since(time)
                                .num_seconds()
                                .max(0) as u64
                        })
                        .unwrap_or(0);
                    session.last_drink_at = Some(
                        Instant::now()
                            .checked_sub(Duration::from_secs(elapsed))
                            .unwrap_or_else(Instant::now),
                    );
                    if let Err(error) = config.save() {
                        log::warn!(
                            "Workbench water synced, local cache could not be saved: {}",
                            error
                        );
                    }
                }
                if changed || error_changed {
                    publish = Some(config.water.clone());
                }
            }
            Err(error) => {
                if set_workbench_sync_error(Some(error)) {
                    publish = Some(config.water.clone());
                }
            }
        }
    }
    if let Some(id) = dismiss_id {
        crate::water_popup::close(app, id);
    }
    if let Some(config) = publish {
        emit_updated(app, &config);
    }
}

fn record_drink_checked(
    app: &AppHandle,
    ml: Option<u32>,
    id: Option<u64>,
) -> Result<WaterStatus, String> {
    let state = app.try_state::<crate::AppState>().ok_or("喝水配置不可用")?;
    let mut expired_id = None;
    let snapshot_result = (|| -> Result<(WaterConfig, Option<u64>), String> {
        // Always acquire config before session; window creation needs no config.
        let mut config = state.config.lock().map_err(|_| "喝水配置暂时不可用")?;
        let mut session = WATER_SESSION.lock().map_err(|_| "喝水提醒暂时不可用")?;
        let previous_id = session.ticket.map(|ticket| ticket.id);
        let previous_date = session.date.clone();
        if synchronize_day(&mut config.water, &mut session) {
            let _ = config.save();
        }
        if previous_date != session.date {
            expired_id = previous_id;
        }
        let ticket = if let Some(id) = id {
            Some(session.require_showing(id)?)
        } else {
            None
        };
        let amount = ml.unwrap_or(config.water.cup_size_ml);
        if amount == 0 {
            return Err("请先设置每杯水量".into());
        }
        let remote = if let Some(path) = config.water.workbench_path.as_deref() {
            let date = chrono::Local::now().format("%Y-%m-%d").to_string();
            match crate::water_sync::add_ml(std::path::Path::new(path), &date, amount) {
                Ok(snapshot) => {
                    set_workbench_sync_error(None);
                    Some(snapshot)
                }
                Err(error) => {
                    set_workbench_sync_error(Some(error.clone()));
                    return Err(error);
                }
            }
        } else {
            None
        };
        let (total, count) = if let Some(snapshot) = &remote {
            (snapshot.total_ml, snapshot.cups.ceil() as u32)
        } else {
            (
                config
                    .water
                    .stats
                    .total_ml
                    .checked_add(amount)
                    .ok_or("饮水统计数值过大")?,
                config
                    .water
                    .stats
                    .drink_count
                    .checked_add(1)
                    .ok_or("饮水次数数值过大")?,
            )
        };
        let old_water = config.water.clone();
        if let Some(snapshot) = &remote {
            config.water.daily_goal_ml = snapshot.goal_ml;
        }
        config.water.stats.total_ml = total;
        config.water.stats.drink_count = count;
        config.water.stats.last_drink_time =
            Some(chrono::Local::now().format("%H:%M:%S").to_string());
        if config.water.schedule_enabled {
            if let Some(idx) = ticket
                .and_then(|ticket| ticket.slot)
                .or_else(|| find_current_slot(current_minutes_of_day()))
            {
                if config.water.stats.schedule_completed.len() < WATER_SCHEDULE.len() {
                    config
                        .water
                        .stats
                        .schedule_completed
                        .resize(WATER_SCHEDULE.len(), false);
                }
                config.water.stats.schedule_completed[idx] = true;
            }
        }
        if let Err(error) = config.save() {
            if remote.is_some() {
                // The shared file already committed the drink. Retrying would add it twice.
                log::warn!(
                    "Water recorded in Workbench; local cache save failed: {}",
                    error
                );
            } else {
                config.water = old_water;
                return Err(format!("饮水记录保存失败：{}", error));
            }
        }
        session.drank(Instant::now());
        info!("Recorded drink: {}ml, total: {}ml", amount, total);
        Ok((config.water.clone(), previous_id))
    })();
    // Day synchronization invalidates yesterday's ticket before checking a
    // click. Close that old window even if the click is correctly rejected.
    if let Some(expired_id) = expired_id {
        crate::water_popup::close(app, expired_id);
    }
    let (snapshot, previous_id) = snapshot_result?;
    if let Some(id) = previous_id {
        crate::water_popup::close(app, id);
    }
    Ok(emit_updated(app, &snapshot))
}

pub fn record_drink(app: &AppHandle, ml: u32) -> Result<WaterStatus, String> {
    record_drink_checked(app, Some(ml), None)
}

pub fn drink_one_cup(app: &AppHandle) -> Result<WaterStatus, String> {
    record_drink_checked(app, None, None)
}

#[cfg(test)]
mod water_session_tests {
    use super::{
        in_active_hours, reached_goal, render_current_reminder, ReminderPhase, WaterSession,
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    fn showing(now: Instant) -> WaterSession {
        let mut session = WaterSession::new();
        session.begin_day("2026-10-03", now);
        session.request(None, false);
        session.queue(now).unwrap();
        session.ticket.as_mut().unwrap().phase = ReminderPhase::Showing;
        session
    }

    #[test]
    fn an_unanswered_card_does_not_stack_or_restart_the_interval() {
        let now = Instant::now();
        let mut session = showing(now);
        let id = session.ticket.unwrap().id;
        for n in 0..100 {
            assert_eq!(session.request(None, false).id, id);
            assert!(session.queue(now + Duration::from_secs(n * 1800)).is_none());
        }
        assert_eq!(session.last_drink_at, Some(now));
        assert_eq!(session.ticket.unwrap().phase, ReminderPhase::Showing);
    }

    #[test]
    fn snooze_invalidates_old_clicks_and_waits_for_the_exact_deadline() {
        let now = Instant::now();
        let mut session = showing(now);
        let old_id = session.ticket.unwrap().id;
        session.snooze(old_id, 5, now).unwrap();
        let new_id = session.ticket.unwrap().id;
        assert_ne!(old_id, new_id);
        assert!(session.require_showing(old_id).is_err());
        assert!(session.snooze(old_id, 10, now).is_err());
        assert_eq!(session.last_drink_at, Some(now));
        assert_eq!(session.next_seconds(Duration::from_secs(1800), now), 300);
        assert!(session.queue(now + Duration::from_secs(299)).is_none());
        assert_eq!(
            session.queue(now + Duration::from_secs(300)).unwrap().id,
            new_id
        );
        assert!(session.queue(now + Duration::from_secs(301)).is_none());
    }

    #[test]
    fn invalid_snooze_leaves_the_current_card_unchanged() {
        let now = Instant::now();
        let mut session = showing(now);
        let id = session.ticket.unwrap().id;
        for minutes in [0, 1, 15, u32::MAX] {
            assert!(session.snooze(id, minutes, now).is_err());
            assert!(session.require_showing(id).is_ok());
        }
    }

    #[test]
    fn confirmed_drink_cancels_card_and_only_once_restarts_interval() {
        let now = Instant::now();
        let mut session = showing(now);
        let id = session.ticket.unwrap().id;
        assert!(session.require_showing(id).is_ok());
        let drank_at = now + Duration::from_secs(100);
        session.drank(drank_at);
        assert!(session.require_showing(id).is_err());
        assert!(session.ticket.is_none());
        assert_eq!(
            session.interval_remaining(Duration::from_secs(1800), drank_at),
            1800
        );
        assert_eq!(
            session.interval_remaining(
                Duration::from_secs(1800),
                drank_at + Duration::from_secs(1799)
            ),
            1
        );
    }

    #[test]
    fn ordinary_drink_also_cancels_a_snoozed_card() {
        let now = Instant::now();
        let mut session = showing(now);
        let id = session.ticket.unwrap().id;
        session.snooze(id, 10, now).unwrap();
        session.drank(now + Duration::from_secs(1));
        assert!(session.ticket.is_none());
        assert_eq!(
            session.next_seconds(Duration::from_secs(1800), now + Duration::from_secs(1)),
            1800
        );
    }

    #[test]
    fn changing_interval_preserves_the_last_drink_anchor() {
        let now = Instant::now();
        let mut session = showing(now);
        let id = session.ticket.unwrap().id;
        session.cancel();
        assert!(session.require_showing(id).is_err());
        assert_eq!(
            session.interval_remaining(Duration::from_secs(3600), now + Duration::from_secs(600)),
            3000
        );
    }

    #[test]
    fn blocking_does_not_drop_a_due_reminder_or_cancel_snooze() {
        let now = Instant::now();
        let mut session = showing(now);
        let id = session.ticket.unwrap().id;
        assert!(session.suspend());
        assert!(session.require_showing(id).is_err());
        let new_id = session.queue(now + Duration::from_secs(60)).unwrap().id;
        assert_ne!(new_id, id);
        session.ticket.as_mut().unwrap().phase = ReminderPhase::Showing;
        assert!(session.require_showing(id).is_err());
        session.snooze(new_id, 10, now).unwrap();
        assert!(!session.suspend());
        assert_eq!(
            session.next_seconds(Duration::from_secs(1800), now + Duration::from_secs(100)),
            500
        );
    }

    #[test]
    fn failing_to_replace_an_old_window_retries_instead_of_claiming_showing() {
        let now = Instant::now();
        let mut session = showing(now);
        let old_id = session.ticket.unwrap().id;
        session.cancel();
        let new_id = session.request(None, true).id;
        session.queue(now).unwrap();
        assert!(session.begin_show(new_id));
        assert!(!session.finish_show(new_id, false));
        assert_eq!(session.ticket.unwrap().phase, ReminderPhase::Pending);
        assert!(session.require_showing(old_id).is_err());
        assert!(session.require_showing(new_id).is_err());
        session.queue(now + Duration::from_secs(2)).unwrap();
        assert!(session.begin_show(new_id));
        assert!(session.finish_show(new_id, true));
        assert!(session.require_showing(new_id).is_ok());
        assert!(session.require_showing(old_id).is_err());
    }

    #[test]
    fn daily_reset_clears_old_snooze_and_stale_confirmation() {
        let now = Instant::now();
        let mut session = showing(now);
        let id = session.ticket.unwrap().id;
        session.snooze(id, 10, now).unwrap();
        let tomorrow = now + Duration::from_secs(86400);
        assert!(session.begin_day("2026-10-04", tomorrow));
        assert!(session.ticket.is_none());
        assert!(session.require_showing(id).is_err());
        assert_eq!(
            session.interval_remaining(Duration::from_secs(1800), tomorrow),
            1800
        );
        assert!(!session.begin_day("2026-10-04", tomorrow + Duration::from_secs(30)));
        assert_eq!(session.last_drink_at, Some(tomorrow));
    }

    fn queued_session(now: Instant) -> (Mutex<WaterSession>, u64) {
        let mut session = WaterSession::new();
        session.begin_day("2026-10-03", now);
        let id = session.request(None, true).id;
        session.queue(now).unwrap();
        (Mutex::new(session), id)
    }

    #[test]
    fn renderer_can_reenter_session_without_deadlocking() {
        let (session, id) = queued_session(Instant::now());
        assert!(render_current_reminder(
            &session,
            id,
            || true,
            || {
                let reentered = session
                    .try_lock()
                    .expect("render must not hold session lock");
                assert!(reentered.require_showing(id).is_ok());
                true
            }
        ));
    }

    #[test]
    fn snooze_during_creation_invalidates_completion_without_recording_a_drink() {
        let now = Instant::now();
        let (session, id) = queued_session(now);
        assert!(!render_current_reminder(
            &session,
            id,
            || true,
            || {
                session.try_lock().unwrap().snooze(id, 5, now).unwrap();
                true
            }
        ));
        let session = session.lock().unwrap();
        assert!(session.require_showing(id).is_err());
        assert!(matches!(
            session.ticket.unwrap().phase,
            ReminderPhase::Snoozed(_)
        ));
        assert_eq!(session.last_drink_at, Some(now));
        assert_eq!(session.next_seconds(Duration::from_secs(1800), now), 300);
    }

    #[test]
    fn canceled_creation_cannot_overwrite_a_new_showing_ticket() {
        let now = Instant::now();
        let (session, id) = queued_session(now);
        let mut replacement = 0;
        assert!(!render_current_reminder(
            &session,
            id,
            || true,
            || {
                let mut session = session.try_lock().unwrap();
                session.cancel();
                replacement = session.request(None, true).id;
                session.queue(now).unwrap();
                assert!(session.begin_show(replacement));
                true
            }
        ));
        let session = session.lock().unwrap();
        assert!(session.require_showing(id).is_err());
        assert!(session.require_showing(replacement).is_ok());
        assert_eq!(session.last_drink_at, Some(now));
    }

    #[test]
    fn screen_off_during_creation_leaves_reminder_pending() {
        let now = Instant::now();
        let (session, id) = queued_session(now);
        let active = AtomicBool::new(true);
        assert!(!render_current_reminder(
            &session,
            id,
            || active.load(Ordering::Relaxed),
            || {
                active.store(false, Ordering::Relaxed);
                true
            }
        ));
        let session = session.lock().unwrap();
        assert!(session.require_showing(id).is_err());
        assert_eq!(session.ticket.unwrap().phase, ReminderPhase::Pending);
        assert_eq!(session.last_drink_at, Some(now));
    }

    #[test]
    fn goal_and_active_hours_have_explicit_boundaries() {
        assert!(!reached_goal(1999, 2000));
        assert!(reached_goal(2000, 2000));
        assert!(reached_goal(2500, 2000));
        assert!(!reached_goal(2500, 0));
        assert!(!in_active_hours(7, 8, 22));
        assert!(in_active_hours(8, 8, 22));
        assert!(!in_active_hours(22, 8, 22));
        assert!(in_active_hours(23, 22, 8));
        assert!(in_active_hours(7, 22, 8));
        assert!(!in_active_hours(12, 22, 8));
    }
}
