use log::error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder,
};

pub const WINDOW_LABEL: &str = "desktop-pet-caption";

struct Request {
    text: String,
    revision: u64,
}

static REQUEST: Mutex<Request> = Mutex::new(Request {
    text: String::new(),
    revision: 0,
});
static CHANGED: Condvar = Condvar::new();
static WORKER_RUNNING: AtomicBool = AtomicBool::new(false);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// IPC and native callbacks only enqueue here. Creating a WebView or querying
/// its geometry inside either callback can reenter the Windows event loop.
pub fn set_text(app: &AppHandle, text: String) -> Result<(), String> {
    let text = text.trim().to_string();
    if text.chars().count() > 240 {
        return Err("Desktop companion caption is too long".into());
    }
    {
        let mut request = REQUEST.lock().map_err(|error| error.to_string())?;
        request.text = text;
        request.revision = request.revision.wrapping_add(1);
        CHANGED.notify_one();
    }
    if WORKER_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let app = app.clone();
        std::thread::Builder::new()
            .name("desktop-companion-caption".into())
            .spawn(move || run_worker(app))
            .map_err(|error| {
                WORKER_RUNNING.store(false, Ordering::Release);
                error.to_string()
            })?;
    }
    Ok(())
}

pub fn text() -> Result<String, String> {
    Ok(REQUEST
        .lock()
        .map_err(|error| error.to_string())?
        .text
        .clone())
}

pub fn pet_window_changed() {
    let mut request = REQUEST.lock().unwrap_or_else(|error| error.into_inner());
    request.revision = request.revision.wrapping_add(1);
    CHANGED.notify_one();
}

pub fn shutdown() {
    // Tauri owns and destroys both windows when the application exits.
    let _request = REQUEST.lock().unwrap_or_else(|error| error.into_inner());
    SHUTTING_DOWN.store(true, Ordering::Release);
    CHANGED.notify_one();
}

fn run_worker(app: AppHandle) {
    let mut applied_revision = u64::MAX;
    loop {
        let request = REQUEST.lock().unwrap_or_else(|error| error.into_inner());
        let request = CHANGED
            .wait_while(request, |request| {
                request.revision == applied_revision && !SHUTTING_DOWN.load(Ordering::Acquire)
            })
            .unwrap_or_else(|error| error.into_inner());
        if SHUTTING_DOWN.load(Ordering::Acquire) {
            break;
        }
        let revision = request.revision;
        let text = request.text.clone();
        drop(request);
        if let Err(error) = reconcile(&app, revision, &text) {
            error!("Cannot update desktop companion caption: {}", error);
        }
        applied_revision = revision;
    }
    WORKER_RUNNING.store(false, Ordering::Release);
}

fn reconcile(app: &AppHandle, revision: u64, text: &str) -> Result<(), String> {
    let pet = app.get_webview_window(crate::desktop_pet::WINDOW_LABEL);
    let pet_visible = pet
        .as_ref()
        .map(|window| window.is_visible().map_err(|error| error.to_string()))
        .transpose()?
        .unwrap_or(false);
    if text.is_empty() || !pet_visible {
        if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
            let _ = app.emit_to(WINDOW_LABEL, "desktop-pet-caption", text);
            set_visible(&window, false)?;
        }
        return Ok(());
    }
    let pet = pet.ok_or_else(|| "Desktop companion is unavailable".to_string())?;
    let window = if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        window
    } else {
        let window = WebviewWindowBuilder::new(
            app,
            WINDOW_LABEL,
            WebviewUrl::App("desktop-pet-caption.html".into()),
        )
        .title("Mouban · 小瞳的话")
        .inner_size(220.0, 76.0)
        .transparent(true)
        .decorations(false)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .skip_taskbar(true)
        .always_on_top(true)
        .focused(false)
        .visible(false)
        .shadow(false)
        .build()
        .map_err(|error| error.to_string())?;
        // Configure this once before native no-activate show. Reapplying Tao's
        // style flags later would restore its cached initial visibility.
        if let Err(error) = window.set_ignore_cursor_events(true) {
            let _ = window.destroy();
            return Err(error.to_string());
        }
        window
    };
    // Requests can change while WebView2 builds. Never show stale speech after
    // a drag, hide, or a newer message has already cleared/replaced it.
    if REQUEST.lock().map_err(|error| error.to_string())?.revision != revision
        || SHUTTING_DOWN.load(Ordering::Acquire)
    {
        return Ok(());
    }
    let position = pet.outer_position().map_err(|error| error.to_string())?;
    let size = pet.inner_size().map_err(|error| error.to_string())?;
    let scale = pet.scale_factor().map_err(|error| error.to_string())?;
    let monitor = pet.current_monitor().map_err(|error| error.to_string())?;
    let area = monitor.map(|monitor| *monitor.work_area());
    let (x, y, width, height) = geometry(position, size, scale, area);
    window
        .set_position(PhysicalPosition::new(x, y))
        .and_then(|_| window.set_size(PhysicalSize::new(width, height)))
        .map_err(|error| error.to_string())?;
    let _ = app.emit_to(WINDOW_LABEL, "desktop-pet-caption", text);
    if REQUEST.lock().map_err(|error| error.to_string())?.revision == revision {
        set_visible(&window, true)?;
    }
    Ok(())
}

fn set_visible(window: &tauri::WebviewWindow, visible: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE, SW_SHOWNOACTIVATE};
        let hwnd = window.hwnd().map_err(|error| error.to_string())?;
        unsafe {
            let _ = ShowWindow(
                HWND(hwnd.0),
                if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if visible {
            window.show()
        } else {
            window.hide()
        }
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn geometry(
    pet_position: PhysicalPosition<i32>,
    pet_size: PhysicalSize<u32>,
    scale: f64,
    area: Option<tauri::PhysicalRect<i32, u32>>,
) -> (i32, i32, u32, u32) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let width = (220.0 * scale).round().max(1.0) as u32;
    let height = (76.0 * scale).round().max(1.0) as u32;
    let sprite_top = pet_size.height as i32 - (176.0 * scale).round() as i32;
    let mut x = pet_position.x + (pet_size.width as i32 - width as i32) / 2;
    let mut y = pet_position.y + sprite_top - (10.0 * scale).round() as i32 - height as i32;
    if let Some(area) = area {
        x = x.clamp(
            area.position.x,
            area.position.x + area.size.width.saturating_sub(width) as i32,
        );
        if y < area.position.y {
            // At the top edge there is no room above the ears. Place the caption
            // below the feet instead of clamping it onto the pet's face.
            y = pet_position.y + pet_size.height as i32 + (4.0 * scale).round() as i32;
        }
    }
    (x, y, width, height)
}

#[cfg(test)]
mod tests {
    use super::geometry;
    use tauri::{PhysicalPosition, PhysicalRect, PhysicalSize};

    #[test]
    fn caption_stays_above_sprite_on_scaled_negative_monitor() {
        assert_eq!(
            geometry(
                PhysicalPosition::new(-2200, 500),
                PhysicalSize::new(330, 360),
                1.5,
                None
            ),
            (-2200, 467, 330, 114)
        );
    }

    #[test]
    fn caption_uses_feet_when_there_is_no_space_above() {
        let area = PhysicalRect {
            position: PhysicalPosition::new(0, 0),
            size: PhysicalSize::new(1920, 1040),
        };
        assert_eq!(
            geometry(
                PhysicalPosition::new(0, 0),
                PhysicalSize::new(220, 240),
                1.0,
                Some(area)
            ),
            (0, 244, 220, 76)
        );
    }
}
