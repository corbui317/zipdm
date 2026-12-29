//! The system notification for finished downloads, and what its buttons and a click on it do.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

/// How long to wait after a download finishes for others to share its notification.
const TOGETHER: Duration = Duration::from_secs(2);

/// Finished downloads waiting to be announced: id, file name, and whether it is marked as from the
/// internet.
static WAITING: Mutex<Vec<(u64, String, bool)>> = Mutex::new(Vec::new());

/// Notifications are on unless this file exists.
fn off_switch(app: &AppHandle) -> Result<PathBuf, String> {
    let folder = app.path().app_data_dir().map_err(|e| e.to_string())?;
    Ok(folder.join("notifications-off"))
}

pub fn on(app: &AppHandle) -> bool {
    !off_switch(app).is_ok_and(|file| file.exists())
}

pub fn set(app: &AppHandle, on: bool) -> Result<(), String> {
    let file = off_switch(app)?;
    let saved = match on {
        false => std::fs::write(file, ""),
        true => std::fs::remove_file(file).or_else(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(e),
        }),
    };
    saved.map_err(|e| format!("Couldn't save that setting: {e}."))
}

/// Opens a finished file, or the folder it is in with the file picked out. The system's own handler
/// opens it, so a file marked as from the internet still gets its warning.
pub fn open(path: &Path, in_folder: bool) -> Result<(), String> {
    if !path.exists() {
        return Err("The file is no longer there.".to_string());
    }
    let opened = if in_folder {
        opener::reveal(path).map_err(|e| e.to_string())
    } else {
        launch(path)
    };
    opened.map_err(|e| format!("Couldn't open it: {e}."))
}

#[cfg(not(windows))]
fn launch(path: &Path) -> Result<(), String> {
    opener::open(path).map_err(|e| e.to_string())
}

// Not `opener::open`: it tries again after any failure, so a declined prompt would come back.
#[cfg(windows)]
fn launch(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_CANCELLED};
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOW};

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let none = std::ptr::null();
    // SAFETY: both strings end in a nul and outlive the call.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            wide.as_ptr(),
            none,
            none,
            SW_SHOW,
        )
    };
    // Above 32 is success, and saying no to the system's prompt isn't a failure.
    // SAFETY: reads this thread's last error.
    if result as isize > 32 || unsafe { GetLastError() } == ERROR_CANCELLED {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

/// Says that a download has finished, together with any that finish just after it.
pub fn finished(app: &AppHandle, id: u64, path: &Path, marked: bool) {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut waiting = WAITING.lock().unwrap();
    waiting.push((id, name.into_owned(), marked));
    if waiting.len() > 1 {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(TOGETHER);
        let done = std::mem::take(&mut *WAITING.lock().unwrap());
        if on(&app) && !in_front(&app) {
            // An unmarked file opens without a warning, so it gets no one-click buttons.
            let buttons = matches!(done.as_slice(), [(_, _, true)]);
            let (ids, names): (Vec<_>, Vec<_>) = done.into_iter().map(|(id, name, _)| (id, name)).unzip();
            let (title, body) = words(&names);
            deliver(app, ids, &title, &body, buttons);
        }
    });
}

fn in_front(app: &AppHandle) -> bool {
    app.get_webview_window("main")
        .is_some_and(|window| foreground(&window))
}

// Not `is_focused`: on Windows the keyboard focus is inside the webview, so it can say no while
// zipdm is in front.
#[cfg(windows)]
fn foreground(window: &tauri::WebviewWindow) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    // SAFETY: takes nothing and only returns a handle.
    let front = unsafe { GetForegroundWindow() };
    window.hwnd().is_ok_and(|hwnd| hwnd.0 as isize == front as isize)
}

#[cfg(not(windows))]
fn foreground(window: &tauri::WebviewWindow) -> bool {
    window.is_focused().unwrap_or(false)
        && window.is_visible().unwrap_or(false)
        && !window.is_minimized().unwrap_or(false)
}

/// The notification's title and text.
fn words(names: &[String]) -> (String, String) {
    let body = match names {
        [one] => return ("Download finished".to_string(), one.clone()),
        [first, second] => format!("{first} and {second}"),
        [first, second, rest @ ..] => format!("{first}, {second} and {} more", rest.len()),
        [] => String::new(),
    };
    (format!("{} downloads finished", names.len()), body)
}

/// Brings zipdm forward with these downloads picked out in the list.
fn reveal(app: &AppHandle, ids: &[u64]) {
    crate::show(app);
    let _ = app.emit("reveal", ids);
}

/// A button on the notification for one download. Falls back to the list if the file can't be opened.
fn act(app: &AppHandle, id: u64, in_folder: bool) {
    let path = app.state::<zipdm_engine::Engine>().finished_path(id);
    if path.is_none_or(|path| open(&path, in_folder).is_err()) {
        reveal(app, &[id]);
    }
}

#[cfg(windows)]
fn deliver(app: AppHandle, ids: Vec<u64>, title: &str, body: &str, buttons: bool) {
    // The installer's Start menu shortcut carries this id, which Windows needs to show a toast.
    let mut toast = tauri_winrt_notification::Toast::new(&app.config().identifier)
        .title(title)
        .text1(body);
    if buttons {
        toast = toast
            .add_button("Open", "open")
            .add_button("Show in folder", "show");
    }
    // shortcut: the buttons work while this zipdm is running; register a COM activator if clicks
    // after it has quit must work too.
    let shown = toast
        .on_activated(move |button| {
            match (button.as_deref(), ids.as_slice()) {
                (Some("open"), &[id]) => act(&app, id, false),
                (Some("show"), &[id]) => act(&app, id, true),
                _ => reveal(&app, &ids),
            }
            Ok(())
        })
        .show();
    if let Err(error) = shown {
        eprintln!("Couldn't show a notification: {error}");
    }
}

#[cfg(target_os = "macos")]
fn deliver(app: AppHandle, ids: Vec<u64>, title: &str, body: &str, buttons: bool) {
    use mac_notification_sys::{MainButton, Notification, NotificationResponse};

    // Fails after the first time, and in a build that isn't in an app bundle.
    let _ = mac_notification_sys::set_application(&app.config().identifier);
    let mut notification = Notification::new();
    notification.title(title).message(body).wait_for_click(true);
    if buttons {
        notification.main_button(MainButton::DropdownActions(
            "Actions",
            &["Open", "Show in folder"],
        ));
    }
    // Waits until the notification is clicked or cleared.
    // shortcut: each uncleared one holds a thread and is polled by the crate, and clicks after zipdm
    // quits do nothing; move to UNUserNotificationCenter if either matters.
    match notification.send() {
        Ok(NotificationResponse::ActionButton(button)) => match (button.as_str(), ids.as_slice()) {
            ("Open", &[id]) => act(&app, id, false),
            ("Show in folder", &[id]) => act(&app, id, true),
            _ => reveal(&app, &ids),
        },
        Ok(NotificationResponse::Click) => reveal(&app, &ids),
        Ok(_) => {}
        Err(error) => eprintln!("Couldn't show a notification: {error}"),
    }
}

// Linux isn't a supported platform; this keeps the app compiling there.
#[cfg(not(any(windows, target_os = "macos")))]
fn deliver(app: AppHandle, ids: Vec<u64>, _title: &str, _body: &str, _buttons: bool) {
    let _ = (act, app, ids);
}

#[cfg(test)]
mod tests {
    use super::words;

    #[test]
    fn several_downloads_are_named_in_one_notification() {
        let names: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
        let said = |count: usize| words(&names[..count]);
        assert_eq!(said(1), ("Download finished".into(), "a".into()));
        assert_eq!(said(2), ("2 downloads finished".into(), "a and b".into()));
        assert_eq!(said(4), ("4 downloads finished".into(), "a, b and 2 more".into()));
    }
}
