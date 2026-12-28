// No console window behind the app in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use tauri::{AppHandle, Emitter, Manager, State};
use zipdm_engine::Engine;

#[tauri::command]
async fn add(link: String, streams: usize, app: AppHandle, engine: State<'_, Engine>) -> Result<u64, String> {
    let folder = app
        .path()
        .download_dir()
        .map_err(|e| format!("Couldn't find the Downloads folder: {e}."))?;
    engine.set_streams(streams);
    engine.add(&link, folder)
}

// shortcut: trusts the path from our own page; look it up by download id once the engine keeps a list.
#[tauri::command]
async fn verify(path: PathBuf, checksum: String) -> Result<bool, String> {
    zipdm_engine::verify(&path, &checksum).await
}

fn main() {
    let (engine, mut events) = Engine::new();
    tauri::Builder::default()
        .manage(engine)
        .invoke_handler(tauri::generate_handler![add, verify])
        .setup(move |app| {
            let app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                while let Some(event) = events.recv().await {
                    let _ = app.emit("download", event);
                }
            });
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("zipdm couldn't start");
}
