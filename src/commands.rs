use std::{
    fs::{create_dir_all, remove_dir_all, remove_file},
    path::PathBuf,
};

use serde::Serialize;
use tauri::{command, AppHandle, Manager, Runtime};
use xcap::{Monitor, Window};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScreenshotableWindow {
    pub id: u32,
    pub name: String,
    pub title: String,
    pub app_name: String,
    pub is_minimized: bool,
}

#[derive(Debug, Serialize)]
pub struct ScreenshotableMonitor {
    pub id: u32,
    pub name: String,
}

/// Get all windows that can take screenshots.
///
/// # Returns
/// - `Ok(Vec<ScreenshotableWindow>)`: List of screenshotable window information.
/// - `Err(String)`: An error message string on failure.
///
/// # Example
/// ```
/// use tauri_plugin_screenshots::get_screenshotable_windows;
///
/// let windows = get_screenshotable_windows().await.unwrap();
/// println!("{:#?}", windows); // Vec<ScreenshotableWindow>
/// ```
fn window_display_name(app_name: &str, title: &str) -> String {
    if title.is_empty() || app_name.eq(title) {
        app_name.to_string()
    } else {
        format!("{} - {}", app_name, title)
    }
}

#[command]
pub async fn get_screenshotable_windows() -> Result<Vec<ScreenshotableWindow>, String> {
    let windows = Window::all().map_err(|err| err.to_string())?;

    let mut screenshotable_windows = vec![];

    for window in windows {
        // Minimized windows can't take screenshots on these platforms
        #[cfg(not(target_os = "macos"))]
        if window.is_minimized() {
            continue;
        }

        let app_name = window.app_name().to_string();
        let title = window.title().to_string();

        screenshotable_windows.push(ScreenshotableWindow {
            id: window.id(),
            name: window_display_name(&app_name, &title),
            title,
            app_name,
            is_minimized: window.is_minimized(),
        });
    }

    // On macOS, minimized windows are never returned by `Window::all()`; list
    // them separately so they can be captured (restored on demand).
    #[cfg(target_os = "macos")]
    for window in crate::macos::list_minimized_windows()? {
        screenshotable_windows.push(ScreenshotableWindow {
            id: window.id,
            name: window_display_name(&window.app_name, &window.title),
            title: window.title,
            app_name: window.app_name,
            is_minimized: true,
        });
    }

    Ok(screenshotable_windows)
}

/// Get all monitors that can take screenshots.
///
/// # Returns
/// - `Ok(Vec<ScreenshotableMonitor>)`: List of screenshotable monitor information.
/// - `Err(String)`: An error message string on failure.
///
/// # Example
/// ```
/// use tauri_plugin_screenshots::get_screenshotable_monitors;
///
/// let monitors = get_screenshotable_monitors().await.unwrap();
/// println!("{:#?}", monitors); // Vec<ScreenshotableMonitor>
/// ```
#[command]
pub async fn get_screenshotable_monitors() -> Result<Vec<ScreenshotableMonitor>, String> {
    let monitors = Monitor::all().map_err(|err| err.to_string())?;

    let mut screenshotable_monitors = vec![];

    for monitor in monitors {
        screenshotable_monitors.push(ScreenshotableMonitor {
            id: monitor.id(),
            name: monitor.name().to_string(),
        });
    }

    Ok(screenshotable_monitors)
}

fn get_save_dir<R: Runtime>(app_handle: AppHandle<R>) -> Result<PathBuf, String> {
    let save_dir = app_handle
        .path()
        .app_data_dir()
        .map_err(|err| err.to_string())?
        .join("tauri-plugin-screenshots");

    Ok(save_dir)
}

fn get_save_path<R: Runtime>(
    app_handle: AppHandle<R>,
    id: u32,
    is_window: bool,
) -> Result<PathBuf, String> {
    let prefix = if is_window { "window" } else { "monitor" };

    let save_dir = get_save_dir(app_handle)?;

    create_dir_all(&save_dir).map_err(|err| err.to_string())?;

    let save_path = save_dir.join(format!("{prefix}-{id}.png"));

    return Ok(save_path);
}

/// Get a screenshot of the window with the specified id.
///
/// On macOS, a minimized window is temporarily restored through the
/// Accessibility API, captured, then minimized again. This requires the
/// Accessibility permission (System Settings > Privacy & Security >
/// Accessibility).
///
/// # Arguments
///
/// - `id`: Window id.
///
/// # Returns
/// - `Ok(PathBuf)`: Path to store the image.
/// - `Err(String)`: An error message string on failure.
///
/// # Example
/// ```
/// use tauri_plugin_screenshots::get_window_screenshot;
///
/// let path = get_window_screenshot(app_handle, 1).await.unwrap();
/// println!("{:?}", path); // xx/tauri-plugin-screenshots/window-1.png
/// ```
#[command]
pub async fn get_window_screenshot<R: Runtime>(
    app_handle: AppHandle<R>,
    id: u32,
) -> Result<PathBuf, String> {
    let windows = Window::all().map_err(|err| err.to_string())?;

    if let Some(window) = windows.iter().find(|item| item.id() == id) {
        // Minimized windows can't take screenshots.
        if window.is_minimized() {
            return Err("Minimized windows can't take screenshots".to_string());
        }

        let image = window.capture_image().map_err(|err| err.to_string())?;

        let save_path = get_save_path(app_handle, window.id(), true)?;

        image.save(&save_path).map_err(|err| err.to_string())?;

        return Ok(save_path);
    }

    // On macOS, minimized windows are not in `Window::all()`; restore the
    // window, capture it, then re-minimize it.
    #[cfg(target_os = "macos")]
    {
        let save_path = get_save_path(app_handle, id, true)?;

        return tauri::async_runtime::spawn_blocking(move || {
            let image = crate::macos::capture_minimized_window(id)?;

            image.save(&save_path).map_err(|err| err.to_string())?;

            Ok(save_path)
        })
        .await
        .map_err(|err| err.to_string())?;
    }

    #[cfg(not(target_os = "macos"))]
    Err("Window not found".to_string())
}

/// Get a screenshot of the monitor with the specified id.
///
/// # Arguments
///
/// - `id`: Monitor id.
///
/// # Returns
/// - `Ok(PathBuf)`: Path to store the image.
/// - `Err(String)`: An error message string on failure.
///
/// # Example
/// ```
/// use tauri_plugin_screenshots::get_monitor_screenshot;
///
/// let path = get_monitor_screenshot(app_handle, 1).await.unwrap();
/// println!("{:?}", path); // xx/tauri-plugin-screenshots/monitor-1.png
/// ```
#[command]
pub async fn get_monitor_screenshot<R: Runtime>(
    app_handle: AppHandle<R>,
    id: u32,
) -> Result<PathBuf, String> {
    let monitors = Monitor::all().map_err(|err| err.to_string())?;

    if let Some(monitor) = monitors.iter().find(|item| item.id() == id) {
        let image = monitor.capture_image().map_err(|err| err.to_string())?;

        let save_path = get_save_path(app_handle, monitor.id(), false)?;

        image.save(&save_path).map_err(|err| err.to_string())?;

        return Ok(save_path);
    };

    Err("Monitor not found".to_string())
}

/// Remove locally stored window screenshots.
///
/// # Arguments
///
/// - `id`: Window id.
///
/// # Returns
/// - `Ok(())`: Success.
/// - `Err(String)`: An error message string on failure.
///
/// # Example
/// ```
/// use tauri_plugin_screenshots::remove_window_screenshot;
///
/// remove_window_screenshot(app_handle, 1).await.unwrap();
/// ```
#[command]
pub async fn remove_window_screenshot<R: Runtime>(
    app_handle: AppHandle<R>,
    id: u32,
) -> Result<(), String> {
    let path = get_save_path(app_handle, id, true)?;

    remove_file(path).map_err(|err| err.to_string())
}

/// Remove locally stored monitor screenshots.
///
/// # Arguments
///
/// - `id`: Monitor id.
///
/// # Returns
/// - `Ok(())`: Success.
/// - `Err(String)`: An error message string on failure.
///
/// # Example
/// ```
/// use tauri_plugin_screenshots::remove_monitor_screenshot;
///
/// remove_monitor_screenshot(app_handle, 1).await.unwrap();
/// ```
#[command]
pub async fn remove_monitor_screenshot<R: Runtime>(
    app_handle: AppHandle<R>,
    id: u32,
) -> Result<(), String> {
    let path = get_save_path(app_handle, id, false)?;

    remove_file(path).map_err(|err| err.to_string())
}

/// Remove all locally stored screenshots.
///
/// # Returns
/// - `Ok(())`: Success.
/// - `Err(String)`: An error message string on failure.
///
/// # Example
/// ```
/// use tauri_plugin_screenshots::clear_screenshots;
///
/// clear_screenshots(app_handle).await.unwrap();
#[command]
pub async fn clear_screenshots<R: Runtime>(app_handle: AppHandle<R>) -> Result<(), String> {
    let save_dir = get_save_dir(app_handle)?;

    remove_dir_all(save_dir).map_err(|err| err.to_string())
}
