// No console window behind the app in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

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

fn main() {
    let (engine, mut events) = Engine::new();
    tauri::Builder::default()
        .manage(engine)
        .invoke_handler(tauri::generate_handler![add])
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
