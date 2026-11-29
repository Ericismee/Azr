use azr_platform::launch;
use azr_platform::process;
use azr_platform::tray::TrayApp;
use azr_platform::wins::{enumerate, focus};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, IsWindowVisible, IsZoomed, PostMessageW, ShowWindow, SW_RESTORE,
    SW_SHOWMAXIMIZED, WM_CLOSE,
};

pub fn list() -> Vec<TrayApp> {
    azr_platform::tray::tray_apps(std::process::id())
}

/// Starts the app again and lets it restore its own window. Showing a hidden
/// Electron window directly leaves parts of its UI in the state from before it
/// was closed.
pub fn open(app: &TrayApp) -> bool {
    if let Some(path) = enumerate::exe_path_of_pid(app.pids[0]) {
        launch::open(&path);
        return true;
    }
    for &pid in &app.pids {
        if let Some(h) = enumerate::main_window_of(pid) {
            let maximized = unsafe { IsZoomed(HWND(h as *mut _)).as_bool() };
            unsafe {
                let _ = ShowWindow(
                    HWND(h as *mut _),
                    if maximized {
                        SW_SHOWMAXIMIZED
                    } else {
                        SW_RESTORE
                    },
                );
            }
            return focus::force_foreground(h);
        }
    }
    false
}

/// Number of windows the user can still see for a process. A save prompt or a
/// window that stayed open means the app is still shutting down on its own.
fn visible_windows(pid: u32) -> usize {
    let mut count = 0;
    for h in enumerate::windows_of(pid) {
        let hwnd = HWND(h as *mut _);
        if !unsafe { IsWindowVisible(hwnd).as_bool() } || enumerate::cloaked(h) {
            continue;
        }
        let mut class = [0u16; 128];
        let len = unsafe { GetClassNameW(hwnd, &mut class) };
        let class = String::from_utf16_lossy(&class[..len.max(0) as usize]);
        if class == "#32770" || !focus::title(h).is_empty() {
            count += 1;
        }
    }
    count
}

/// Asks the app's main window to close. Most tray apps hide instead, so the
/// remaining processes are terminated only after they have no visible window
/// left. A visible save prompt or window stops the termination.
pub fn quit(app: &TrayApp) {
    if app.pids.is_empty() {
        return;
    }
    for &pid in &app.pids {
        if let Some(h) = enumerate::main_window_of(pid) {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
    }
    let pids = app.pids.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1500));
        for pid in pids {
            if process::is_alive(pid) && visible_windows(pid) == 0 {
                process::terminate(pid);
            }
        }
    });
}
