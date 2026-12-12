#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! The layerling desktop shell: the static web build in a native window, plus a small file bridge.
//!
//! The web app saves into files of the user's choosing wherever the browser offers the File System
//! Access pickers (`showSaveFilePicker` / `showOpenFilePicker`), and hands every other export to the
//! browser as a download. A webview has neither, so `bridge.js` provides both on top of the native
//! macOS open and save panels and the commands below.
//!
//! The page can only read, write or remove a file the user picked in one of those panels during this
//! session: every path a panel hands back goes into `Picked`, and every file command checks it first.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use tauri::ipc::{InvokeBody, Request, Response};
use tauri::{Manager, State, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_dialog::{DialogExt, FilePath};

#[derive(Default)]
struct Picked {
    /// Files the user chose in a panel: the only ones the page may touch.
    files: Mutex<HashSet<PathBuf>>,
    /// The folder each picker id used last, so a panel reopens where the user left it.
    folders: Mutex<HashMap<String, PathBuf>>,
    /// Design files Finder asked the app to open (a double-click, or one dropped on the Dock icon) that the
    /// page has not taken yet. The page takes them through `window.launchQueue` once it is ready for them.
    launched: Mutex<Vec<PathBuf>>,
}

impl Picked {
    fn allow(&self, path: &Path) {
        self.files.lock().unwrap().insert(path.to_path_buf());
    }

    fn check(&self, path: &str) -> Result<PathBuf, String> {
        let path = PathBuf::from(path);
        if self.files.lock().unwrap().contains(&path) {
            Ok(path)
        } else {
            Err("This file was not chosen in a file dialog.".into())
        }
    }

    fn remember_folder(&self, id: &Option<String>, path: &Path) {
        if let (Some(id), Some(folder)) = (id, path.parent()) {
            self.folders.lock().unwrap().insert(id.clone(), folder.to_path_buf());
        }
    }

    fn folder(&self, id: &Option<String>) -> Option<PathBuf> {
        id.as_ref().and_then(|id| self.folders.lock().unwrap().get(id).cloned())
    }
}

#[derive(Deserialize)]
struct Filter {
    name: String,
    extensions: Vec<String>,
}

fn into_path(file: FilePath) -> Option<PathBuf> {
    file.into_path().ok()
}

/// The save panel. None when it is closed without a choice.
#[tauri::command]
async fn pick_save(
    app: tauri::AppHandle,
    picked: State<'_, Picked>,
    suggested_name: Option<String>,
    filters: Vec<Filter>,
    id: Option<String>,
) -> Result<Option<String>, String> {
    let mut dialog = app.dialog().file();
    if let Some(name) = suggested_name.filter(|n| !n.is_empty()) {
        dialog = dialog.set_file_name(name);
    }
    for filter in &filters {
        let extensions: Vec<&str> = filter.extensions.iter().map(String::as_str).collect();
        dialog = dialog.add_filter(&filter.name, &extensions);
    }
    if let Some(folder) = picked.folder(&id) {
        dialog = dialog.set_directory(folder);
    }
    let Some(path) = dialog.blocking_save_file().and_then(into_path) else {
        return Ok(None);
    };
    picked.allow(&path);
    picked.remember_folder(&id, &path);
    Ok(Some(path.to_string_lossy().into_owned()))
}

/// The open panel. Empty when it is closed without a choice.
#[tauri::command]
async fn pick_open(
    app: tauri::AppHandle,
    picked: State<'_, Picked>,
    multiple: bool,
    filters: Vec<Filter>,
    id: Option<String>,
) -> Result<Vec<String>, String> {
    let mut dialog = app.dialog().file();
    for filter in &filters {
        let extensions: Vec<&str> = filter.extensions.iter().map(String::as_str).collect();
        dialog = dialog.add_filter(&filter.name, &extensions);
    }
    if let Some(folder) = picked.folder(&id) {
        dialog = dialog.set_directory(folder);
    }
    let paths: Vec<PathBuf> = if multiple {
        dialog.blocking_pick_files().unwrap_or_default().into_iter().filter_map(into_path).collect()
    } else {
        dialog.blocking_pick_file().and_then(into_path).into_iter().collect()
    };
    for path in &paths {
        picked.allow(path);
    }
    if let Some(first) = paths.first() {
        picked.remember_folder(&id, first);
    }
    Ok(paths.into_iter().map(|p| p.to_string_lossy().into_owned()).collect())
}

#[derive(Serialize)]
struct Stat {
    size: u64,
    /// Milliseconds since 1970, as `File.lastModified`.
    modified: f64,
}

#[tauri::command]
async fn stat_file(picked: State<'_, Picked>, path: String) -> Result<Stat, String> {
    let path = picked.check(&path)?;
    let meta = fs::metadata(&path).map_err(|e| e.to_string())?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as f64)
        .unwrap_or(0.0);
    Ok(Stat { size: meta.len(), modified })
}

#[tauri::command]
async fn read_file(picked: State<'_, Picked>, path: String) -> Result<Response, String> {
    let path = picked.check(&path)?;
    fs::read(&path).map(Response::new).map_err(|e| e.to_string())
}

/// Writes the raw request body into the file named by the `x-path` header (percent-encoded). It goes into a
/// temporary file beside it first and is then renamed over it, so a failed write leaves the old file whole -
/// as a browser's `createWritable().close()` does.
#[tauri::command]
async fn write_file(picked: State<'_, Picked>, request: Request<'_>) -> Result<(), String> {
    let InvokeBody::Raw(bytes) = request.body() else {
        return Err("Expected the file's bytes".into());
    };
    let encoded = request
        .headers()
        .get("x-path")
        .and_then(|v| v.to_str().ok())
        .ok_or("Missing x-path header")?;
    let path = picked.check(&percent_decode(encoded)?)?;
    let file_name = path.file_name().ok_or("Not a file")?.to_string_lossy().into_owned();
    let temp = path.with_file_name(format!(".{file_name}.layerling-saving"));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|e| e.to_string())
}

#[tauri::command]
async fn remove_file(picked: State<'_, Picked>, path: String) -> Result<(), String> {
    let path = picked.check(&path)?;
    fs::remove_file(&path).map_err(|e| e.to_string())
}

/// The design files Finder handed over since the page last asked, oldest first.
#[tauri::command]
fn take_launched_files(picked: State<'_, Picked>) -> Vec<String> {
    picked.launched.lock().unwrap().drain(..).map(|p| p.to_string_lossy().into_owned()).collect()
}

fn percent_decode(text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).map_err(|e| e.to_string())?;
            out.push(u8::from_str_radix(hex, 16).map_err(|e| e.to_string())?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|e| e.to_string())
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Picked::default())
        .invoke_handler(tauri::generate_handler![pick_save, pick_open, stat_file, read_file, write_file, remove_file, take_launched_files])
        .setup(|app| {
            WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
                .title("layerling")
                .inner_size(1440.0, 900.0)
                .min_inner_size(900.0, 600.0)
                // Files dropped on the window go to the page, which imports them, not to the shell.
                .disable_drag_drop_handler()
                .initialization_script(include_str!("bridge.js"))
                .build()?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building layerling")
        .run(|app, event| {
            // A .lyl double-clicked in Finder: at launch this comes before the page has loaded, and while the
            // app runs it comes to this same instance. Either way the files wait in `launched`; the page is
            // told to take them, and if it is not ready yet it takes them as soon as it asks for its files.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Opened { urls } = event {
                let picked = app.state::<Picked>();
                for path in urls.iter().filter_map(|url| url.to_file_path().ok()) {
                    picked.allow(&path);
                    picked.launched.lock().unwrap().push(path);
                }
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                    let _ = window.eval("window.__layerlingFilesLaunched && window.__layerlingFilesLaunched()");
                }
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app, event);
        });
}
