use std::sync::Mutex;
use windows::core::{
    implement, interface, IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, PWSTR,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, HICON};

// Read the live tooltip even when Azr parks the taskbar. The optional Explorer
// interface is the Windows 8+ tray notification interface used by Chromium.
const EXPLORER_TRAY: GUID = GUID::from_u128(0x25dead04_1eac_4911_9e3a_ad0a4ab560fd);

#[repr(C)]
pub struct NotifyItem {
    executable: PWSTR,
    tip: PWSTR,
    icon: HICON,
    owner: HWND,
    preference: u32,
    id: u32,
    guid: GUID,
}

#[interface("D782CCBA-AFB0-43F1-94DB-FDA3779EACCB")]
unsafe trait NotificationCallback: IUnknown {
    fn notify(&self, event: u32, item: *const NotifyItem) -> HRESULT;
}

#[interface("D133CE13-3537-48BA-93A7-AFCD5D2053B4")]
unsafe trait ExplorerTray: IUnknown {
    fn register(&self, callback: *mut std::ffi::c_void, cookie: *mut u32) -> HRESULT;
    fn unregister(&self, cookie: *mut u32) -> HRESULT;
}

#[implement(NotificationCallback)]
struct Reader {
    pids: Vec<u32>,
    tip: Mutex<Option<String>>,
}

impl NotificationCallback_Impl for Reader_Impl {
    unsafe fn notify(&self, _event: u32, item: *const NotifyItem) -> HRESULT {
        if let Some(item) = item.as_ref() {
            if !item.owner.is_invalid() && !item.tip.is_null() {
                let mut pid = 0;
                GetWindowThreadProcessId(item.owner, Some(&mut pid));
                if self.pids.contains(&pid) {
                    if let Ok(tip) = item.tip.to_string() {
                        if !tip.is_empty() {
                            *self.tip.lock().unwrap_or_else(|err| err.into_inner()) = Some(tip);
                        }
                    }
                }
            }
        }
        HRESULT(0)
    }
}

pub fn tooltip(pids: &[u32]) -> Option<String> {
    if pids.is_empty() || unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_err() {
        return None;
    }
    let result = (|| unsafe {
        let tray: ExplorerTray = CoCreateInstance(&EXPLORER_TRAY, None, CLSCTX_ALL)
            .inspect_err(|error| {
                if std::env::var_os("AZR_TRAY_DIAGNOSTICS").is_some() {
                    eprintln!("{error:?}");
                }
            })
            .ok()?;
        let reader = windows_core::ComObject::new(Reader {
            pids: pids.to_vec(),
            tip: Mutex::new(None),
        });
        let callback: NotificationCallback = reader.to_interface();
        let mut cookie = 0;
        tray.register(callback.as_raw(), &mut cookie).ok().ok()?;
        let _ = tray.unregister(&mut cookie);
        let value = reader
            .tip
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        value
    })();
    unsafe { CoUninitialize() };
    result
}
