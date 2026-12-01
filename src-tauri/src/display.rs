use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

// DISPLAY_CORE_START
struct DisplayActivity {
    display_on: bool,
    locked: bool,
    suspended: bool,
    activation_revision: u64,
    active_since: Instant,
    accumulated: Duration,
}

impl DisplayActivity {
    fn new(now: Instant) -> Self {
        Self {
            display_on: true,
            locked: false,
            suspended: false,
            activation_revision: 0,
            active_since: now,
            accumulated: Duration::ZERO,
        }
    }

    fn active(&self) -> bool {
        self.display_on && !self.locked && !self.suspended
    }

    fn elapsed(&self, now: Instant) -> Duration {
        self.accumulated
            + if self.active() {
                now.saturating_duration_since(self.active_since)
            } else {
                Duration::ZERO
            }
    }

    fn update(&mut self, now: Instant, change: impl FnOnce(&mut Self)) -> bool {
        let was_active = self.active();
        let accumulated = self.elapsed(now);
        change(self);
        let active = self.active();
        if was_active != active {
            self.accumulated = accumulated;
            self.active_since = now;
            if active {
                self.activation_revision = self.activation_revision.saturating_add(1);
            }
        }
        was_active != active
    }

    fn display_value(&mut self, value: u32, now: Instant) -> bool {
        // Windows: 0 = off, 1 = on, 2 = dimmed. Dimmed is still a lit screen.
        if value > 2 {
            return false;
        }
        self.update(now, |state| state.display_on = value != 0)
    }

    fn lock(&mut self, locked: bool, now: Instant) -> bool {
        self.update(now, |state| state.locked = locked)
    }

    fn suspend(&mut self, suspended: bool, now: Instant) -> bool {
        self.update(now, |state| {
            state.suspended = suspended;
            if suspended {
                state.display_on = false;
            }
        })
    }
}
// DISPLAY_CORE_END

static ACTIVITY: OnceLock<Mutex<DisplayActivity>> = OnceLock::new();

fn activity() -> &'static Mutex<DisplayActivity> {
    ACTIVITY.get_or_init(|| {
        let state = DisplayActivity::new(Instant::now());
        #[cfg(target_os = "windows")]
        let state = DisplayActivity {
            // Wait for the initial current-state callback; startup while already
            // off/locked must never count unobserved screen time.
            display_on: false,
            ..state
        };
        Mutex::new(state)
    })
}

pub fn screen_is_active() -> bool {
    activation_state().0
}

/// A revision advances only when an inactive display/session becomes active.
/// Repeated on/unlock notifications cannot expire a manual pause.
pub fn activation_state() -> (bool, u64) {
    activity()
        .lock()
        .map(|state| (state.active(), state.activation_revision))
        .unwrap_or((false, 0))
}

/// Monotonic time for which the Windows session had a lit, unlocked display.
pub fn active_elapsed() -> Duration {
    activity()
        .lock()
        .map(|state| state.elapsed(Instant::now()))
        .unwrap_or(Duration::ZERO)
}

#[cfg(not(target_os = "windows"))]
pub fn start(_app: tauri::AppHandle) -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn start(app: tauri::AppHandle) -> Result<(), String> {
    windows_monitor::start(app)
}

#[cfg(target_os = "windows")]
mod windows_monitor {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, OnceLock};
    use std::time::{Duration, Instant};
    use tauri::AppHandle;
    use windows::core::{w, PWSTR};
    use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Power::{
        PowerRegisterSuspendResumeNotification, PowerSettingRegisterNotification,
        PowerSettingUnregisterNotification, PowerUnregisterSuspendResumeNotification,
        DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS, HPOWERNOTIFY, POWERBROADCAST_SETTING,
    };
    use windows::Win32::System::RemoteDesktop::{
        WTSFreeMemory, WTSQuerySessionInformationW, WTSRegisterSessionNotification,
        WTSSessionInfoEx, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION, WTSINFOEXW,
        WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
        WTS_SESSIONSTATE_UNLOCK,
    };
    use windows::Win32::System::SystemServices::GUID_SESSION_DISPLAY_STATUS;
    use windows::Win32::UI::WindowsAndMessaging::*;

    static STARTED: AtomicBool = AtomicBool::new(false);
    static TRANSITIONS: OnceLock<mpsc::Sender<()>> = OnceLock::new();

    fn notify_transition(changed: bool) {
        if !changed {
            return;
        }
        log::info!("Display/session active: {}", super::screen_is_active());
        // Native callbacks must not wait on configuration/session locks or
        // storage. One background receiver preserves transition ordering.
        if let Some(transitions) = TRANSITIONS.get() {
            if let Err(error) = transitions.send(()) {
                log::error!("Cannot dispatch display/session transition: {}", error);
            }
        }
    }

    unsafe fn current_locked() -> Option<bool> {
        let mut buffer = PWSTR::null();
        let mut bytes = 0;
        if WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        )
        .is_err()
        {
            return None;
        }
        let locked = if !buffer.is_null() && bytes as usize >= std::mem::size_of::<WTSINFOEXW>() {
            let info = &*buffer.0.cast::<WTSINFOEXW>();
            if info.Level == 1 {
                match info.Data.WTSInfoExLevel1.SessionFlags as u32 {
                    WTS_SESSIONSTATE_LOCK => Some(true),
                    WTS_SESSIONSTATE_UNLOCK => Some(false),
                    _ => None,
                }
            } else {
                None
            }
        } else {
            None
        };
        if !buffer.is_null() {
            WTSFreeMemory(buffer.0.cast());
        }
        locked
    }

    unsafe extern "system" fn power_callback(
        _context: *const core::ffi::c_void,
        event: u32,
        setting: *const core::ffi::c_void,
    ) -> u32 {
        let now = Instant::now();
        let changed = match event {
            PBT_POWERSETTINGCHANGE if !setting.is_null() => {
                let setting = &*setting.cast::<POWERBROADCAST_SETTING>();
                if setting.PowerSetting == GUID_SESSION_DISPLAY_STATUS && setting.DataLength >= 4 {
                    // Data is a Windows flexible-array member containing a DWORD.
                    let value = setting.Data.as_ptr().cast::<u32>().read_unaligned();
                    super::activity()
                        .lock()
                        .map(|mut state| state.display_value(value, now))
                        .unwrap_or(false)
                } else {
                    false
                }
            }
            PBT_APMSUSPEND => super::activity()
                .lock()
                .map(|mut state| state.suspend(true, now))
                .unwrap_or(false),
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => super::activity()
                .lock()
                .map(|mut state| state.suspend(false, now))
                .unwrap_or(false),
            _ => false,
        };
        notify_transition(changed);
        0
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let now = Instant::now();
        match message {
            WM_WTSSESSION_CHANGE => {
                let locked = match wparam.0 as u32 {
                    WTS_SESSION_LOCK => Some(true),
                    WTS_SESSION_UNLOCK => Some(false),
                    WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT => Some(true),
                    WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => current_locked(),
                    _ => None,
                };
                if let Some(locked) = locked {
                    let changed = super::activity()
                        .lock()
                        .map(|mut state| state.lock(locked, now))
                        .unwrap_or(false);
                    notify_transition(changed);
                }
                return LRESULT(0);
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, message, wparam, lparam)
    }

    pub fn start(app: AppHandle) -> Result<(), String> {
        if STARTED.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let (transition_tx, transition_rx) = mpsc::channel();
        let app_for_status = app.clone();
        std::thread::Builder::new()
            .name("mouban-display-state".into())
            .spawn(move || {
                for () in transition_rx {
                    crate::idle::display_state_changed(&app_for_status);
                    crate::water::display_state_changed(&app_for_status);
                    crate::publish_status(&app_for_status);
                }
            })
            .map_err(|error| {
                STARTED.store(false, Ordering::SeqCst);
                error.to_string()
            })?;
        let _ = TRANSITIONS.set(transition_tx);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("eyecare-display-events".into())
            .spawn(move || unsafe {
                let result = (|| -> Result<_, String> {
                    let module = GetModuleHandleW(None).map_err(|error| error.to_string())?;
                    let instance = HINSTANCE(module.0);
                    let class = WNDCLASSW {
                        lpfnWndProc: Some(window_proc),
                        hInstance: instance,
                        lpszClassName: w!("EyeCareDisplayEvents"),
                        ..Default::default()
                    };
                    if RegisterClassW(&class) == 0 {
                        return Err(windows::core::Error::from_win32().to_string());
                    }
                    // A dedicated hidden window receives session events without
                    // touching Tauri's WndProc. Power events use registered callbacks.
                    let hwnd = CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        w!("EyeCareDisplayEvents"),
                        w!("EyeCare display events"),
                        WS_OVERLAPPED,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        instance,
                        None,
                    )
                    .map_err(|error| error.to_string())?;
                    if let Err(error) =
                        WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION)
                    {
                        let _ = DestroyWindow(hwnd);
                        return Err(error.to_string());
                    }
                    if let Some(locked) = current_locked() {
                        let changed = super::activity()
                            .lock()
                            .map(|mut state| state.lock(locked, Instant::now()))
                            .unwrap_or(false);
                        notify_transition(changed);
                    }
                    let subscription = Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                        Callback: Some(power_callback),
                        Context: std::ptr::null_mut(),
                    });
                    let recipient = HANDLE(
                        (&*subscription as *const DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS)
                            .cast_mut()
                            .cast(),
                    );
                    let mut display_notification = std::ptr::null_mut();
                    // Unlike a change-only window subscription, this API explicitly
                    // supplies the current setting immediately after registration.
                    let error = PowerSettingRegisterNotification(
                        &GUID_SESSION_DISPLAY_STATUS,
                        DEVICE_NOTIFY_CALLBACK,
                        recipient,
                        &mut display_notification,
                    );
                    if error.0 != 0 {
                        let _ = WTSUnRegisterSessionNotification(hwnd);
                        let _ = DestroyWindow(hwnd);
                        return Err(format!("注册显示状态监听失败：Windows 错误 {}", error.0));
                    }
                    let display_notification = HPOWERNOTIFY(display_notification as isize);
                    let mut suspend_notification = std::ptr::null_mut();
                    let error = PowerRegisterSuspendResumeNotification(
                        DEVICE_NOTIFY_CALLBACK,
                        recipient,
                        &mut suspend_notification,
                    );
                    if error.0 != 0 {
                        let _ = PowerSettingUnregisterNotification(display_notification);
                        let _ = WTSUnRegisterSessionNotification(hwnd);
                        let _ = DestroyWindow(hwnd);
                        return Err(format!("注册睡眠状态监听失败：Windows 错误 {}", error.0));
                    }
                    let suspend_notification = HPOWERNOTIFY(suspend_notification as isize);
                    Ok((
                        hwnd,
                        display_notification,
                        suspend_notification,
                        subscription,
                    ))
                })();
                let (hwnd, display_notification, suspend_notification, _subscription) = match result
                {
                    Ok(handles) => {
                        let _ = ready_tx.send(Ok(()));
                        handles
                    }
                    Err(error) => {
                        STARTED.store(false, Ordering::SeqCst);
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                log::info!("Windows display power/session notifications registered");
                let mut message = MSG::default();
                while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                let _ = WTSUnRegisterSessionNotification(hwnd);
                let _ = PowerSettingUnregisterNotification(display_notification);
                let _ = PowerUnregisterSuspendResumeNotification(suspend_notification);
                let _ = DestroyWindow(hwnd);
                STARTED.store(false, Ordering::SeqCst);
            })
            .map_err(|error| error.to_string())?;
        ready_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|error| format!("显示状态监听启动失败：{}", error))?
    }
}

#[cfg(test)]
mod tests {
    use super::DisplayActivity;
    use std::time::{Duration, Instant};

    #[test]
    fn activation_revision_advances_only_after_real_inactive_time() {
        let now = Instant::now();
        let mut state = DisplayActivity::new(now);
        state.display_value(1, now + Duration::from_secs(1));
        state.display_value(2, now + Duration::from_secs(2));
        state.lock(false, now + Duration::from_secs(3));
        assert_eq!(state.activation_revision, 0);
        state.display_value(0, now + Duration::from_secs(10));
        assert_eq!(state.activation_revision, 0);
        state.display_value(1, now + Duration::from_secs(20));
        assert_eq!(state.activation_revision, 1);
        state.display_value(1, now + Duration::from_secs(21));
        state.lock(false, now + Duration::from_secs(22));
        assert_eq!(state.activation_revision, 1);
    }

    #[test]
    fn activation_revision_waits_for_both_display_and_unlock() {
        let now = Instant::now();
        let mut state = DisplayActivity::new(now);
        state.lock(true, now + Duration::from_secs(10));
        state.display_value(0, now + Duration::from_secs(20));
        state.display_value(1, now + Duration::from_secs(30));
        assert_eq!(state.activation_revision, 0);
        state.lock(false, now + Duration::from_secs(40));
        assert_eq!(state.activation_revision, 1);
        state.suspend(true, now + Duration::from_secs(50));
        state.suspend(false, now + Duration::from_secs(60));
        assert_eq!(state.activation_revision, 1);
        state.display_value(1, now + Duration::from_secs(70));
        assert_eq!(state.activation_revision, 2);
        assert_eq!(
            state.elapsed(now + Duration::from_secs(80)),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn startup_waits_for_current_display_state_and_unlock() {
        let now = Instant::now();
        let mut state = DisplayActivity {
            display_on: false,
            ..DisplayActivity::new(now)
        };
        state.lock(true, now + Duration::from_secs(1));
        assert!(!state.display_value(1, now + Duration::from_secs(2)));
        assert_eq!(
            state.elapsed(now + Duration::from_secs(100)),
            Duration::ZERO
        );
        assert!(state.lock(false, now + Duration::from_secs(100)));
        assert_eq!(
            state.elapsed(now + Duration::from_secs(110)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn only_lit_time_is_counted_across_display_off_and_on() {
        let now = Instant::now();
        let mut state = DisplayActivity::new(now);
        assert!(state.display_value(0, now + Duration::from_secs(10)));
        assert_eq!(
            state.elapsed(now + Duration::from_secs(310)),
            Duration::from_secs(10)
        );
        assert!(state.display_value(1, now + Duration::from_secs(310)));
        assert_eq!(
            state.elapsed(now + Duration::from_secs(325)),
            Duration::from_secs(25)
        );
    }

    #[test]
    fn dimmed_or_no_keyboard_activity_still_counts() {
        let now = Instant::now();
        let mut state = DisplayActivity::new(now);
        assert!(!state.display_value(2, now + Duration::from_secs(10)));
        assert!(state.active());
        assert_eq!(
            state.elapsed(now + Duration::from_secs(600)),
            Duration::from_secs(600)
        );
    }

    #[test]
    fn display_on_does_not_resume_until_the_session_is_unlocked() {
        let now = Instant::now();
        let mut state = DisplayActivity::new(now);
        state.lock(true, now + Duration::from_secs(10));
        state.display_value(0, now + Duration::from_secs(20));
        assert!(!state.display_value(1, now + Duration::from_secs(300)));
        assert!(!state.active());
        assert!(state.lock(false, now + Duration::from_secs(310)));
        assert_eq!(
            state.elapsed(now + Duration::from_secs(315)),
            Duration::from_secs(15)
        );
    }

    #[test]
    fn unlock_does_not_resume_a_display_that_is_still_off() {
        let now = Instant::now();
        let mut state = DisplayActivity::new(now);
        state.lock(true, now + Duration::from_secs(5));
        state.display_value(0, now + Duration::from_secs(6));
        assert!(!state.lock(false, now + Duration::from_secs(300)));
        assert_eq!(
            state.elapsed(now + Duration::from_secs(310)),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn repeated_notifications_do_not_reset_or_double_count_elapsed_time() {
        let now = Instant::now();
        let mut state = DisplayActivity::new(now);
        state.display_value(0, now + Duration::from_secs(10));
        assert!(!state.display_value(0, now + Duration::from_secs(100)));
        state.display_value(1, now + Duration::from_secs(300));
        assert!(!state.display_value(1, now + Duration::from_secs(310)));
        assert_eq!(
            state.elapsed(now + Duration::from_secs(320)),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn system_resume_waits_for_the_real_display_state() {
        let now = Instant::now();
        let mut state = DisplayActivity::new(now);
        state.suspend(true, now + Duration::from_secs(10));
        assert!(!state.suspend(false, now + Duration::from_secs(600)));
        assert!(!state.active());
        state.display_value(1, now + Duration::from_secs(610));
        assert_eq!(
            state.elapsed(now + Duration::from_secs(620)),
            Duration::from_secs(20)
        );
    }
}
