use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Mutex;
use tauri::{
    menu::{MenuBuilder, MenuItemBuilder},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager,
};

struct OpenWindows(Mutex<Vec<String>>);

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PwaApp {
    pub id: String,
    pub name: String,
    pub url: String,
    pub icon: Option<String>,
    #[serde(default)]
    pub notifications: Option<String>,
}

fn get_warp_dir() -> Result<PathBuf, String> {
    let data_dir = dirs::data_dir().ok_or_else(|| "Could not find user data directory".to_string())?;
    let warp_dir = data_dir.join("warp");
    if !warp_dir.exists() {
        fs::create_dir_all(&warp_dir).map_err(|e| e.to_string())?;
    }
    Ok(warp_dir)
}

fn get_apps_file_path() -> Result<PathBuf, String> {
    let warp_dir = get_warp_dir()?;
    Ok(warp_dir.join("apps.json"))
}

fn read_apps() -> Result<Vec<PwaApp>, String> {
    let path = get_apps_file_path()?;
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let apps: Vec<PwaApp> = serde_json::from_str(&content).unwrap_or_default();
    Ok(apps)
}

fn write_apps(apps: &[PwaApp]) -> Result<(), String> {
    let path = get_apps_file_path()?;
    let content = serde_json::to_string_pretty(apps).map_err(|e| e.to_string())?;
    fs::write(&path, content).map_err(|e| e.to_string())?;
    Ok(())
}

fn sanitize_id(raw: &str) -> String {
    let mut clean: String = raw
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if clean.is_empty() {
        clean = "app".to_string();
    }
    clean
}

fn fetch_favicon(app_url: &str, app_id: &str) -> Option<String> {
    let warp_dir = get_warp_dir().ok()?;
    let icons_dir = warp_dir.join("icons");
    if !icons_dir.exists() {
        let _ = fs::create_dir_all(&icons_dir);
    }

    let parsed_url = reqwest::Url::parse(app_url).ok()?;
    let icon_filename = format!("{}.png", app_id);
    let target_icon_path = icons_dir.join(&icon_filename);

    // Try finding favicon from html or standard favicon.ico
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(4))
        .build()
        .ok()?;

    let mut icon_url: Option<reqwest::Url> = None;

    if let Ok(resp) = client.get(app_url).send() {
        if let Ok(html) = resp.text() {
            let document = scraper::Html::parse_document(&html);
            if let Ok(selector) = scraper::Selector::parse("link[rel*='icon'], link[rel='apple-touch-icon']") {
                for element in document.select(&selector) {
                    if let Some(href) = element.value().attr("href") {
                        if let Ok(resolved) = parsed_url.join(href) {
                            icon_url = Some(resolved);
                            break;
                        }
                    }
                }
            }
        }
    }

    let candidate_url = icon_url.unwrap_or_else(|| {
        parsed_url.join("/favicon.ico").unwrap_or_else(|_| parsed_url.clone())
    });

    if let Ok(resp) = client.get(candidate_url).send() {
        if resp.status().is_success() {
            if let Ok(bytes) = resp.bytes() {
                if !bytes.is_empty() {
                    let _ = fs::write(&target_icon_path, bytes);
                    return Some(target_icon_path.to_string_lossy().to_string());
                }
            }
        }
    }

    None
}

fn icon_to_data_url(path_str: &str) -> Option<String> {
    let path = std::path::Path::new(path_str);
    if path.exists() {
        if let Ok(bytes) = fs::read(path) {
            let mime = if path_str.ends_with(".ico") {
                "image/x-icon"
            } else if path_str.ends_with(".svg") {
                "image/svg+xml"
            } else {
                "image/png"
            };
            let b64 = use_base64(&bytes);
            return Some(format!("data:{};base64,{}", mime, b64));
        }
    }
    None
}

fn use_base64(bytes: &[u8]) -> String {
    // Simple base64 encode using std without extra dependencies
    const CHARSET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::with_capacity((bytes.len() + 2) / 3 * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };

        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | (b2 as u32);
        result.push(CHARSET[((n >> 18) & 63) as usize] as char);
        result.push(CHARSET[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            result.push(CHARSET[((n >> 6) & 63) as usize] as char);
        } else {
            result.push('=');
        }
        if chunk.len() > 2 {
            result.push(CHARSET[(n & 63) as usize] as char);
        } else {
            result.push('=');
        }
    }
    result
}

#[tauri::command]
fn get_apps() -> Result<Vec<PwaApp>, String> {
    let mut apps = read_apps()?;
    for app in &mut apps {
        if let Some(ref icon_path) = app.icon {
            if !icon_path.starts_with("data:") {
                app.icon = icon_to_data_url(icon_path).or_else(|| app.icon.clone());
            }
        }
    }
    Ok(apps)
}

fn write_desktop_shortcut(app: &PwaApp) -> Result<String, String> {
    let data_dir = dirs::data_dir().ok_or_else(|| "Could not find data directory".to_string())?;
    let applications_dir = data_dir.join("applications");
    if !applications_dir.exists() {
        fs::create_dir_all(&applications_dir).map_err(|e| e.to_string())?;
    }

    let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let desktop_file_path = applications_dir.join(format!("warp-{}.desktop", app.id));

    let icon_line = if let Some(icon) = &app.icon {
        format!("Icon={}\n", icon)
    } else {
        "Icon=warp\n".to_string()
    };

    let desktop_content = format!(
        "[Desktop Entry]\n\
        Type=Application\n\
        Name={name}\n\
        Comment=PWA running with Warp\n\
        Exec={exe} --app {id}\n\
        {icon_line}\
        Terminal=false\n\
        Categories=Network;WebBrowser;\n\
        StartupWMClass=warp-{id}\n",
        name = app.name,
        exe = current_exe.to_string_lossy(),
        id = app.id,
        icon_line = icon_line
    );

    fs::write(&desktop_file_path, desktop_content).map_err(|e| e.to_string())?;
    Ok(desktop_file_path.to_string_lossy().to_string())
}

#[tauri::command]
fn save_app(
    name: String,
    url: String,
    folder_id: String,
    is_edit: Option<bool>,
    old_folder_id: Option<String>,
) -> Result<PwaApp, String> {
    let id = sanitize_id(&folder_id);
    let mut apps = read_apps()?;
    let is_editing = is_edit.unwrap_or(false);

    let warp_dir = get_warp_dir()?;
    let profiles_dir = warp_dir.join("profiles");
    let icons_dir = warp_dir.join("icons");

    let existing_idx = if is_editing {
        let lookup_id = old_folder_id
            .as_deref()
            .map(sanitize_id)
            .unwrap_or_else(|| id.clone());
        apps.iter().position(|a| a.id == lookup_id)
    } else {
        apps.iter().position(|a| a.id == id)
    };

    if !is_editing && existing_idx.is_some() {
        return Err(format!(
            "A profile directory with the name '{}' already exists. Please choose a different directory name.",
            id
        ));
    }

    if is_editing && existing_idx.is_none() {
        return Err("Application profile was not found to update.".to_string());
    }

    // If editing and folder_id has changed, migrate profile folder, icon and shortcut
    if is_editing {
        if let Some(idx) = existing_idx {
            let old_id = apps[idx].id.clone();
            if old_id != id {
                // Ensure new id is not already used by another app
                if apps.iter().any(|a| a.id == id) {
                    return Err(format!(
                        "A profile directory with the name '{}' already exists. Please choose a different directory name.",
                        id
                    ));
                }

                // Migrate profile folder on disk
                let old_profile_dir = profiles_dir.join(&old_id);
                let new_profile_dir = profiles_dir.join(&id);

                if old_profile_dir.exists() {
                    if new_profile_dir.exists() {
                        return Err(format!(
                            "Directory '{}' already exists on disk. Please choose another directory name.",
                            id
                        ));
                    }
                    fs::rename(&old_profile_dir, &new_profile_dir).map_err(|e| {
                        format!("Failed to move profile data from '{}' to '{}': {}", old_id, id, e)
                    })?;
                }

                // Migrate icon file if present
                let old_icon_path = icons_dir.join(format!("{}.png", old_id));
                let new_icon_path = icons_dir.join(format!("{}.png", id));
                if old_icon_path.exists() && !new_icon_path.exists() {
                    let _ = fs::rename(&old_icon_path, &new_icon_path);
                }

                // If desktop shortcut exists, migrate it
                if let Some(data_dir) = dirs::data_dir() {
                    let applications_dir = data_dir.join("applications");
                    let old_desktop = applications_dir.join(format!("warp-{}.desktop", old_id));
                    if old_desktop.exists() {
                        let _ = fs::remove_file(old_desktop);
                        let updated_app = PwaApp {
                            id: id.clone(),
                            name: name.trim().to_string(),
                            url: url.trim().to_string(),
                            icon: if new_icon_path.exists() {
                                Some(new_icon_path.to_string_lossy().to_string())
                            } else {
                                apps[idx].icon.clone()
                            },
                            notifications: apps[idx].notifications.clone(),
                        };
                        let _ = write_desktop_shortcut(&updated_app);
                    }
                }
            }
        }
    }

    // Check if updating or adding
    let icon_path = fetch_favicon(&url, &id);
    let existing_notifications = existing_idx.and_then(|idx| apps[idx].notifications.clone());

    let mut app = PwaApp {
        id: id.clone(),
        name: name.trim().to_string(),
        url: url.trim().to_string(),
        icon: icon_path,
        notifications: existing_notifications,
    };

    if let Some(idx) = existing_idx {
        apps[idx].id = app.id.clone();
        apps[idx].name = app.name.clone();
        apps[idx].url = app.url.clone();
        if app.icon.is_some() {
            apps[idx].icon = app.icon.clone();
        } else {
            // Keep existing icon if new fetch didn't return one, updating path if id changed
            if let Some(ref _old_icon) = apps[idx].icon {
                let new_icon_str = format!("{}.png", id);
                let new_icon_path = icons_dir.join(&new_icon_str);
                if new_icon_path.exists() {
                    apps[idx].icon = Some(new_icon_path.to_string_lossy().to_string());
                }
            }
            app.icon = apps[idx].icon.clone();
        }
    } else {
        apps.push(app.clone());
    }

    write_apps(&apps)?;

    // Return data url to frontend
    if let Some(ref path) = app.icon {
        app.icon = icon_to_data_url(path).or_else(|| app.icon.clone());
    }
    Ok(app)
}

#[tauri::command]
fn set_app_notification_permission(id: String, permission: String) -> Result<(), String> {
    let mut apps = read_apps()?;
    if let Some(app) = apps.iter_mut().find(|a| a.id == id) {
        app.notifications = if permission == "default" {
            None
        } else {
            Some(permission)
        };
        write_apps(&apps)?;
        Ok(())
    } else {
        Err("App not found".to_string())
    }
}

#[tauri::command]
fn delete_app(id: String) -> Result<(), String> {
    let mut apps = read_apps()?;
    apps.retain(|a| a.id != id);
    write_apps(&apps)?;
    Ok(())
}

#[tauri::command]
fn reorder_apps(app_ids: Vec<String>) -> Result<(), String> {
    let current_apps = read_apps()?;
    let mut reordered: Vec<PwaApp> = Vec::new();

    for id in &app_ids {
        if let Some(app) = current_apps.iter().find(|a| &a.id == id) {
            reordered.push(app.clone());
        }
    }

    // Keep any apps that weren't in the provided list
    for app in current_apps {
        if !reordered.iter().any(|a| a.id == app.id) {
            reordered.push(app);
        }
    }

    write_apps(&reordered)?;
    Ok(())
}

fn launch_yab_app(app_handle: &AppHandle, app: &PwaApp) -> Result<(), String> {
    let mut cmd = Command::new("yab");
    cmd.arg("--pwa")
        .arg(&app.url)
        .arg("--title")
        .arg(&app.name)
        .arg("--dynamic-title");

    let profile = app.id.trim();
    if !profile.is_empty() {
        cmd.arg("--profile").arg(profile);
    }

    cmd.spawn()
        .map_err(|e| format!("Failed to launch yab: {}", e))?;

    let handle = app_handle.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(1));
        sync_yab_titles(&handle);
    });

    Ok(())
}

#[derive(Debug, Deserialize)]
struct YabOpenWindow {
    profile: String,
    title: String,
}

fn fetch_yab_open_windows() -> Option<Vec<YabOpenWindow>> {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_millis(200))
        .build()
        .ok()?;

    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "list_open_windows",
            "arguments": {}
        }
    });

    let res = client
        .post("http://127.0.0.1:3567/mcp")
        .header("Content-Type", "application/json")
        .body(payload.to_string())
        .send()
        .ok()?;

    if !res.status().is_success() {
        return None;
    }

    let body = res.text().ok()?;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    let result = json.get("result")?;

    if result.get("isError").and_then(|v| v.as_bool()) == Some(true) {
        return None;
    }

    let text = result
        .get("content")?
        .get(0)?
        .get("text")?
        .as_str()?;

    serde_json::from_str::<Vec<YabOpenWindow>>(text).ok()
}

fn sync_yab_titles(app_handle: &AppHandle) {
    let handle = app_handle.clone();
    std::thread::spawn(move || {
        let Some(open_windows) = fetch_yab_open_windows() else {
            return;
        };

        let title_by_profile: HashMap<String, String> = open_windows
            .into_iter()
            .map(|w| (w.profile, w.title.trim().to_string()))
            .collect();

        if let Ok(mut apps) = read_apps() {
            let mut changed = false;
            let mut open_ids = Vec::new();
            for app_item in apps.iter_mut() {
                if let Some(new_title) = title_by_profile.get(&app_item.id) {
                    open_ids.push(app_item.id.clone());
                    if !new_title.is_empty() && new_title != &app_item.name {
                        app_item.name = new_title.clone();
                        changed = true;
                    }
                }
            }

            let mut open_changed = false;
            if let Some(state) = handle.try_state::<OpenWindows>() {
                if let Ok(mut guard) = state.0.lock() {
                    if *guard != open_ids {
                        *guard = open_ids;
                        open_changed = true;
                    }
                }
            }

            if changed {
                let _ = write_apps(&apps);
            }
            if changed || open_changed {
                let main_handle = handle.clone();
                let _ = handle.run_on_main_thread(move || {
                    update_tray_menu(&main_handle);
                });
                let _ = handle.emit("apps-updated", ());
            }
        }
    });
}

#[tauri::command]
fn sync_titles(app_handle: AppHandle) {
    sync_yab_titles(&app_handle);
}

fn handle_yab_sse_event(app_handle: &AppHandle, event_name: &str, data_json: &str) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(data_json) else {
        return;
    };
    let Some(profile) = val.get("profile").and_then(|v| v.as_str()) else {
        return;
    };

    let mut tray_needs_update = false;
    let mut apps_changed = false;

    match event_name {
        "window_opened" => {
            if let Some(state) = app_handle.try_state::<OpenWindows>() {
                if let Ok(mut guard) = state.0.lock() {
                    if !guard.iter().any(|id| id == profile) {
                        guard.push(profile.to_string());
                        tray_needs_update = true;
                    }
                }
            }
            if let Some(title) = val.get("title").and_then(|v| v.as_str()).map(str::trim) {
                if !title.is_empty() {
                    if let Ok(mut apps) = read_apps() {
                        if let Some(app_item) = apps.iter_mut().find(|a| a.id == profile) {
                            if app_item.name != title {
                                app_item.name = title.to_string();
                                apps_changed = write_apps(&apps).is_ok();
                            }
                        }
                    }
                }
            }
        }
        "window_closed" => {
            if let Some(state) = app_handle.try_state::<OpenWindows>() {
                if let Ok(mut guard) = state.0.lock() {
                    let before = guard.len();
                    guard.retain(|id| id != profile);
                    if guard.len() != before {
                        tray_needs_update = true;
                    }
                }
            }
        }
        "title_changed" => {
            if let Some(title) = val.get("title").and_then(|v| v.as_str()).map(str::trim) {
                if !title.is_empty() {
                    if let Ok(mut apps) = read_apps() {
                        if let Some(app_item) = apps.iter_mut().find(|a| a.id == profile) {
                            if app_item.name != title {
                                app_item.name = title.to_string();
                                apps_changed = write_apps(&apps).is_ok();
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }

    if tray_needs_update || apps_changed {
        let main_handle = app_handle.clone();
        let _ = app_handle.run_on_main_thread(move || {
            update_tray_menu(&main_handle);
        });
        let _ = app_handle.emit("apps-updated", ());
    }
}

fn listen_yab_events(app_handle: AppHandle) {
    std::thread::spawn(move || {
        let client = match reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(None)
            .build()
        {
            Ok(c) => c,
            Err(_) => return,
        };

        loop {
            match client.get("http://127.0.0.1:3567/events").send() {
                Ok(res) if res.status().is_success() => {
                    sync_yab_titles(&app_handle);
                    let reader = BufReader::new(res);
                    let mut current_event = String::new();
                    for line in reader.lines() {
                        let Ok(line) = line else {
                            break;
                        };
                        if let Some(ev) = line.strip_prefix("event:") {
                            current_event = ev.trim().to_string();
                        } else if let Some(data) = line.strip_prefix("data:") {
                            if !current_event.is_empty() {
                                handle_yab_sse_event(&app_handle, &current_event, data.trim());
                            }
                        } else if line.is_empty() {
                            current_event.clear();
                        }
                    }
                }
                _ => {}
            }
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
    });
}

#[tauri::command]
fn launch_app(app_handle: AppHandle, id: String) -> Result<(), String> {
    let apps = read_apps()?;
    let app = apps.into_iter().find(|a| a.id == id).ok_or_else(|| "App not found".to_string())?;

    launch_yab_app(&app_handle, &app)
}

#[tauri::command]
fn create_desktop_shortcut(id: String) -> Result<String, String> {
    let apps = read_apps()?;
    let app = apps.into_iter().find(|a| a.id == id).ok_or_else(|| "App not found".to_string())?;

    write_desktop_shortcut(&app)
}

#[tauri::command]
fn get_active_app_ids(app_handle: AppHandle) -> Vec<String> {
    app_handle
        .try_state::<OpenWindows>()
        .and_then(|s| s.0.lock().ok().map(|g| g.clone()))
        .unwrap_or_default()
}

#[tauri::command]
fn close_app(app_handle: AppHandle, id: String) -> Result<(), String> {
    let window_label = format!("pwa-{}", id);
    if let Some(win) = app_handle.get_webview_window(&window_label) {
        win.destroy().map_err(|e| e.to_string())?;
        update_tray_menu(&app_handle);
    }
    Ok(())
}


pub fn update_tray_menu(app_handle: &AppHandle) {
    let tray = match app_handle.tray_by_id("main-tray") {
        Some(t) => t,
        None => return,
    };

    let show_launcher_item = match MenuItemBuilder::with_id("show_launcher", "Open Warp Launcher").build(app_handle) {
        Ok(i) => i,
        Err(_) => return,
    };
    let update_windows_item = match MenuItemBuilder::with_id("update_windows", "Update windows list").build(app_handle) {
        Ok(i) => i,
        Err(_) => return,
    };
    let quit_item = match MenuItemBuilder::with_id("quit", "Quit Warp").build(app_handle) {
        Ok(i) => i,
        Err(_) => return,
    };

    let mut menu_builder = MenuBuilder::new(app_handle)
        .item(&show_launcher_item)
        .item(&update_windows_item)
        .separator();

    let apps = read_apps().unwrap_or_default();
    let open_ids: Vec<String> = app_handle
        .try_state::<OpenWindows>()
        .and_then(|s| s.0.lock().ok().map(|g| g.clone()))
        .unwrap_or_default();
    let mut has_active = false;

    for pwa in &apps {
        if open_ids.contains(&pwa.id) {
            has_active = true;
            if let Ok(app_item) = MenuItemBuilder::with_id(format!("app:{}", pwa.id), format!("🟢 {}", pwa.name)).build(app_handle) {
                menu_builder = menu_builder.item(&app_item);
            }
        }
    }

    if has_active {
        menu_builder = menu_builder.separator();
    }

    if let Ok(tray_menu) = menu_builder.item(&quit_item).build() {
        let _ = tray.set_menu(Some(tray_menu));
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(OpenWindows(Mutex::new(Vec::new())))
        .setup(|app| {
            if cfg!(debug_assertions) {
                app.handle().plugin(
                    tauri_plugin_log::Builder::default()
                        .level(log::LevelFilter::Info)
                        .build(),
                )?;
            }

            // Setup Tray Icon
            let show_launcher_item = MenuItemBuilder::with_id("show_launcher", "Open Warp Launcher").build(app)?;
            let quit_item = MenuItemBuilder::with_id("quit", "Quit Warp").build(app)?;
            let tray_menu = MenuBuilder::new(app)
                .item(&show_launcher_item)
                .separator()
                .item(&quit_item)
                .build()?;

            let mut tray_builder = TrayIconBuilder::with_id("main-tray")
                .menu(&tray_menu)
                .show_menu_on_left_click(false);

            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }

            tray_builder
                .on_tray_icon_event(|tray, event| {
                    let app_handle = tray.app_handle();
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event {
                        sync_yab_titles(app_handle);
                        if let Some(main_win) = app_handle.get_webview_window("main") {
                            let _ = main_win.show();
                            let _ = main_win.set_focus();
                        }
                    } else if let TrayIconEvent::Click {
                        button: MouseButton::Right,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event {
                        sync_yab_titles(app_handle);
                    }
                })
                .on_menu_event(|app_handle, event| {
                    let id_str = event.id.as_ref();
                    if id_str == "show_launcher" {
                        if let Some(main_win) = app_handle.get_webview_window("main") {
                            let _ = main_win.show();
                            let _ = main_win.set_focus();
                        }
                    } else if id_str == "update_windows" {
                        sync_yab_titles(app_handle);
                    } else if id_str == "quit" {
                        app_handle.exit(0);
                    } else if let Some(app_id) = id_str.strip_prefix("app:") {
                        if let Ok(apps) = read_apps() {
                            if let Some(target_app) = apps.into_iter().find(|a| a.id == app_id) {
                                let _ = launch_yab_app(app_handle, &target_app);
                            }
                        }
                    }
                })
                .build(app)?;

            update_tray_menu(app.handle());
            listen_yab_events(app.handle().clone());

            // CLI arguments parsing for direct PWA launch: e.g. warp --app <folder_id>
            let args: Vec<String> = std::env::args().collect();
            let mut direct_app_id: Option<String> = None;

            let mut i = 1;
            while i < args.len() {
                if args[i] == "--app" && i + 1 < args.len() {
                    direct_app_id = Some(args[i + 1].clone());
                    break;
                }
                i += 1;
            }

            if let Some(app_id) = direct_app_id {
                let apps = read_apps().unwrap_or_default();
                if let Some(target_app) = apps.into_iter().find(|a| a.id == app_id) {
                    let _ = launch_yab_app(app.handle(), &target_app);
                    // Hide the default launcher window if opened directly with --app
                    if let Some(main_win) = app.get_webview_window("main") {
                        let _ = main_win.hide();
                    }
                }
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
                sync_yab_titles(window.app_handle());
            } else if let tauri::WindowEvent::Destroyed = event {
                update_tray_menu(window.app_handle());
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_apps,
            save_app,
            delete_app,
            launch_app,
            create_desktop_shortcut,
            reorder_apps,
            set_app_notification_permission,
            get_active_app_ids,
            close_app,
            sync_titles
        ])
        .run(tauri::generate_context!())
        .expect("error while building tauri application");
}
