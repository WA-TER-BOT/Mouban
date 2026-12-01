use log::{error, info};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder,
};

use crate::AppState;

pub const WINDOW_LABEL: &str = "desktop-pet";

static WORKER_RUNNING: AtomicBool = AtomicBool::new(false);
static REQUEST_REVISION: AtomicU64 = AtomicU64::new(0);
static REQUEST_GUARD: Mutex<()> = Mutex::new(());
static COMPLETION: Mutex<(u64, Option<String>)> = Mutex::new((0, None));
static COMPLETED: Condvar = Condvar::new();

static HIT_REGIONS: Mutex<Vec<HitRegion>> = Mutex::new(Vec::new());
#[cfg(target_os = "windows")]
static REGION_WORKER_RUNNING: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "windows")]
static REGION_REVISION: Mutex<u64> = Mutex::new(0);
#[cfg(target_os = "windows")]
static REGION_CHANGED: Condvar = Condvar::new();
#[cfg(target_os = "windows")]
static PET_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

#[derive(Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum HitShape {
    Ellipse,
    Rect,
}

/// Coordinates are CSS pixels in the transparent pet WebView. Windows uses
/// their union for both drawing and hit testing; decoration stays within them.
#[derive(Clone, Copy, Deserialize, PartialEq)]
pub struct HitRegion {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub shape: HitShape,
}

pub fn set_hit_regions(regions: Vec<HitRegion>) -> Result<(), String> {
    if regions.len() > 24
        || regions.iter().any(|region| {
            ![region.x, region.y, region.width, region.height]
                .iter()
                .all(|value| value.is_finite() && value.abs() <= 1000.0)
                || region.width < 0.0
                || region.height < 0.0
        })
    {
        return Err("Invalid desktop companion hit regions".into());
    }
    *HIT_REGIONS.lock().map_err(|error| error.to_string())? = regions;
    #[cfg(target_os = "windows")]
    request_region_update();
    Ok(())
}

#[derive(Serialize)]
pub struct PointerState {
    pub pressed: bool,
    /// Global physical screen coordinates, matching Tauri PhysicalPosition.
    pub x: i32,
    pub y: i32,
    pub in_move_size: bool,
}

/// Native drag completion cannot be inferred from startDragging's promise:
/// Tao posts its move-loop message and resolves before the button is released.
/// Use the cached HWND so this IPC never synchronously queries the UI thread.
pub fn pointer_state() -> Result<PointerState, String> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::{HWND, POINT};
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GetCursorPos, GetGUIThreadInfo, GetSystemMetrics, GetWindowThreadProcessId,
            GUITHREADINFO, GUI_INMOVESIZE, SM_SWAPBUTTON,
        };
        let mut cursor = POINT::default();
        unsafe { GetCursorPos(&mut cursor) }.map_err(|error| error.to_string())?;
        let primary = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0 {
            VK_RBUTTON
        } else {
            VK_LBUTTON
        };
        let pressed = unsafe { GetAsyncKeyState(primary.0 as i32) } < 0;
        let handle = PET_HWND.load(Ordering::Acquire);
        let mut gui = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        let in_move_size = handle != 0
            && unsafe {
                let thread = GetWindowThreadProcessId(HWND(handle as *mut _), None);
                thread != 0
                    && GetGUIThreadInfo(thread, &mut gui).is_ok()
                    && gui.flags.contains(GUI_INMOVESIZE)
            };
        Ok(PointerState {
            pressed,
            x: cursor.x,
            y: cursor.y,
            in_move_size,
        })
    }
    #[cfg(not(target_os = "windows"))]
    Err("Native desktop companion pointer state is unavailable on this platform".into())
}

#[cfg(target_os = "windows")]
fn start_region_worker(window: &tauri::WebviewWindow) -> Result<(), String> {
    let handle = window.hwnd().map_err(|error| error.to_string())?.0 as isize;
    PET_HWND.store(handle, Ordering::Release);
    request_region_update();
    if REGION_WORKER_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(());
    }
    let app = window.app_handle().clone();
    std::thread::Builder::new()
        .name("desktop-companion-window-region".into())
        .spawn(move || {
            if let Err(error) = run_region_worker(&app) {
                error!("Cannot update desktop companion mouse targets: {}", error);
            }
            REGION_WORKER_RUNNING.store(false, Ordering::Release);
        })
        .map_err(|error| {
            REGION_WORKER_RUNNING.store(false, Ordering::Release);
            error.to_string()
        })?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn request_region_update() {
    let mut revision = REGION_REVISION
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    *revision = revision.wrapping_add(1);
    REGION_CHANGED.notify_one();
}

#[cfg(target_os = "windows")]
fn run_region_worker(app: &AppHandle) -> Result<(), String> {
    let mut applied_revision = 0;
    let mut last_applied = None;
    loop {
        let revision = REGION_REVISION.lock().map_err(|error| error.to_string())?;
        let revision = REGION_CHANGED
            .wait_while(revision, |revision| *revision == applied_revision)
            .map_err(|error| error.to_string())?;
        applied_revision = *revision;
        drop(revision);
        let regions = HIT_REGIONS
            .lock()
            .map_err(|error| error.to_string())?
            .clone();
        // The first WebView render has not reported its shapes yet. Retain the
        // existing window instead of making the whole pet impossible to click.
        if regions
            .iter()
            .all(|region| region.width <= 0.0 || region.height <= 0.0)
        {
            continue;
        }
        if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
            let result = (|| {
                let hwnd = window.hwnd().map_err(|error| error.to_string())?;
                let scale = window.scale_factor().map_err(|error| error.to_string())?;
                let size = window.inner_size().map_err(|error| error.to_string())?;
                let key = (hwnd.0 as isize, scale, size, regions.clone());
                if last_applied.as_ref() != Some(&key) {
                    apply_window_region(&window, &regions, scale)?;
                    last_applied = Some(key);
                }
                Ok::<(), String>(())
            })();
            if let Err(error) = result {
                error!("Cannot apply desktop companion window region: {}", error);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn apply_window_region(
    window: &tauri::WebviewWindow,
    regions: &[HitRegion],
    scale: f64,
) -> Result<(), String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        CombineRgn, CreateEllipticRgn, CreateRectRgn, DeleteObject, SetWindowRgn, HGDIOBJ, HRGN,
        RGN_ERROR, RGN_OR,
    };
    // Each temporary HRGN is owned here until SetWindowRgn succeeds. Windows
    // owns the successful combined region, while failures release every object.
    struct OwnedRegion(HRGN);
    impl Drop for OwnedRegion {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(self.0 .0));
                }
            }
        }
    }
    if !scale.is_finite() || scale <= 0.0 {
        return Err("Invalid desktop companion monitor scale".into());
    }
    let hwnd = window.hwnd().map_err(|error| error.to_string())?;
    let mut combined = OwnedRegion(unsafe { CreateRectRgn(0, 0, 0, 0) });
    if combined.0.is_invalid() {
        return Err(windows::core::Error::from_win32().to_string());
    }
    for region in regions
        .iter()
        .filter(|region| region.width > 0.0 && region.height > 0.0)
    {
        let left = (region.x * scale).floor() as i32;
        let top = (region.y * scale).floor() as i32;
        let right = ((region.x + region.width) * scale).ceil() as i32;
        let bottom = ((region.y + region.height) * scale).ceil() as i32;
        let part = OwnedRegion(unsafe {
            match region.shape {
                HitShape::Ellipse => CreateEllipticRgn(left, top, right, bottom),
                HitShape::Rect => CreateRectRgn(left, top, right, bottom),
            }
        });
        if part.0.is_invalid()
            || unsafe { CombineRgn(combined.0, combined.0, part.0, RGN_OR) } == RGN_ERROR
        {
            return Err(windows::core::Error::from_win32().to_string());
        }
    }
    // Direct OS hit testing avoids cursor polling races and never rebuilds
    // Tao's styles or visibility flags. This also clips transparent padding.
    if unsafe { SetWindowRgn(HWND(hwnd.0), combined.0, true) } == 0 {
        return Err(windows::core::Error::from_win32().to_string());
    }
    combined.0 = HRGN::default();
    Ok(())
}

#[derive(Clone, Serialize)]
pub struct DesktopPetState {
    pub enabled: bool,
    pub visible: bool,
    pub pending: bool,
    pub error: Option<String>,
    pub revision: u64,
}

/// Called only from a worker: querying native visibility can dispatch to the UI
/// thread, so an IPC or Windows callback must never perform this synchronously.
pub fn state(app: &AppHandle) -> Result<DesktopPetState, String> {
    let revision = REQUEST_REVISION.load(Ordering::Acquire);
    let enabled = enabled(app)?;
    let visible = app
        .get_webview_window(WINDOW_LABEL)
        .map(|window| window.is_visible().map_err(|error| error.to_string()))
        .transpose()?
        .unwrap_or(false);
    let completion = COMPLETION.lock().map_err(|error| error.to_string())?;
    Ok(DesktopPetState {
        enabled,
        visible,
        pending: completion.0 < revision || REQUEST_REVISION.load(Ordering::Acquire) != revision,
        error: if completion.0 >= revision {
            completion.1.clone()
        } else {
            None
        },
        revision,
    })
}

fn publish_state(app: &AppHandle) {
    if let Ok(state) = state(app) {
        let _ = app.emit("desktop-pet-changed", state);
    }
}

fn complete(revision: u64, error: Option<String>) {
    let mut completion = COMPLETION.lock().unwrap_or_else(|error| error.into_inner());
    if revision >= completion.0 {
        *completion = (revision, error);
    }
    COMPLETED.notify_all();
}

/// Reconcile the saved preference on one worker. WebView2 construction must not
/// run inside a Windows event callback, and repeated requests must not build two
/// windows with the same label.
pub fn sync(app: &AppHandle) -> u64 {
    // Keep a failed thread spawn from releasing a newer request's worker flag.
    let _request_guard = REQUEST_GUARD
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let revision = REQUEST_REVISION.fetch_add(1, Ordering::AcqRel) + 1;
    if WORKER_RUNNING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return revision;
    }

    let app_for_worker = app.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("desktop-companion-window".into())
        .spawn(move || run_worker(app_for_worker))
    {
        WORKER_RUNNING.store(false, Ordering::Release);
        error!("Cannot start desktop companion worker: {}", error);
        complete(
            REQUEST_REVISION.load(Ordering::Acquire),
            Some(error.to_string()),
        );
    }
    revision
}

/// Commit the preference before updating the UI. A failed save leaves both the
/// in-memory preference and the successful-result contract unchanged.
pub fn set_enabled(app: &AppHandle, enabled: bool) -> Result<DesktopPetState, String> {
    {
        let state = app
            .try_state::<AppState>()
            .ok_or_else(|| "Desktop companion configuration is unavailable".to_string())?;
        let mut config = state
            .config
            .lock()
            .map_err(|_| "Desktop companion configuration is locked".to_string())?;
        let mut updated = config.clone();
        updated.desktop_pet.enabled = enabled;
        updated.save().map_err(|error| error.to_string())?;
        *config = updated;
    }
    let revision = sync(app);
    // Waiting happens on a blocking worker, never the native event callback.
    // A superseding request is allowed: return the actual newest window state.
    let completion = COMPLETION.lock().map_err(|error| error.to_string())?;
    let (completion, timeout) = COMPLETED
        .wait_timeout_while(completion, Duration::from_secs(20), |result| {
            result.0 < revision
        })
        .map_err(|error| error.to_string())?;
    if timeout.timed_out() && completion.0 < revision {
        return Err("Desktop companion did not respond in time; please retry".into());
    }
    let error = completion.1.clone();
    drop(completion);
    if let Some(error) = error {
        return Err(error);
    }
    state(app)
}

fn enabled(app: &AppHandle) -> Result<bool, String> {
    let state = app
        .try_state::<AppState>()
        .ok_or_else(|| "Desktop companion configuration is unavailable".to_string())?;
    let config = state
        .config
        .lock()
        .map_err(|_| "Desktop companion configuration is locked".to_string())?;
    Ok(config.desktop_pet.enabled)
}

fn run_worker(app: AppHandle) {
    loop {
        let revision = REQUEST_REVISION.load(Ordering::Acquire);
        publish_state(&app);
        let result = reconcile(&app, revision);
        if let Err(error) = &result {
            error!("Cannot update desktop companion window: {}", error);
        }
        complete(revision, result.err());
        publish_state(&app);
        if REQUEST_REVISION.load(Ordering::Acquire) != revision {
            continue;
        }

        WORKER_RUNNING.store(false, Ordering::Release);
        // A request can arrive between checking the revision and releasing the
        // worker flag. Either this worker claims it or the new worker does.
        if REQUEST_REVISION.load(Ordering::Acquire) == revision
            || WORKER_RUNNING
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            break;
        }
    }
}

fn reconcile(app: &AppHandle, revision: u64) -> Result<(), String> {
    if !enabled(app)? {
        if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
            hide(&window)?;
        }
        return Ok(());
    }

    let window = if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        window
    } else {
        let monitor = app
            .primary_monitor()
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "No monitor available for desktop companion".to_string())?;
        let area = monitor.work_area();
        let (x, y, width, height) = geometry(
            area.position.x,
            area.position.y,
            area.size.width,
            area.size.height,
            monitor.scale_factor(),
        );
        let window = WebviewWindowBuilder::new(
            app,
            WINDOW_LABEL,
            WebviewUrl::App("desktop-pet.html".into()),
        )
        .title("Mouban · 小眼睛精灵")
        .inner_size(220.0, 240.0)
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

        let app_for_close = app.clone();
        window.on_window_event(move |event| {
            if matches!(
                event,
                tauri::WindowEvent::Moved(_)
                    | tauri::WindowEvent::Resized(_)
                    | tauri::WindowEvent::ScaleFactorChanged { .. }
                    | tauri::WindowEvent::Destroyed
            ) {
                crate::desktop_pet_caption::pet_window_changed();
            }
            #[cfg(target_os = "windows")]
            if matches!(
                event,
                tauri::WindowEvent::Resized(_) | tauri::WindowEvent::ScaleFactorChanged { .. }
            ) {
                request_region_update();
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let app = app_for_close.clone();
                if let Err(error) = std::thread::Builder::new()
                    .name("desktop-companion-close".into())
                    .spawn(move || {
                        if let Err(error) = set_enabled(&app, false) {
                            error!("Cannot save desktop companion close preference: {}", error);
                            if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
                                if let Err(error) = hide(&window) {
                                    error!("Cannot hide desktop companion window: {}", error);
                                }
                            }
                            publish_state(&app);
                        }
                    })
                {
                    error!("Cannot start desktop companion close worker: {}", error);
                }
            }
        });
        if let Err(error) = window
            .set_position(PhysicalPosition::new(x, y))
            .and_then(|_| window.set_size(PhysicalSize::new(width, height)))
        {
            let _ = window.destroy();
            return Err(error.to_string());
        }
        info!("Desktop companion window is ready");
        window
    };

    // A user may disable the companion while WebView2 is still being created.
    // Read the latest preference only after build and registration are complete.
    if !enabled(app)? {
        return hide(&window);
    }
    if REQUEST_REVISION.load(Ordering::Acquire) != revision {
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    start_region_worker(&window)?;
    if window.is_visible().map_err(|error| error.to_string())? {
        return Ok(());
    }

    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_SHOWNOACTIVATE};
        let hwnd = window.hwnd().map_err(|error| error.to_string())?;
        unsafe {
            let _ = ShowWindow(HWND(hwnd.0), SW_SHOWNOACTIVATE);
        }
    }
    #[cfg(not(target_os = "windows"))]
    window.show().map_err(|error| error.to_string())?;
    if !window.is_visible().map_err(|error| error.to_string())? {
        return Err("Desktop companion window could not be shown".into());
    }
    crate::desktop_pet_caption::pet_window_changed();
    Ok(())
}

fn hide(window: &tauri::WebviewWindow) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
        let hwnd = window.hwnd().map_err(|error| error.to_string())?;
        // Pair the native no-activate show with native hide. Tao's visibility
        // flag remains false after ShowWindow, so its hide would short-circuit.
        unsafe {
            let _ = ShowWindow(HWND(hwnd.0), SW_HIDE);
        }
    }
    #[cfg(not(target_os = "windows"))]
    window.hide().map_err(|error| error.to_string())?;
    // Confirm the native result before reporting success or changing the label.
    if window.is_visible().map_err(|error| error.to_string())? {
        return Err("Desktop companion window could not be hidden".into());
    }
    crate::desktop_pet_caption::pet_window_changed();
    Ok(())
}

/// Keep the initial position above the taskbar at the opposite side from water
/// reminders. Only initial placement uses this; re-enabling keeps a dragged pet.
fn geometry(x: i32, y: i32, width: u32, height: u32, scale: f64) -> (i32, i32, u32, u32) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let margin = ((16.0 * scale).round() as u32)
        .min(width / 4)
        .min(height / 4);
    let pet_width = ((220.0 * scale).round() as u32)
        .min(width.saturating_sub(margin * 2))
        .max(1);
    let pet_height = ((240.0 * scale).round() as u32)
        .min(height.saturating_sub(margin * 2))
        .max(1);
    (
        x.saturating_add(margin as i32),
        y.saturating_add(height.saturating_sub(pet_height + margin) as i32),
        pet_width,
        pet_height,
    )
}

#[cfg(test)]
mod tests {
    use super::geometry;

    #[test]
    fn pet_uses_left_bottom_work_area_and_monitor_scale() {
        assert_eq!(geometry(0, 0, 1920, 1040, 1.0), (16, 784, 220, 240));
        assert_eq!(
            geometry(-2560, 100, 2560, 1400, 1.5),
            (-2536, 1116, 330, 360)
        );
    }

    #[test]
    fn pet_fits_small_work_area() {
        let (x, y, width, height) = geometry(100, 50, 300, 220, 2.0);
        assert_eq!((x, y, width, height), (132, 82, 236, 156));
        assert!(x >= 100 && y >= 50 && x + width as i32 <= 400 && y + height as i32 <= 270);
    }
}
