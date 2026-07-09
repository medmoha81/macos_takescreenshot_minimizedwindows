//! macOS support for listing and capturing minimized windows.
//!
//! `xcap` enumerates windows with `kCGWindowListOptionOnScreenOnly`, so
//! minimized windows never show up in `Window::all()` and the window server
//! doesn't keep fresh content for them. This module enumerates off-screen
//! windows with CoreGraphics and uses the Accessibility API (`AXUIElement`)
//! to temporarily restore a minimized window before capturing it.
//!
//! Capturing a minimized window requires the Accessibility permission
//! (System Settings > Privacy & Security > Accessibility), in addition to the
//! Screen Recording permission already needed for regular captures.

use std::{
    collections::HashMap,
    ffi::c_void,
    ptr::null,
    thread::sleep,
    time::{Duration, Instant},
};

use image::RgbaImage;
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFNumberType, CFRetained, CFString, CGRect,
};
use objc2_core_graphics::{
    kCGNullWindowID, CGRectMakeWithDictionaryRepresentation, CGWindowImageOption,
    CGWindowListCopyWindowInfo, CGWindowListOption,
};

type CFTypeRef = *const c_void;
type AXUIElementRef = *const c_void;

const AX_ERROR_SUCCESS: i32 = 0;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementCopyAttributeValue(
        element: AXUIElementRef,
        attribute: *const CFString,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: AXUIElementRef,
        attribute: *const CFString,
        value: CFTypeRef,
    ) -> i32;
    // Private but long-stable API (used by alt-tab, yabai, etc.) mapping an
    // AXUIElement to its CGWindowID. `find_ax_window` falls back to title
    // matching if it ever fails.
    #[link_name = "_AXUIElementGetWindow"]
    fn AXUIElementGetWindow(element: AXUIElementRef, window_id: *mut u32) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: CFTypeRef);
}

/// Releases a created (+1 retained) CFTypeRef when dropped.
struct CfGuard(CFTypeRef);

impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

#[derive(Debug)]
pub struct MinimizedWindow {
    pub id: u32,
    pub title: String,
    pub app_name: String,
}

pub fn is_accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

fn get_dictionary_value(dictionary: &CFDictionary, key: &str) -> Option<*const c_void> {
    unsafe {
        let key = CFString::from_str(key);
        let key_ref: *const CFString = &*key;
        let value = dictionary.value(key_ref.cast());

        (!value.is_null()).then_some(value)
    }
}

fn get_i32_value(dictionary: &CFDictionary, key: &str) -> Option<i32> {
    unsafe {
        let number = &*(get_dictionary_value(dictionary, key)? as *const CFNumber);

        let mut value: i32 = 0;
        let is_success = number.value(
            CFNumberType::IntType,
            &mut value as *mut _ as *mut c_void,
        );

        is_success.then_some(value)
    }
}

fn get_f64_value(dictionary: &CFDictionary, key: &str) -> Option<f64> {
    unsafe {
        let number = &*(get_dictionary_value(dictionary, key)? as *const CFNumber);

        let mut value: f64 = 0.0;
        let is_success = number.value(
            CFNumberType::Float64Type,
            &mut value as *mut _ as *mut c_void,
        );

        is_success.then_some(value)
    }
}

fn get_string_value(dictionary: &CFDictionary, key: &str) -> Option<String> {
    let value = get_dictionary_value(dictionary, key)? as *const CFString;

    Some(unsafe { (*value).to_string() })
}

fn get_bool_value(dictionary: &CFDictionary, key: &str) -> Option<bool> {
    let value = get_dictionary_value(dictionary, key)? as *const CFBoolean;

    Some(unsafe { (*value).value() })
}

fn get_window_cg_rect(dictionary: &CFDictionary) -> Option<CGRect> {
    unsafe {
        let bounds = get_dictionary_value(dictionary, "kCGWindowBounds")? as *const CFDictionary;

        let mut cg_rect = CGRect::default();
        let is_success = CGRectMakeWithDictionaryRepresentation(Some(&*bounds), &mut cg_rect);

        is_success.then_some(cg_rect)
    }
}

/// Copy the info dictionaries of all windows, including off-screen ones.
fn copy_all_window_dictionaries() -> Result<CFRetained<CFArray>, String> {
    CGWindowListCopyWindowInfo(
        CGWindowListOption::OptionAll | CGWindowListOption::ExcludeDesktopElements,
        kCGNullWindowID,
    )
    .ok_or_else(|| "Run CGWindowListCopyWindowInfo failed".to_string())
}

struct WindowInfo {
    pid: i32,
    title: String,
    on_screen: bool,
    bounds: CGRect,
}

fn get_window_info(window_id: u32) -> Result<WindowInfo, String> {
    let dictionaries = copy_all_window_dictionaries()?;

    for i in 0..dictionaries.count() {
        let dictionary = unsafe { dictionaries.value_at_index(i) } as *const CFDictionary;
        if dictionary.is_null() {
            continue;
        }
        let dictionary = unsafe { &*dictionary };

        if get_i32_value(dictionary, "kCGWindowNumber") != Some(window_id as i32) {
            continue;
        }

        let pid = get_i32_value(dictionary, "kCGWindowOwnerPID")
            .ok_or_else(|| "Get window owner pid failed".to_string())?;
        let bounds = get_window_cg_rect(dictionary)
            .ok_or_else(|| "Get window bounds failed".to_string())?;

        return Ok(WindowInfo {
            pid,
            title: get_string_value(dictionary, "kCGWindowName").unwrap_or_default(),
            on_screen: get_bool_value(dictionary, "kCGWindowIsOnscreen").unwrap_or(false),
            bounds,
        });
    }

    Err("Window not found".to_string())
}

/// List minimized windows, which `xcap::Window::all()` never returns on macOS.
///
/// Off-screen windows are detected with CoreGraphics; when the Accessibility
/// permission is granted, the minimized state is confirmed through the AX tree
/// (which also filters out windows that are simply on another Space).
pub fn list_minimized_windows() -> Result<Vec<MinimizedWindow>, String> {
    let dictionaries = copy_all_window_dictionaries()?;

    let mut minimized_windows = vec![];

    // The off-screen list is full of auxiliary/phantom windows and windows
    // from other Spaces; only the AX tree can confirm the minimized state, so
    // walk it once per app.
    let trusted = is_accessibility_trusted();
    let mut ax_cache: HashMap<i32, Option<Vec<AxWindowEntry>>> = HashMap::new();

    for i in 0..dictionaries.count() {
        let dictionary = unsafe { dictionaries.value_at_index(i) } as *const CFDictionary;
        if dictionary.is_null() {
            continue;
        }
        let dictionary = unsafe { &*dictionary };

        // Normal windows live on layer 0; minimized windows are off-screen.
        if get_i32_value(dictionary, "kCGWindowLayer") != Some(0)
            || get_bool_value(dictionary, "kCGWindowIsOnscreen").unwrap_or(false)
            || get_f64_value(dictionary, "kCGWindowAlpha").unwrap_or(1.0) <= 0.0
        {
            continue;
        }

        let Some(id) = get_i32_value(dictionary, "kCGWindowNumber") else {
            continue;
        };
        let Some(pid) = get_i32_value(dictionary, "kCGWindowOwnerPID") else {
            continue;
        };

        let app_name = get_string_value(dictionary, "kCGWindowOwnerName").unwrap_or_default();
        let title = get_string_value(dictionary, "kCGWindowName").unwrap_or_default();

        if app_name.is_empty() && title.is_empty() {
            continue;
        }

        if trusted {
            let entries = ax_cache
                .entry(pid)
                .or_insert_with(|| ax_windows_of_pid(pid));

            let confirmed = entries.as_ref().is_some_and(|entries| {
                if let Some(entry) = entries.iter().find(|entry| entry.id == Some(id as u32)) {
                    entry.minimized
                } else {
                    !title.is_empty()
                        && entries.iter().any(|entry| {
                            entry.minimized && entry.title.as_deref() == Some(&title)
                        })
                }
            });

            if !confirmed {
                continue;
            }
        }

        minimized_windows.push(MinimizedWindow {
            id: id as u32,
            title,
            app_name,
        });
    }

    Ok(minimized_windows)
}

/// Holds the retained AX objects that keep `element` alive.
struct AxWindow {
    element: AXUIElementRef,
    _windows: CfGuard,
    _app: CfGuard,
}

unsafe fn copy_ax_attribute(element: AXUIElementRef, name: &str) -> Option<(CfGuard, CFTypeRef)> {
    let attribute = CFString::from_str(name);
    let mut value: CFTypeRef = null();
    let error = AXUIElementCopyAttributeValue(element, &*attribute, &mut value);

    if error != AX_ERROR_SUCCESS || value.is_null() {
        return None;
    }

    Some((CfGuard(value), value))
}

unsafe fn get_ax_string(element: AXUIElementRef, name: &str) -> Option<String> {
    let (_guard, value) = copy_ax_attribute(element, name)?;

    Some((*(value as *const CFString)).to_string())
}

unsafe fn get_ax_bool(element: AXUIElementRef, name: &str) -> Option<bool> {
    let (_guard, value) = copy_ax_attribute(element, name)?;

    Some((*(value as *const CFBoolean)).value())
}

/// The CGWindowID currently associated with an AXUIElement, if the private
/// API can resolve it.
unsafe fn element_window_id(element: AXUIElementRef) -> Option<u32> {
    let mut id: u32 = 0;

    (AXUIElementGetWindow(element, &mut id) == AX_ERROR_SUCCESS && id != 0).then_some(id)
}

struct AxWindowEntry {
    id: Option<u32>,
    title: Option<String>,
    minimized: bool,
}

/// Snapshot of the AX windows of an app. `None` if the AX tree is unreadable.
fn ax_windows_of_pid(pid: i32) -> Option<Vec<AxWindowEntry>> {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let _app_guard = CfGuard(app);

        let (_windows_guard, windows) = copy_ax_attribute(app, "AXWindows")?;
        let windows = &*(windows as *const CFArray);

        let mut entries = vec![];

        for i in 0..windows.count() {
            let element = windows.value_at_index(i);
            if element.is_null() {
                continue;
            }

            entries.push(AxWindowEntry {
                id: element_window_id(element),
                title: get_ax_string(element, "AXTitle"),
                minimized: get_ax_bool(element, "AXMinimized").unwrap_or(false),
            });
        }

        Some(entries)
    }
}

/// Ids of the windows of an app that are currently on screen.
fn on_screen_ids_of_pid(pid: i32) -> Vec<u32> {
    let Ok(dictionaries) = copy_all_window_dictionaries() else {
        return vec![];
    };

    let mut ids = vec![];

    for i in 0..dictionaries.count() {
        let dictionary = unsafe { dictionaries.value_at_index(i) } as *const CFDictionary;
        if dictionary.is_null() {
            continue;
        }
        let dictionary = unsafe { &*dictionary };

        if get_i32_value(dictionary, "kCGWindowOwnerPID") != Some(pid)
            || get_i32_value(dictionary, "kCGWindowLayer") != Some(0)
            || !get_bool_value(dictionary, "kCGWindowIsOnscreen").unwrap_or(false)
        {
            continue;
        }

        if let Some(id) = get_i32_value(dictionary, "kCGWindowNumber") {
            ids.push(id as u32);
        }
    }

    ids
}

/// Find the AXUIElement of the window with the given CGWindowID.
///
/// The CGWindowID -> AXUIElement mapping relies on the private
/// `_AXUIElementGetWindow`, which doesn't work for every app (Electron apps
/// notably), so it falls back to matching by title, then — when looking for a
/// minimized window — to the only minimized window of the app.
fn find_ax_window(
    pid: i32,
    window_id: u32,
    title: &str,
    want_minimized: bool,
) -> Result<AxWindow, String> {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return Err(format!("Create AXUIElement for pid {pid} failed"));
        }
        let app_guard = CfGuard(app);

        let (windows_guard, windows) = copy_ax_attribute(app, "AXWindows")
            .ok_or_else(|| format!("Get AXWindows of pid {pid} failed"))?;
        let windows = &*(windows as *const CFArray);

        let mut title_match: AXUIElementRef = null();
        let mut minimized_title_match: AXUIElementRef = null();
        let mut minimized_elements = vec![];
        let mut diagnostics = vec![];

        for i in 0..windows.count() {
            let element = windows.value_at_index(i);
            if element.is_null() {
                continue;
            }

            let mut id: u32 = 0;
            let has_id = AXUIElementGetWindow(element, &mut id) == AX_ERROR_SUCCESS;

            if has_id && id == window_id {
                return Ok(AxWindow {
                    element,
                    _windows: windows_guard,
                    _app: app_guard,
                });
            }

            let ax_title = get_ax_string(element, "AXTitle");
            let is_minimized = get_ax_bool(element, "AXMinimized");

            if is_minimized == Some(true) {
                minimized_elements.push(element);
            }

            if !title.is_empty() && ax_title.as_deref() == Some(title) {
                if is_minimized == Some(true) && minimized_title_match.is_null() {
                    minimized_title_match = element;
                } else if title_match.is_null() {
                    title_match = element;
                }
            }

            diagnostics.push(format!(
                "(id: {}, minimized: {:?}, title: {:?})",
                if has_id { id.to_string() } else { "?".to_string() },
                is_minimized,
                ax_title.unwrap_or_default(),
            ));
        }

        // Prefer a title match with the expected minimized state; when looking
        // for a minimized window, fall back to the app's only minimized window.
        let element = if want_minimized && !minimized_title_match.is_null() {
            minimized_title_match
        } else if !title_match.is_null() {
            title_match
        } else if want_minimized && minimized_elements.len() == 1 {
            minimized_elements[0]
        } else {
            return Err(format!(
                "Window {window_id} {title:?} not found in the accessibility tree of pid {pid}. \
                 AX windows: [{}]",
                diagnostics.join(", ")
            ));
        };

        Ok(AxWindow {
            element,
            _windows: windows_guard,
            _app: app_guard,
        })
    }
}

fn set_ax_minimized(window: &AxWindow, minimized: bool) -> Result<(), String> {
    unsafe {
        let attribute = CFString::from_str("AXMinimized");
        let value: *const CFBoolean = CFBoolean::new(minimized);
        let error = AXUIElementSetAttributeValue(window.element, &*attribute, value.cast());

        if error != AX_ERROR_SUCCESS {
            return Err(format!(
                "Set AXMinimized to {minimized} failed (AXError {error})"
            ));
        }
    }

    Ok(())
}

/// The id of a freshly restored window. Usually the original id, but the
/// window server can assign a new one on restore; the AX element gives the
/// authoritative answer, and a diff of the app's on-screen windows covers apps
/// where the private API fails.
fn resolve_restored_window_id(
    ax_window: &AxWindow,
    window_id: u32,
    pid: i32,
    on_screen_before: &[u32],
) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(2);

    loop {
        if let Some(id) = unsafe { element_window_id(ax_window.element) } {
            return id;
        }

        let new_ids: Vec<u32> = on_screen_ids_of_pid(pid)
            .into_iter()
            .filter(|id| !on_screen_before.contains(id))
            .collect();

        match new_ids.as_slice() {
            [id] => return *id,
            ids if ids.contains(&window_id) => return window_id,
            _ => {}
        }

        if Instant::now() >= deadline {
            return window_id;
        }

        sleep(Duration::from_millis(50));
    }
}

fn wait_until_on_screen(window_id: u32, timeout: Duration) -> bool {
    let start = Instant::now();

    while start.elapsed() < timeout {
        if get_window_info(window_id).map(|info| info.on_screen) == Ok(true) {
            return true;
        }

        sleep(Duration::from_millis(50));
    }

    false
}

/// Capture the window with the given id, wherever it is (current Space or
/// not). Same pixel pipeline as `xcap`'s macOS capture.
// CGWindowListCreateImage is deprecated in favor of ScreenCaptureKit, but it
// is still what `xcap` itself relies on.
#[allow(deprecated)]
fn capture_window_image(window_id: u32) -> Result<RgbaImage, String> {
    use objc2_core_graphics::{CGDataProvider, CGImage, CGRectNull, CGWindowListCreateImage};

    // A null rect sizes the image to the window itself; fall back to the
    // window's current bounds if the window server rejects it.
    let cg_image = CGWindowListCreateImage(
        unsafe { CGRectNull },
        CGWindowListOption::OptionIncludingWindow,
        window_id,
        CGWindowImageOption::Default,
    )
    .or_else(|| {
        let bounds = get_window_info(window_id).ok()?.bounds;

        CGWindowListCreateImage(
            bounds,
            CGWindowListOption::OptionIncludingWindow,
            window_id,
            CGWindowImageOption::Default,
        )
    })
    .ok_or_else(|| "Run CGWindowListCreateImage failed".to_string())?;

    let width = CGImage::width(Some(&cg_image));
    let height = CGImage::height(Some(&cg_image));
    if width == 0 || height == 0 {
        return Err("CGWindowListCreateImage returned an empty image".to_string());
    }

    let data_provider = CGImage::data_provider(Some(&cg_image));
    let data = CGDataProvider::data(data_provider.as_deref())
        .ok_or_else(|| "Copy image data failed".to_string())?
        .to_vec();
    let bytes_per_row = CGImage::bytes_per_row(Some(&cg_image));
    if bytes_per_row < width * 4 {
        return Err("Unexpected image row size".to_string());
    }

    // Rows can have padding bytes at the end; keep only width * 4 bytes.
    let mut buffer = Vec::with_capacity(width * height * 4);
    for row in data.chunks_exact(bytes_per_row) {
        buffer.extend_from_slice(&row[..width * 4]);
    }

    // BGRA -> RGBA
    for bgra in buffer.chunks_exact_mut(4) {
        bgra.swap(0, 2);
    }

    RgbaImage::from_raw(width as u32, height as u32, buffer)
        .ok_or_else(|| "RgbaImage::from_raw failed".to_string())
}

/// Capture a freshly restored window, retrying while the deminiaturize
/// animation settles. Prefers the regular `xcap` path (the one used for
/// normal windows) once the window is listed as on-screen again; the direct
/// capture also covers windows restored on another Space.
fn capture_restored_window(window_id: u32) -> Result<RgbaImage, String> {
    let deadline = Instant::now() + Duration::from_secs(3);

    loop {
        sleep(Duration::from_millis(500));

        let mut last_error = String::new();

        match xcap::Window::all() {
            Ok(windows) => {
                if let Some(window) = windows.iter().find(|window| window.id() == window_id) {
                    match window.capture_image() {
                        // xcap doesn't detect CGWindowListCreateImage failures
                        // and returns empty images for them.
                        Ok(image) if image.width() > 0 && image.height() > 0 => return Ok(image),
                        Ok(_) => last_error = "Capture returned an empty image".to_string(),
                        Err(err) => last_error = err.to_string(),
                    }
                    debug_log(&format!("xcap capture failed: {last_error}"));
                } else {
                    debug_log(&format!("window {window_id} not in xcap list"));
                }
            }
            Err(err) => last_error = err.to_string(),
        }

        match capture_window_image(window_id) {
            Ok(image) => return Ok(image),
            Err(err) => {
                debug_log(&format!("direct capture failed: {err}"));
                if last_error.is_empty() {
                    last_error = err;
                }
            }
        }

        if Instant::now() >= deadline {
            return Err(last_error);
        }
    }
}

// TEMP DEBUG: log to stderr and to a file readable from another session.
fn debug_log(message: &str) {
    use std::io::Write;

    eprintln!("[screenshots-debug] {message}");

    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/tauri-plugin-screenshots-debug.log")
    {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let _ = writeln!(file, "[{timestamp}] {message}");
    }
}

// TEMP DEBUG: dump every CG window of a pid to diagnose capture failures.
fn debug_windows_of_pid(pid: i32) -> String {
    let Ok(dictionaries) = copy_all_window_dictionaries() else {
        return "enumeration failed".to_string();
    };

    let mut out = vec![];

    for i in 0..dictionaries.count() {
        let dictionary = unsafe { dictionaries.value_at_index(i) } as *const CFDictionary;
        if dictionary.is_null() {
            continue;
        }
        let dictionary = unsafe { &*dictionary };

        if get_i32_value(dictionary, "kCGWindowOwnerPID") != Some(pid) {
            continue;
        }

        out.push(format!(
            "(id: {:?}, layer: {:?}, onscreen: {:?}, title: {:?})",
            get_i32_value(dictionary, "kCGWindowNumber"),
            get_i32_value(dictionary, "kCGWindowLayer"),
            get_bool_value(dictionary, "kCGWindowIsOnscreen"),
            get_string_value(dictionary, "kCGWindowName").unwrap_or_default()
        ));
    }

    out.join(", ")
}

/// Capture a minimized window: restore it through the Accessibility API, wait
/// for the window server to render it, capture it, then minimize it again.
pub fn capture_minimized_window(window_id: u32) -> Result<RgbaImage, String> {
    if !is_accessibility_trusted() {
        return Err(
            "Capturing a minimized window requires the Accessibility permission. \
             Enable it in System Settings > Privacy & Security > Accessibility."
                .to_string(),
        );
    }

    let info = get_window_info(window_id)?;

    if info.on_screen {
        // Not minimized after all; capture directly.
        return capture_window_image(window_id);
    }

    // Keep the AXUIElement so the window can be minimized back even if it
    // can't be located again once restored.
    let ax_window = find_ax_window(info.pid, window_id, &info.title, true)?;

    debug_log(&format!(
        "target {window_id}: pid={}, title={:?}, on_screen={}",
        info.pid, info.title, info.on_screen
    ));
    debug_log(&format!(
        "pid windows BEFORE restore: {}",
        debug_windows_of_pid(info.pid)
    ));

    let on_screen_before = on_screen_ids_of_pid(info.pid);

    set_ax_minimized(&ax_window, false)?;

    // The window server can assign a new CGWindowID to the restored window,
    // so re-resolve the id from the AX element we're holding, falling back to
    // diffing the app's on-screen windows.
    let capture_id = resolve_restored_window_id(&ax_window, window_id, info.pid, &on_screen_before);

    debug_log(&format!("capture id resolved to {capture_id} (was {window_id})"));

    // A window restored on another Space never reports as on-screen, but the
    // direct capture can still get it, so a timeout here is not an error.
    let became_on_screen = wait_until_on_screen(capture_id, Duration::from_secs(3));

    debug_log(&format!("became on-screen: {became_on_screen}"));
    debug_log(&format!(
        "pid windows AFTER restore: {}",
        debug_windows_of_pid(info.pid)
    ));

    let capture_result = capture_restored_window(capture_id);

    // Restore the initial state even if the capture failed. A failure to
    // re-minimize only leaves the window visible, so it doesn't override a
    // successful capture.
    let _ = set_ax_minimized(&ax_window, true);

    capture_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_list_minimized_windows() {
        println!("accessibility trusted: {}", is_accessibility_trusted());

        let windows = list_minimized_windows().unwrap();
        println!("{windows:#?}");
    }
}
