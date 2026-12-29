// No console window behind the app in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::{Update, UpdaterExt};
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

/// The interface calls this once it is listening, so it hears about every saved download.
#[tauri::command]
async fn restore(engine: State<'_, Engine>) -> Result<(), String> {
    engine.restore();
    Ok(())
}

#[tauri::command]
fn pause(id: u64, engine: State<Engine>) {
    engine.pause(id);
}

#[tauri::command]
fn resume(id: u64, engine: State<Engine>) {
    engine.resume(id);
}

#[tauri::command]
fn remove(id: u64, engine: State<Engine>) {
    engine.remove(id);
}

#[tauri::command]
fn start_over(id: u64, engine: State<Engine>) {
    engine.start_over(id);
}

async fn find_update(app: &AppHandle) -> Result<Option<Update>, String> {
    let updater = app.updater().map_err(update_error)?;
    updater.check().await.map_err(update_error)
}

fn update_error(error: tauri_plugin_updater::Error) -> String {
    format!("Couldn't update: {error}.")
}

/// The version on offer, if it's newer than this one.
#[tauri::command]
async fn check_update(app: AppHandle) -> Result<Option<String>, String> {
    Ok(find_update(&app).await?.map(|update| update.version))
}

/// Downloads the update, checks its signature, installs it and starts the new version.
#[tauri::command]
async fn install_update(app: AppHandle, engine: State<'_, Engine>) -> Result<(), String> {
    // Restarting would interrupt what is downloading. Stopped downloads are saved and stay stopped.
    let idle = || match engine.running() {
        0 => Ok(()),
        _ => Err("Downloads are still running. Stop them, or update when they finish."),
    };
    idle()?;
    let update = find_update(&app).await?.ok_or("There's no update to install.")?;
    let installer = update.download(|_, _| {}, || {}).await.map_err(update_error)?;
    // One may have started while the update was downloading.
    idle()?;
    update.install(installer).map_err(update_error)?;
    // Windows never gets here: its installer closes zipdm and reopens it. A Mac has to do that itself,
    // but not over a download started while a password prompt held up the install.
    idle().map_err(|_| "The update is installed. Restart zipdm when your downloads finish.")?;
    app.restart()
}

// shortcut: trusts the path from our own page; look it up by download id once the engine keeps a list.
#[tauri::command]
async fn verify(path: PathBuf, checksum: String) -> Result<bool, String> {
    zipdm_engine::verify(&path, &checksum).await
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .invoke_handler(tauri::generate_handler![
            add,
            restore,
            pause,
            resume,
            remove,
            start_over,
            verify,
            check_update,
            install_update
        ])
        .setup(|app| {
            // Fails when zipdm is already running, which ends this second copy.
            let (engine, mut events) = Engine::new(app.path().app_data_dir()?.join("downloads"))?;
            app.manage(engine);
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
