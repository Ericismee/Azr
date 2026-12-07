use std::sync::Mutex;
use windows::core::w;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GetWindowLongW, ShowWindow, GWL_STYLE, SW_HIDE, SW_SHOWNA,
    WS_VISIBLE,
};

fn list_view() -> Option<HWND> {
    unsafe {
        let mut view = FindWindowW(w!("Progman"), None)
            .ok()
            .and_then(|p| FindWindowExW(Some(p), None, w!("SHELLDLL_DefView"), None).ok());
        if view.is_none() {
            let mut prev: Option<HWND> = None;
            while let Ok(wk) = FindWindowExW(None, prev, w!("WorkerW"), None) {
                if let Ok(v) = FindWindowExW(Some(wk), None, w!("SHELLDLL_DefView"), None) {
                    view = Some(v);
                    break;
                }
                prev = Some(wk);
            }
        }
        FindWindowExW(Some(view?), None, w!("SysListView32"), None).ok()
    }
}

static ORIGINAL: Mutex<Option<bool>> = Mutex::new(None);

pub fn set_visible(show: bool) {
    if let Some(h) = list_view() {
        let mut original = ORIGINAL.lock().unwrap_or_else(|error| error.into_inner());
        let visible = unsafe { GetWindowLongW(h, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0 };
        original.get_or_insert(visible);
        if show != visible {
            unsafe {
                let _ = ShowWindow(h, if show { SW_SHOWNA } else { SW_HIDE });
            }
        }
    }
}

pub fn restore() {
    let Some(h) = list_view() else {
        return;
    };
    let visible = ORIGINAL
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    if let Some(visible) = visible {
        unsafe {
            let _ = ShowWindow(h, if visible { SW_SHOWNA } else { SW_HIDE });
        }
    }
}
