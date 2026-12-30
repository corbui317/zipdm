// No console window behind the app in release builds on Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod notify;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_updater::{Update, UpdaterExt};
use zipdm_engine::{Engine, Event, Rules};

/// Whether copied links are to be offered.
static WATCHING: AtomicBool = AtomicBool::new(false);

#[tauri::command]
async fn add(
    link: String,
    folder: PathBuf,
    sort: bool,
    now: bool,
    streams: usize,
    engine: State<'_, Engine>,
) -> Result<u64, String> {
    engine.set_streams(streams);
    if sort {
        engine.add_sorted(&link, folder, now)
    } else if now {
        engine.add_now(&link, folder)
    } else {
        engine.add(&link, folder)
    }
}

#[tauri::command]
fn downloads_folder(app: AppHandle) -> Result<PathBuf, String> {
    app.path()
        .download_dir()
        .map_err(|e| format!("Couldn't find the Downloads folder: {e}."))
}

/// The folder the user picks, or none if they cancel.
#[tauri::command]
async fn pick_folder(current: PathBuf, window: tauri::Window) -> Option<PathBuf> {
    let chosen = window
        .dialog()
        .file()
        .set_parent(&window)
        .set_directory(current)
        .blocking_pick_folder()?;
    chosen.into_path().ok()
}

/// A link's file name and size, if the server says it.
#[tauri::command]
async fn probe(link: String, engine: State<'_, Engine>) -> Result<(String, Option<u64>), String> {
    engine.probe(&link).await
}

#[tauri::command]
async fn listed(links: Vec<String>, engine: State<'_, Engine>) -> Result<Vec<String>, String> {
    Ok(engine.listed(links))
}

/// The copied text, or nothing if the clipboard holds no text.
#[tauri::command]
async fn clipboard() -> String {
    read_clipboard().unwrap_or_default()
}

/// None when the clipboard couldn't be read, as when another program is holding it.
fn read_clipboard() -> Option<String> {
    match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text()) {
        Ok(text) => Some(text),
        Err(arboard::Error::ContentNotAvailable) => Some(String::new()),
        Err(_) => None,
    }
}

#[tauri::command]
fn watch_clipboard(on: bool) {
    WATCHING.store(on, Ordering::Relaxed);
}

/// Emits what is copied while watching is on. The clipboard isn't read otherwise.
fn watch(app: AppHandle) {
    std::thread::spawn(move || {
        // None until watching has had a first look, so what was copied before isn't offered.
        let mut last = None;
        loop {
            // shortcut: polls and compares text, so copying the same link twice running is offered once;
            // use the system's change count if that matters.
            std::thread::sleep(Duration::from_secs(1));
            if !WATCHING.load(Ordering::Relaxed) {
                last = None;
                continue;
            }
            let Some(text) = read_clipboard() else {
                continue;
            };
            if last.as_ref().is_some_and(|last| *last != text) {
                let _ = app.emit("copied", &text);
            }
            last = Some(text);
        }
    });
}

#[tauri::command]
fn bring_forward(app: AppHandle) {
    show(&app);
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

/// Whether the queue is stopped, and how many downloads it runs at once.
#[tauri::command]
fn queue(engine: State<Engine>) -> (bool, usize) {
    engine.queue()
}

/// The ids in the order the user put them.
#[tauri::command]
fn order(engine: State<Engine>) -> Vec<u64> {
    engine.order()
}

#[tauri::command]
fn reorder(ids: Vec<u64>, engine: State<Engine>) -> Result<(), String> {
    engine.reorder(ids)
}

#[tauri::command]
fn start_queue(engine: State<Engine>) -> Result<(), String> {
    engine.start_queue()
}

#[tauri::command]
fn stop_queue(engine: State<Engine>) -> Result<(), String> {
    engine.stop_queue()
}

#[tauri::command]
fn set_limit(limit: usize, engine: State<Engine>) -> Result<(), String> {
    engine.set_limit(limit)
}

/// Whether the speed limit is on, and its KB a second.
#[tauri::command]
fn speed_limit(engine: State<Engine>) -> (bool, u64) {
    engine.speed_limit()
}

#[tauri::command]
fn set_speed_limit(on: bool, kb: u64, engine: State<Engine>) -> Result<(), String> {
    engine.set_speed_limit(on, kb)
}

/// Which folder each type of file goes to.
#[tauri::command]
fn sorting(engine: State<Engine>) -> Rules {
    engine.sorting()
}

#[tauri::command]
fn set_sorting(rules: Rules, engine: State<Engine>) -> Result<(), String> {
    engine.set_sorting(rules)
}

/// Moves a finished file to the Recycle Bin or Trash. False when it is no longer there.
#[tauri::command]
async fn trash(id: u64, engine: State<'_, Engine>) -> Result<bool, String> {
    engine.trash(id).await
}

#[tauri::command]
fn start_over(id: u64, engine: State<Engine>) {
    engine.start_over(id);
}

#[tauri::command]
fn set_link(id: u64, link: String, engine: State<Engine>) -> Result<(), String> {
    engine.set_link(id, &link)
}

// By id, so only a file zipdm itself downloaded can be opened.
#[tauri::command]
async fn open_file(id: u64, engine: State<'_, Engine>) -> Result<(), String> {
    open(engine.finished_path(id), false).await
}

#[tauri::command]
async fn show_in_folder(id: u64, engine: State<'_, Engine>) -> Result<(), String> {
    open(engine.finished_path(id), true).await
}

async fn open(path: Option<PathBuf>, in_folder: bool) -> Result<(), String> {
    let path = path.ok_or("That download hasn't finished.")?;
    tauri::async_runtime::spawn_blocking(move || notify::open(&path, in_folder))
        .await
        .map_err(|_| "Couldn't open it.")?
}

#[tauri::command]
fn notifications(app: AppHandle) -> bool {
    notify::on(&app)
}

#[tauri::command]
fn set_notifications(on: bool, app: AppHandle) -> Result<(), String> {
    notify::set(&app, on)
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

// shortcut: trusts the path from our own page; look it up by download id, as `trash` does,
// if the page ever shows anything it didn't write.
#[tauri::command]
async fn verify(path: PathBuf, checksum: String) -> Result<bool, String> {
    zipdm_engine::verify(&path, &checksum).await
}

/// Brings the window back from the tray, or forward if it's already open.
fn show(app: &AppHandle) {
    // A Mac gets its Dock icon back along with the window.
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    // Undoes Cmd+H, after which showing the window alone does nothing.
    #[cfg(target_os = "macos")]
    let _ = app.show();
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// The icon in the Windows tray or the Mac menu bar, where zipdm lives while its window is closed.
fn tray(app: &tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let open = MenuItem::with_id(app, "open", "Open zipdm", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit zipdm", true, None::<&str>)?;
    TrayIconBuilder::new()
        .icon(app.default_window_icon().ok_or("zipdm has no icon")?.clone())
        .tooltip("zipdm")
        .menu(&Menu::with_items(app, &[&open, &quit])?)
        // A Mac opens the menu on a click; on Windows that is the right button, and the left one reopens.
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            let left = matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            );
            if left && !cfg!(target_os = "macos") {
                show(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

fn main() {
    tauri::Builder::default()
        // First, so a second copy hands over to the running one before doing anything else.
        .plugin(tauri_plugin_single_instance::init(|app, _, _| show(app)))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            add,
            downloads_folder,
            pick_folder,
            probe,
            listed,
            clipboard,
            watch_clipboard,
            bring_forward,
            restore,
            pause,
            resume,
            remove,
            trash,
            start_over,
            set_link,
            queue,
            order,
            reorder,
            start_queue,
            stop_queue,
            set_limit,
            speed_limit,
            set_speed_limit,
            sorting,
            set_sorting,
            open_file,
            show_in_folder,
            notifications,
            set_notifications,
            verify,
            check_update,
            install_update
        ])
        .setup(|app| {
            // Fails if another zipdm still holds the downloads, in case one slipped past the single-instance check.
            let (engine, mut events) = Engine::new(app.path().app_data_dir()?.join("downloads"))?;
            app.manage(engine);
            tray(app)?;
            watch(app.handle().clone());
            let app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                while let Some(event) = events.recv().await {
                    if let Event::Finished {
                        id,
                        path,
                        marked,
                        earlier: false,
                    } = &event
                    {
                        notify::finished(&app, *id, path, *marked);
                    }
                    let _ = app.emit("download", event);
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing only hides the window, so downloads carry on.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
                #[cfg(target_os = "macos")]
                let _ = window
                    .app_handle()
                    .set_activation_policy(tauri::ActivationPolicy::Accessory);
            }
        })
        .build(tauri::generate_context!())
        .expect("zipdm couldn't start")
        .run(|app, event| match event {
            // Quitting from the tray, Cmd+Q, the Dock and a Mac's update restart end here. The Windows
            // updater exits without it, which is fine: it only runs while nothing is downloading.
            RunEvent::Exit => {
                if let Some(engine) = app.try_state::<Engine>() {
                    tauri::async_runtime::block_on(engine.close());
                }
            }
            // Opening zipdm again on a Mac asks the running one, without starting a second copy.
            #[cfg(target_os = "macos")]
            RunEvent::Reopen { .. } => show(app),
            _ => {}
        });
}
