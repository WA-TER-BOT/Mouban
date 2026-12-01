// Modified for Mouban (2026): independent branding, desktop companion, reminder interaction and startup reliability.
use log::{error, info};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};

use crate::water::WaterReminder;

pub const WINDOW_LABEL: &str = "water-reminder";
static WINDOW_GENERATION: AtomicU64 = AtomicU64::new(0);
static CURRENT_POPUP: Mutex<Option<OwnedPopup<tauri::WebviewWindow>>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PopupIdentity {
    reminder_id: u64,
    generation: u64,
}

#[derive(Clone)]
struct OwnedPopup<W> {
    identity: PopupIdentity,
    window: W,
}

fn take_matching<W>(
    current: &mut Option<OwnedPopup<W>>,
    identity: PopupIdentity,
) -> Option<OwnedPopup<W>> {
    if current
        .as_ref()
        .is_some_and(|popup| popup.identity == identity)
    {
        current.take()
    } else {
        None
    }
}

fn forget(identity: PopupIdentity) {
    if let Ok(mut current) = CURRENT_POPUP.lock() {
        let _ = take_matching(&mut current, identity);
    }
}

/// The local handle belongs to this exact creation, even if its label was later
/// reused. Never look up a label to perform delayed cleanup of an old ticket.
fn discard(identity: PopupIdentity, window: &tauri::WebviewWindow) {
    forget(identity);
    let _ = window.destroy();
}

/// Work-area coordinates and final size stay in physical pixels. This avoids
/// mixing global monitor coordinates with logical coordinates on mixed DPI.
fn popup_geometry(x: i32, y: i32, width: u32, height: u32, scale: f64) -> (i32, i32, u32, u32) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let margin = ((12.0 * scale).round() as u32)
        .min(width / 4)
        .min(height / 4);
    let popup_width = ((360.0 * scale).round() as u32)
        .min(width.saturating_sub(margin * 2))
        .max(1);
    let popup_height = ((344.0 * scale).round() as u32)
        .min(height.saturating_sub(margin * 2))
        .max(1);
    (
        x.saturating_add(width.saturating_sub(popup_width + margin) as i32),
        y.saturating_add(height.saturating_sub(popup_height + margin) as i32),
        popup_width,
        popup_height,
    )
}

/// Called only by the serial water popup worker, without any business locks.
pub fn show(app: &AppHandle, payload: &WaterReminder) -> bool {
    let existing = CURRENT_POPUP
        .lock()
        .ok()
        .and_then(|current| current.clone());
    if let Some(popup) = existing {
        if popup.identity.reminder_id == payload.reminder_id {
            return crate::water::is_current_reminder(payload.reminder_id)
                && popup.window.is_visible().unwrap_or(false);
        }
        // Destruction can be queued. Retry from Pending after the old native
        // window is gone, rather than claiming that the new ticket is shown.
        close(app, popup.identity.reminder_id);
        return false;
    }
    if app.get_webview_window(WINDOW_LABEL).is_some()
        || !crate::water::is_current_reminder(payload.reminder_id)
    {
        return false;
    }
    let monitor = app
        .cursor_position()
        .ok()
        .and_then(|cursor| app.monitor_from_point(cursor.x, cursor.y).ok().flatten())
        .or_else(|| {
            app.get_webview_window("main")
                .and_then(|window| window.current_monitor().ok().flatten())
        })
        .or_else(|| app.primary_monitor().ok().flatten());
    let Some(monitor) = monitor else {
        error!("No monitor available for water reminder");
        return false;
    };
    let area = monitor.work_area();
    let (x, y, width, height) = popup_geometry(
        area.position.x,
        area.position.y,
        area.size.width,
        area.size.height,
        monitor.scale_factor(),
    );
    let url = format!("water-reminder.html?reminder_id={}", payload.reminder_id);
    let window = match WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::App(url.into()))
        .title("Mouban - 喝水提醒")
        .inner_size(360.0, 344.0)
        .decorations(false)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .focused(false)
        .visible(false)
        .transparent(true)
        .shadow(false)
        .build()
    {
        Ok(window) => window,
        Err(error) => {
            error!("Cannot create water reminder window: {}", error);
            return false;
        }
    };
    let identity = PopupIdentity {
        reminder_id: payload.reminder_id,
        generation: WINDOW_GENERATION
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1),
    };
    let registered = CURRENT_POPUP
        .lock()
        .map(|mut current| {
            *current = Some(OwnedPopup {
                identity,
                window: window.clone(),
            });
        })
        .is_ok();
    if !registered {
        let _ = window.destroy();
        return false;
    }
    let app_for_close = app.clone();
    let reminder_id = payload.reminder_id;
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::Destroyed = event {
            forget(identity);
        }
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let app = app_for_close.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("mouban-water-close".into())
                .spawn(move || {
                    if let Err(error) = crate::water::snooze_reminder(&app, 5, reminder_id) {
                        error!("Cannot snooze closed water reminder: {}", error);
                    }
                })
            {
                error!("Cannot start water reminder close worker: {}", error);
            }
        }
    });
    if let Err(error) = window
        .set_position(PhysicalPosition::new(x, y))
        .and_then(|_| window.set_size(PhysicalSize::new(width, height)))
    {
        error!("Cannot position water reminder: {}", error);
        discard(identity, &window);
        return false;
    }
    // A snooze, confirmed drink, screen-off or setting change may happen while
    // WebView2 builds. Recheck after creation before exposing the hidden card.
    if !crate::water::is_current_reminder(payload.reminder_id) {
        discard(identity, &window);
        return false;
    }

    // ShowWindow(SW_SHOWNOACTIVATE) explicitly avoids stealing focus even if
    // Tao's hidden-window show flags would choose SW_SHOW after repositioning.
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOWNOACTIVATE};
        let Ok(hwnd) = window.hwnd() else {
            discard(identity, &window);
            return false;
        };
        unsafe {
            let _ = ShowWindow(HWND(hwnd.0), SW_SHOWNOACTIVATE);
        }
    }
    #[cfg(not(target_os = "windows"))]
    if let Err(error) = window.show() {
        error!("Cannot show water reminder: {}", error);
        discard(identity, &window);
        return false;
    }
    if !crate::water::is_current_reminder(payload.reminder_id)
        || !window.is_visible().unwrap_or(false)
    {
        discard(identity, &window);
        return false;
    }
    info!("Water reminder {} shown without focus", reminder_id);
    true
}

/// Destroy skips CloseRequested, so recording or cleanup never creates snooze.
pub fn close(_app: &AppHandle, reminder_id: u64) {
    let popup = CURRENT_POPUP.lock().ok().and_then(|mut current| {
        let identity = current
            .as_ref()
            .filter(|popup| popup.identity.reminder_id == reminder_id)?
            .identity;
        take_matching(&mut current, identity)
    });
    if let Some(popup) = popup {
        // The registry lock is gone before dispatching native destruction.
        let _ = popup.window.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::{popup_geometry, take_matching, OwnedPopup, PopupIdentity};

    #[test]
    fn late_old_ticket_cleanup_preserves_the_new_window_handle() {
        let old = PopupIdentity {
            reminder_id: 7,
            generation: 1,
        };
        let new = PopupIdentity {
            reminder_id: 8,
            generation: 2,
        };
        let mut current = Some(OwnedPopup {
            identity: new,
            window: "new-window",
        });
        assert!(take_matching(&mut current, old).is_none());
        assert_eq!(current.as_ref().unwrap().window, "new-window");
        assert_eq!(
            take_matching(&mut current, new).unwrap().window,
            "new-window"
        );
        assert!(current.is_none());
    }

    #[test]
    fn recycled_ticket_number_does_not_match_an_old_window_generation() {
        let old = PopupIdentity {
            reminder_id: 7,
            generation: 1,
        };
        let new = PopupIdentity {
            reminder_id: 7,
            generation: 2,
        };
        let mut current = Some(OwnedPopup {
            identity: new,
            window: "replacement-window",
        });
        assert!(take_matching(&mut current, old).is_none());
        assert_eq!(current.as_ref().unwrap().identity, new);
    }

    #[test]
    fn popup_stays_above_taskbar_on_primary_monitor() {
        assert_eq!(popup_geometry(0, 0, 1920, 1040, 1.0), (1548, 684, 360, 344));
    }

    #[test]
    fn popup_uses_target_dpi_and_negative_monitor_origin() {
        assert_eq!(
            popup_geometry(-2560, 0, 2560, 1400, 1.5),
            (-558, 866, 540, 516)
        );
    }

    #[test]
    fn small_work_area_clamps_size_and_position() {
        let (x, y, width, height) = popup_geometry(100, 50, 300, 220, 2.0);
        assert_eq!((x, y, width, height), (124, 74, 252, 172));
        assert!(x >= 100 && y >= 50 && x + width as i32 <= 400 && y + height as i32 <= 270);
    }
}
